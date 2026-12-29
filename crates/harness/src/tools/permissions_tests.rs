use super::*;
use crate::model::{ModelClient, ModelReply};
use aros_execution::LocalExecutor;
use std::{collections::BTreeMap, sync::Arc};

fn spec(executor: &LocalExecutor, id: &str) -> RunSpec {
    RunSpec {
        run_id: id.into(),
        scope: Scope {
            user_id: "owner".into(),
            workspace_id: "research".into(),
            ..Default::default()
        },
        model: ModelConfig {
            base_url: "http://127.0.0.1:1".into(),
            model: "never-called".into(),
            max_output_tokens: Some(1000),
            ..Default::default()
        },
        workspace_root: executor.workspace().root().to_string_lossy().into_owned(),
        tools: default_tools(),
        messages: vec![Message::text(
            "goal",
            MessageRole::User,
            "Read the original research",
        )],
        ..Default::default()
    }
}

fn call(id: &str, name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        tool_call_id: id.into(),
        provider_call_id: Some(format!("provider-{id}")),
        name: name.into(),
        arguments,
        ..Default::default()
    }
}

fn commit_calls(harness: &Harness, id: &str, calls: Vec<ToolCall>) {
    assert!(!harness.should_stop(id).unwrap());
    let before = harness.get_run(id).unwrap();
    let (turn, attempt) = harness
        .begin_attempt(id, before.revision, None, &json!({}), &before.spec.model)
        .unwrap()
        .unwrap();
    let mut message = Message::text(format!("calls-{id}"), MessageRole::Assistant, "");
    message.tool_calls = calls;
    harness
        .commit_reply(
            id,
            &turn,
            &attempt,
            &ModelReply {
                raw: json!({"fixture":"permission dispatch"}),
                message,
                usage: Usage::default(),
                finish_reason: "tool_calls".into(),
            },
        )
        .unwrap();
}

fn results(harness: &Harness, id: &str) -> BTreeMap<String, ToolResult> {
    harness
        .read_events(id, 0, 200)
        .unwrap()
        .into_iter()
        .filter(|event| event.kind == RunEventKind::ToolCompleted)
        .map(|event| {
            let result: ToolResult = serde_json::from_value(event.data["result"].clone()).unwrap();
            (result.tool_call_id.clone(), result)
        })
        .collect()
}

fn text_of(result: &ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn mcp_request_distinguishes_a_missing_method_from_a_wrong_type() {
    let root = tempfile::tempdir().unwrap();
    let executor = Arc::new(
        LocalExecutor::open(root.path().join("workspace"), root.path().join("execution")).unwrap(),
    );
    let harness = Harness::open(root.path().join("harness.sqlite"), executor.clone()).unwrap();
    harness.submit_run(spec(&executor, "mcp-input")).unwrap();
    commit_calls(
        &harness,
        "mcp-input",
        vec![
            call("absent", "mcp", json!({"action":"request","server":"local"})),
            call("null", "mcp", json!({"action":"request","server":"local","method":null})),
            call("number", "mcp", json!({"action":"request","server":"local","method":7})),
        ],
    );
    assert!(harness.process_pending_tools("mcp-input").await.unwrap());
    let completed = results(&harness, "mcp-input");
    for (id, reason) in [
        ("absent", "method is required"),
        ("null", "method must be a string"),
        ("number", "method must be a string"),
    ] {
        let result = &completed[id];
        assert!(result.is_error && text_of(result).contains(reason), "{result:?}");
    }
}

#[tokio::test]
async fn pause_before_tool_registration_prevents_new_file_work() {
    let root = tempfile::tempdir().unwrap();
    let executor = Arc::new(LocalExecutor::open(root.path().join("workspace"), root.path().join("execution")).unwrap());
    let harness = Harness::open(root.path().join("harness.sqlite"), executor.clone()).unwrap();
    harness.submit_run(spec(&executor, "paused")).unwrap();
    harness.pause("paused").unwrap();
    let progress = harness.invoke_tool("paused", &call("after-pause", "search", json!({"pattern":"needle"}))).await.unwrap();
    assert!(matches!(progress, ToolProgress::Waiting));
    assert_eq!(harness.get_run("paused").unwrap().status, RunStatus::Paused);
}

#[tokio::test]
async fn unoffered_commands_only_suggest_an_available_native_shell() {
    let root = tempfile::tempdir().unwrap();
    let executor = Arc::new(
        LocalExecutor::open(root.path().join("workspace"), root.path().join("execution")).unwrap(),
    );
    let harness = Harness::open(root.path().join("harness.sqlite"), executor.clone()).unwrap();
    for id in ["native", "absent", "restricted", "external"] {
        let mut run = spec(&executor, id);
        match id {
            "absent" => run.tools.retain(|tool| tool.name != "shell"),
            "restricted" => run.allowed_tools = Some(vec!["read".into()]),
            "external" => run.external_tools.push("shell".into()),
            _ => {}
        }
        harness.submit_run(run).unwrap();
        let unrelated = format!("lookup-{id}");
        commit_calls(
            &harness,
            id,
            vec![
                call(id, "bash", json!({"command":"must-not-execute"})),
                call(&unrelated, "lookup", json!({"query":"record"})),
            ],
        );
        assert!(harness.process_pending_tools(id).await.unwrap());
        let completed = results(&harness, id);
        let message = text_of(&completed[id]);
        assert!(completed[id].is_error && message.contains("not offered"));
        assert_eq!(message.contains("shell"), id == "native", "{id}: {message}");
        assert!(!text_of(&completed[&unrelated]).contains("shell"));
        assert!(executor.receipt_snapshot(&format!("exec-{id}")).unwrap().is_none());
    }
}

#[tokio::test]
async fn restricted_tools_preserve_reads_and_scoped_writes_without_external_effects() {
    let root = tempfile::tempdir().unwrap();
    let executor = Arc::new(
        LocalExecutor::open(root.path().join("workspace"), root.path().join("execution")).unwrap(),
    );
    executor
        .workspace()
        .ensure_directory("Sessions/main/workspace")
        .unwrap();
    executor
        .workspace()
        .ensure_directory("Sessions/main/copilot")
        .unwrap();
    executor
        .workspace()
        .write(
            "Sessions/main/workspace/source.txt",
            b"original research",
            None,
        )
        .unwrap();
    let path = root.path().join("harness.sqlite");
    let harness = Harness::open(&path, executor.clone()).unwrap();
    let mut run = spec(&executor, "restricted");
    run.domain = DomainRef {
        kind: DomainKind::Observer,
        id: "conversation".into(),
        session_id: Some("main".into()),
        ..Default::default()
    };
    run.working_directory = "Sessions/main/copilot".into();
    run.write_scope = Some(WorkspaceWriteScope {
        roots: vec![run.working_directory.clone()],
    });
    run.allowed_tools = Some(vec!["read".into(), "write".into(), "edit".into()]);
    for name in ["external_action", "mcp_registered_mutation", "read_file"] {
        run.tools.push(ToolSpec {
            name: name.into(),
            description: "Retained Main schema".into(),
            input_schema: json!({"type":"object"}),
        });
    }
    run.external_tools.push("external_action".into());
    harness.submit_run(run.clone()).unwrap();
    drop(harness);
    let harness = Harness::open(&path, executor.clone()).unwrap();
    assert_eq!(harness.get_run("restricted").unwrap().spec, run);
    commit_calls(
        &harness,
        "restricted",
        vec![
            call("read-ok", "read", json!({"path":"../workspace/source.txt"})),
            call(
                "write-ok",
                "write",
                json!({"path":"note.txt","content":"draft"}),
            ),
            call(
                "edit-ok",
                "edit",
                json!({"path":"note.txt","old":"draft","new":"checked note"}),
            ),
            call(
                "outside",
                "write",
                json!({"path":"../workspace/source.txt","content":"overwrite"}),
            ),
            call(
                "shell-denied",
                "shell",
                json!({"command":["must-not-execute"]}),
            ),
            call(
                "job-denied",
                "job",
                json!({"action":"start","command":["must-not-execute"]}),
            ),
            call(
                "files-denied",
                "files",
                json!({"action":"mkdir","path":"forbidden"}),
            ),
            call(
                "mcp-denied",
                "mcp",
                json!({"action":"request","server":"unavailable","method":"tools/call","params":{"name":"mutate"}}),
            ),
            call("registered-denied", "mcp_registered_mutation", json!({})),
            call("external-denied", "external_action", json!({})),
            call(
                "ask-denied",
                "ask",
                json!({"question":"Must not become a pending question"}),
            ),
            call(
                "alias-denied",
                "read_file",
                json!({"path":"../workspace/source.txt"}),
            ),
            call("not-offered", "unadvertised", json!({})),
        ],
    );
    assert!(harness.process_pending_tools("restricted").await.unwrap());
    let completed = results(&harness, "restricted");
    assert_eq!(completed.len(), 13);
    for id in ["read-ok", "write-ok", "edit-ok"] {
        assert!(!completed[id].is_error, "{id}: {:?}", completed[id]);
    }
    assert!(text_of(&completed["read-ok"]).contains("original research"));
    for id in [
        "shell-denied",
        "job-denied",
        "files-denied",
        "mcp-denied",
        "registered-denied",
        "external-denied",
        "ask-denied",
        "alias-denied",
    ] {
        assert!(completed[id].is_error, "{id}");
        assert!(
            text_of(&completed[id]).contains("not allowed for this Run (allowed_tools)"),
            "{id}: {:?}",
            completed[id]
        );
    }
    assert!(completed["outside"].is_error);
    assert!(text_of(&completed["outside"]).contains("write_scope"));
    assert!(text_of(&completed["not-offered"]).contains("not offered"));
    assert_eq!(
        std::fs::read(
            executor
                .workspace()
                .root()
                .join("Sessions/main/workspace/source.txt")
        )
        .unwrap(),
        b"original research"
    );
    assert_eq!(
        std::fs::read(
            executor
                .workspace()
                .root()
                .join("Sessions/main/copilot/note.txt")
        )
        .unwrap(),
        b"checked note"
    );
    assert!(!executor
        .workspace()
        .root()
        .join("Sessions/main/copilot/forbidden")
        .exists());
    assert!(executor
        .receipt_snapshot("exec-shell-denied")
        .unwrap()
        .is_none());
    assert!(executor
        .receipt_snapshot("job-job-denied")
        .unwrap()
        .is_none());
    assert!(harness.mcp_receipts(None, 10).unwrap().is_empty());
    assert!(harness.pending_tools("restricted").unwrap().is_empty());
    assert!(!harness
        .read_events("restricted", 0, 200)
        .unwrap()
        .iter()
        .any(|event| event.kind == RunEventKind::ToolRequested));
    assert_eq!(harness.get_run("restricted").unwrap().spec, run);
    assert!(harness.process_pending_tools("restricted").await.unwrap());
    assert_eq!(results(&harness, "restricted"), completed);
}

#[tokio::test]
async fn omitted_permissions_keep_existing_dispatch_and_empty_permissions_deny_all() {
    let root = tempfile::tempdir().unwrap();
    let executor = Arc::new(
        LocalExecutor::open(root.path().join("workspace"), root.path().join("execution")).unwrap(),
    );
    executor
        .workspace()
        .write("source.txt", b"retained", None)
        .unwrap();
    let harness = Harness::open(root.path().join("harness.sqlite"), executor.clone()).unwrap();
    let mut legacy = spec(&executor, "legacy");
    legacy.tools.push(ToolSpec {
        name: "external_action".into(),
        description: "Owner action".into(),
        input_schema: json!({"type":"object"}),
    });
    legacy.external_tools.push("external_action".into());
    assert!(serde_json::to_value(&legacy)
        .unwrap()
        .get("allowed_tools")
        .is_none());
    harness.submit_run(legacy).unwrap();
    commit_calls(
        &harness,
        "legacy",
        vec![
            call("legacy-read", "read", json!({"path":"source.txt"})),
            call("legacy-external", "external_action", json!({})),
        ],
    );
    assert!(!harness.process_pending_tools("legacy").await.unwrap());
    assert!(!results(&harness, "legacy")["legacy-read"].is_error);
    assert_eq!(
        harness.pending_tools("legacy").unwrap()[0].tool_call_id,
        "legacy-external"
    );

    let mut closed = spec(&executor, "closed");
    closed.allowed_tools = Some(vec![]);
    harness.submit_run(closed).unwrap();
    commit_calls(
        &harness,
        "closed",
        vec![call("closed-read", "read", json!({"path":"source.txt"}))],
    );
    assert!(harness.process_pending_tools("closed").await.unwrap());
    assert!(results(&harness, "closed")["closed-read"].is_error);
}

#[test]
fn legacy_actions_keep_handler_defaults_and_an_empty_list_offers_none() {
    assert!(offers_action(&json!({"type":"object"}), "mkdir"));
    assert!(!offers_action(&json!({"properties":{"action":{"enum":[]}}}), "mkdir"));
    assert!(offers_action(&crate::file_ops::spec().input_schema, "mkdir"));
}

#[tokio::test]
async fn restricted_actions_are_enforced_even_inside_the_writable_directory() {
    let root = tempfile::tempdir().unwrap();
    let executor = Arc::new(
        LocalExecutor::open(root.path().join("workspace"), root.path().join("execution")).unwrap(),
    );
    executor.workspace().write("record.txt", b"original", None).unwrap();
    let harness = Harness::open(root.path().join("harness.sqlite"), executor.clone()).unwrap();
    let mut run = spec(&executor, "sources");
    run.tools = vec![
        crate::file_ops::spec_for_actions(&["asset"]),
        crate::remote_tool::spec_for_actions(&["targets"]),
    ];
    harness.submit_run(run).unwrap();
    commit_calls(
        &harness,
        "sources",
        vec![
            call("asset", "files", json!({"action":"asset","path":"record.txt"})),
            call("delete", "files", json!({"action":"delete","path":"record.txt"})),
            call("targets", "remote_compute", json!({"action":"targets"})),
            call("run", "remote_compute", json!({"action":"run","command":["unavailable"]})),
        ],
    );
    assert!(harness.process_pending_tools("sources").await.unwrap());
    let completed = results(&harness, "sources");
    for id in ["asset", "targets"] {
        assert!(!completed[id].is_error, "{id}: {:?}", completed[id]);
    }
    for id in ["delete", "run"] {
        assert!(completed[id].is_error);
        assert!(text_of(&completed[id]).contains("not available for this Run"));
    }
    assert_eq!(
        std::fs::read(executor.workspace().root().join("record.txt")).unwrap(),
        b"original"
    );
}

#[test]
fn scoped_commands_follow_allowed_backends_after_reopen_without_changing_saved_tools() {
    let root = tempfile::tempdir().unwrap();
    let open = |allowed: &[&str]| {
        let executor = Arc::new(LocalExecutor::open_with_options(
            root.path().join("workspace"),
            root.path().join("execution"),
            aros_execution::ExecutorOptions {
                policy: aros_execution::ExecutionPolicy {
                    default_backend: "remote".into(),
                    allowed_backends: Some(allowed.iter().map(|id| id.to_string()).collect()),
                    ..Default::default()
                },
                backends: serde_json::from_value(json!([
                    {"kind":"ssh","backend_id":"remote","target":"unused","workspace_root":"/study","state_root":"/state"},
                    {"kind":"container","backend_id":"compute","image":"fixture"}
                ])).unwrap(),
                ..Default::default()
            },
        ).unwrap());
        Harness::open(root.path().join("harness.sqlite"), executor).unwrap()
    };
    let harness = open(&["remote"]);
    let mut run = spec(&harness.inner.executor, "branch");
    run.tools = builtin_tools();
    run.write_scope = Some(WorkspaceWriteScope { roots: vec![".".into()] });
    harness.submit_run(run.clone()).unwrap();
    let mut routed = run.clone();
    harness.project_execution_tools(&mut routed);
    let has = |name: &str| routed.tools.iter().any(|tool| tool.name == name);
    assert!(!has("shell"));
    assert!(has("read_file") && has("write_file"));
    let job = &routed.tools.iter().find(|t| t.name == "job").unwrap().input_schema;
    for action in ["backends", "environments", "status", "collect", "output", "wait", "extend", "cancel"] {
        assert!(offers_action(job, action));
    }
    assert!(!offers_action(job, "start") && !offers_action(job, "environment_prepare"));
    assert!(job["properties"].get("command").is_none());
    assert!(job["anyOf"].as_array().unwrap().iter().all(|b| !offers_action(b, "start")));
    let mut main = run.clone();
    main.write_scope = None;
    main.domain.kind = DomainKind::Spirit;
    main.external_tools = vec!["ttcs".into(), "knowledge".into()];
    for (name, action) in [("ttcs", "submit"), ("knowledge", "investigate")] {
        main.tools.push(ToolSpec {
            name: name.into(),
            description: "Delegate.".into(),
            input_schema: json!({"properties":{"action":{"enum":[action]}}}),
        });
    }
    harness.project_execution_tools(&mut main);
    assert_eq!(main.tools[..run.tools.len()], run.tools);
    assert!(main.tools[run.tools.len()..].iter().all(|t| t.description.contains("cannot launch")));
    drop(harness);

    let harness = open(&["remote", "compute"]);
    let mut restored = harness.get_run("branch").unwrap().spec;
    assert_eq!(restored, run);
    harness.project_execution_tools(&mut restored);
    assert!(restored.tools.iter().any(|tool| tool.name == "shell"));
    let job = &restored.tools.iter().find(|t| t.name == "job").unwrap().input_schema;
    assert!(offers_action(job, "start"));
    assert!(job["properties"]["backend_id"]["description"].as_str().unwrap().contains("compute"));
    assert!(!offers_action(job, "environment_register"));
}

#[test]
fn permission_names_must_be_offered_exactly() {
    let root = tempfile::tempdir().unwrap();
    let executor =
        LocalExecutor::open(root.path().join("workspace"), root.path().join("execution")).unwrap();
    let mut run = spec(&executor, "invalid");
    run.allowed_tools = Some(vec!["read_file".into()]);
    let error = crate::commands::validate_spec(&run).unwrap_err();
    assert!(error
        .to_string()
        .contains("allowed_tools must name an offered tool"));
}

#[test]
fn execution_permissions_leave_each_provider_native_request_unchanged() {
    for provider in crate::supported_providers() {
        let (native_provider, native_data) = match provider.as_str() {
            "openai_responses" | "azure_responses" => (
                "openai_responses",
                json!({"type":"input_text","text":"native prefix"}),
            ),
            "gemini" | "vertex_gemini" => ("gemini", json!({"text":"native prefix"})),
            "bedrock_converse" => ("bedrock_converse", json!({"text":"native prefix"})),
            "ollama" => ("ollama", json!({"content":"native prefix"})),
            _ => (
                provider.as_str(),
                json!({"type":"text","text":"native prefix"}),
            ),
        };
        let mut main = RunSpec {
            model: ModelConfig {
                provider: provider.clone(),
                base_url: "http://127.0.0.1:1".into(),
                model: "never-called".into(),
                max_output_tokens: Some(1000),
                ..Default::default()
            },
            tools: default_tools(),
            messages: vec![
                Message::text("system", MessageRole::System, "Original instructions"),
                Message::text("user", MessageRole::User, "Original question"),
            ],
            ..Default::default()
        };
        if provider == "vertex_gemini" {
            main.model
                .provider_options
                .insert("project".into(), json!("fixture"));
            main.model
                .provider_options
                .insert("location".into(), json!("global"));
        }
        main.messages[1].content.push(ContentBlock::Native {
            provider: native_provider.into(),
            data: native_data,
        });
        let mut assistant = Message::text("past-call", MessageRole::Assistant, "");
        assistant.tool_calls.push(call(
            "past-write",
            "write",
            json!({"path":"result.txt","content":"completed"}),
        ));
        main.messages.push(assistant);
        let mut result = Message::text(
            "past-result",
            MessageRole::Tool,
            "Recorded successful write",
        );
        result.tool_call_id = Some("past-write".into());
        main.messages.push(result);
        let before = ModelClient::request_body(&main, &main.messages).unwrap();
        main.allowed_tools = Some(vec!["read".into()]);
        assert_eq!(
            ModelClient::request_body(&main, &main.messages).unwrap(),
            before,
            "{provider}"
        );
        main.allowed_tools = Some(vec![]);
        assert_eq!(
            ModelClient::request_body(&main, &main.messages).unwrap(),
            before,
            "{provider}"
        );
    }
}

#[tokio::test]
async fn service_dispatch_obeys_the_saved_extension_catalog() {
    let root = tempfile::tempdir().unwrap();
    let executor = Arc::new(
        LocalExecutor::open(root.path().join("workspace"), root.path().join("execution")).unwrap(),
    );
    let h = Harness::open(root.path().join("harness.sqlite"), executor.clone()).unwrap();
    for (id, services) in [("new", true), ("legacy", false)] {
        let mut run = spec(&executor, id);
        let mut tool = crate::mcp_tools::spec();
        tool.name = "extensions".into();
        let fields = &mut tool.input_schema["properties"];
        fields["action"]["enum"] = json!(["discover", "servers"]);
        if !services {
            fields.as_object_mut().unwrap().remove("server");
        }
        run.tools = vec![tool];
        run.external_tools = vec!["extensions".into()];
        h.submit_run(run).unwrap();
        commit_calls(&h, id, vec![
            call(&format!("find-{id}"), "extensions", json!({"action":"servers"})),
            call(&format!("denied-{id}"), "extensions", json!({"action":"call","server":"local"})),
            call(&format!("package-{id}"), "extensions", json!({"action":"discover"})),
        ]);
        h.process_pending_tools(id).await.unwrap();
        let finished = results(&h, id);
        if services {
            assert_eq!(finished.len(), 2);
            assert!(!finished["find-new"].is_error);
            assert!(text_of(&finished["denied-new"]).contains("not available"));
        } else {
            assert!(finished.is_empty());
        }
        assert_eq!(h.get_run(id).unwrap().waiting_reason.as_deref(), Some("external_tools"));
    }
}

#[tokio::test]
async fn restricted_files_actions_cannot_modify_a_writable_draft() {
    let root = tempfile::tempdir().unwrap();
    let executor = Arc::new(
        LocalExecutor::open(root.path().join("workspace"), root.path().join("execution")).unwrap(),
    );
    executor.workspace().ensure_directory("draft").unwrap();
    executor.workspace().write("draft/note.txt", b"notes", None).unwrap();
    let harness = Harness::open(root.path().join("harness.sqlite"), executor.clone()).unwrap();
    let mut run = spec(&executor, "memory");
    run.working_directory = "draft".into();
    run.write_scope = Some(WorkspaceWriteScope { roots: vec!["draft".into()] });
    let files = run.tools.iter_mut().find(|tool| tool.name == "files").unwrap();
    files.input_schema["properties"]["action"]["enum"] = json!(["asset"]);
    harness.submit_run(run).unwrap();
    commit_calls(
        &harness,
        "memory",
        vec![
            call("original", "files", json!({"action":"asset","path":"note.txt"})),
            call("remove", "files", json!({"action":"delete","path":"note.txt"})),
        ],
    );
    assert!(harness.process_pending_tools("memory").await.unwrap());
    let completed = results(&harness, "memory");
    assert!(!completed["original"].is_error);
    assert!(completed["remove"].is_error);
    assert!(executor.workspace().root().join("draft/note.txt").is_file());
}

#[tokio::test]
async fn read_defers_only_source_references_and_search_uses_the_selected_directory() {
    let root = tempfile::tempdir().unwrap();
    let executor = Arc::new(
        LocalExecutor::open(root.path().join("workspace"), root.path().join("execution")).unwrap(),
    );
    let workspace = executor.workspace();
    workspace.ensure_directory("work/data/deep").unwrap();
    workspace.write("work/.gitignore", b"skip.md\n", None).unwrap();
    workspace.write("work/data/deep/skip.md", b"needle", None).unwrap();
    workspace.write("work/data/deep/keep.md", "α\nneedle".as_bytes(), None).unwrap();
    workspace.write("work/data/other.md", b"needle", None).unwrap();
    let harness = Harness::open(root.path().join("harness.sqlite"), executor.clone()).unwrap();
    let mut run = spec(&executor, "combined");
    run.working_directory = "work".into();
    assert!(!run.tools.iter().any(|tool| matches!(tool.name.as_str(), "search" | "image")));
    let read = run.tools.iter_mut().find(|tool| tool.name == "read").unwrap();
    read.input_schema["properties"]["ref"] = json!({"type":"object"});
    run.external_tools.push("read".into());
    harness.submit_run(run).unwrap();
    let reference = call("source", "read", json!({"ref":{"step":2}}));
    let text = call("local", "read", json!({"path":"data/deep/keep.md","offset":3,"limit":6}));
    commit_calls(&harness, "combined", vec![
        reference.clone(), text.clone(),
        call("mixed", "read", json!({"ref":{"step":2},"path":"data/other.md"})),
        call("null", "read", json!({"ref":null})),
        call("duplicate", "read", json!({"path":"data/other.md","max_bytes":5,"limit":4})),
        call("pages", "read", json!({"path":"bad.pdf","pages":"1-17"})),
        call("unlisted", "image", json!({"path":"missing.png"})),
        call("names", "glob", json!({"path":"data","pattern":"deep/*.md"})),
        call("lines", "grep", json!({"path":"data","pattern":"needle","glob":"deep/*.md"})),
        call("misuse", "glob", json!({"pattern":"*.md","regex":true})),
    ]);
    harness.process_pending_tools("combined").await.unwrap();
    assert_eq!(harness.pending_tools("combined").unwrap(), [reference]);
    let completed = results(&harness, "combined");
    assert_eq!(completed.len(), 9);
    for id in ["mixed", "null", "duplicate", "pages", "unlisted", "misuse"] {
        assert!(completed[id].is_error, "{id}");
    }
    let output = |id: &str| serde_json::from_str::<Value>(&text_of(&completed[id])).unwrap();
    assert_eq!(output("local")["text"], "needle");
    assert_eq!(output("names")["entries"], json!([{"path":"data/deep/keep.md","kind":"file","size_bytes":9}]));
    assert_eq!(output("lines")["matches"], json!([{"path":"data/deep/keep.md",
        "line_number":2,"byte_offset":3,"text":"needle","text_truncated":false}]));
    assert_eq!(harness.read_tool_call("combined", "local").unwrap().call, text);
}
