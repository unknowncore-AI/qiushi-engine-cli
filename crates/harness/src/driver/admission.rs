//! Bind prepared native requests to their original Run revision before any
//! physical model call. A changed boundary is prepared again without a charge.
use super::AdmittedAttempt;
use crate::{
    budgets, domain_control,
    store::{emit, now},
    Harness, HarnessError, Result,
};
use aros_protocol::*;
use aros_storage::params;
use serde_json::{json, Value};
use uuid::Uuid;

impl Harness {
    #[cfg(test)]
    pub(crate) fn begin_attempt(&self, id: &str, revision: u64, pending: Option<String>, request: &Value, model: &ModelConfig) -> Result<Option<(String, String)>> {
        self.begin_attempt_prepared(id, revision, pending, request, model, &[], &budgets::RequestForecast::default())
            .map(|attempt| attempt.map(|accepted| accepted.identity))
    }

    pub(crate) fn begin_attempt_prepared(
        &self,
        id: &str,
        revision: u64,
        pending: Option<String>,
        request: &Value,
        model: &ModelConfig,
        prepared: &[crate::store::messages::PreparedMessage],
        forecast: &budgets::RequestForecast,
    ) -> Result<Option<AdmittedAttempt>> {
        // The request is already prepared. Encoding it has no mutable ledger
        // dependency; admission still checks control and shared budget below.
        let request_body = serde_json::to_string(request)?;
        let text_bytes = crate::context_pressure::text_bytes(request, request_body.len() as u64);
        self.inner.store.mutate_state(id,|transaction,snapshot| {
            domain_control::enforce(transaction,snapshot)?;
            if matches!(snapshot.status,RunStatus::Paused|RunStatus::Cancelling|RunStatus::Cancelled) {return Ok(None);}
            if snapshot.status != RunStatus::Running || snapshot.revision != revision
                || snapshot.pending_model_update.is_some()
            {
                return Ok(None);
            }
            #[cfg(feature = "licensing")]
            if !self.license_admission(transaction, snapshot)? { return Ok(None); }
            if pending.is_none() && transaction.query_row(crate::store::queries::HAS_INPUTS, [id], |row| row.get::<_,bool>(0))? {
                return Ok(None);
            }
            let run_left = snapshot.spec.budget.max_total_tokens
                .map(|limit| budgets::run_usage(transaction, id).map(|u| limit.saturating_sub(u.known_total_tokens)))
                .transpose()?;
            let group = budgets::group_allowance(transaction, id)?;
            let group_left = group.map(|(_, left)| left);
            if run_left == Some(0) || group_left == Some(0) {
                let (reason, message) = if run_left == Some(0) {
                    ("budget", "total token budget reached")
                } else {
                    ("budget_group", "shared model token budget reached")
                };
                snapshot.status = RunStatus::Waiting;
                snapshot.waiting_reason = Some(reason.into());
                snapshot.error = Some(HarnessError::InvalidRequest(message.into()).info());
                emit(transaction, snapshot, RunEventKind::StatusChanged,
                    json!({"status":snapshot.status,"waiting_reason":reason,"error":snapshot.error}))?;
                return Ok(None);
            }
            let group_limit = group.map(|(limit, _)| limit);
            // A shorter answer may fit. The input is already prepared, even when
            // no peer is holding any allowance and the last reply settled in full.
            let input = forecast.estimated_input.filter(|&tokens|
                run_left.is_some_and(|left| tokens > left) || group_left.is_some_and(|left| tokens > left));
            let input_floor = input.map(|tokens| budgets::RequestForecast {
                request_tokens: Some(tokens), input_only: true, ..Default::default()
            });
            let forecast = input_floor.as_ref().unwrap_or(forecast);
            let working = snapshot.finalization.is_none() && pending.is_none();
            let last_work = pending.is_none() && snapshot.finalization.as_ref().is_some_and(|state|
                state.stage == RunFinalizationStage::LastWork && snapshot.turn_count < state.last_work_turn)
                && crate::output_continuation::unfinished_response(&snapshot.messages).is_none();
            let required = forecast.request_tokens.map(|request| {
                if working { request.saturating_add(forecast.remaining_closing_tokens.unwrap_or(0)) }
                else if last_work { forecast.last_work_and_answer_tokens.unwrap_or(request) }
                else { request }
            });
            let pressure = budgets::admission_pressure(transaction, snapshot, group_limit, required, forecast.input_only)?;
            if !pressure.is_empty() {
                if snapshot.spec.finalization.is_some() && required != forecast.request_tokens
                    && budgets::admission_pressure(transaction, snapshot, group_limit, forecast.request_tokens, false)?.is_empty()
                {
                    crate::finalization::budget_closing(transaction, snapshot, &pressure, forecast)?;
                    return Ok(None);
                }
                snapshot.status = RunStatus::Waiting;
                let (reason, error) = budgets::admission_wait(transaction, snapshot, forecast, pressure)?;
                snapshot.waiting_reason = Some(reason.into());
                snapshot.error = Some(error);
                emit(transaction, snapshot, RunEventKind::StatusChanged, json!({"status":snapshot.status,"waiting_reason":snapshot.waiting_reason,"error":snapshot.error}))?;
                return Ok(None);
            }
            let turn_id = pending.unwrap_or_else(||Uuid::new_v4().to_string());
            let exists:bool = transaction.query_row(crate::store::queries::TURN_EXISTS,[&turn_id],|row|row.get(0))?;
            if !exists {
                if snapshot.spec.budget.max_turns.is_some_and(|limit| snapshot.turn_count >= limit) {
                    snapshot.status=RunStatus::Waiting;snapshot.waiting_reason=Some("budget".into());
                    snapshot.error=Some(HarnessError::InvalidRequest("maximum model turns reached".into()).info());
                    emit(transaction,snapshot,RunEventKind::StatusChanged,json!({"status":snapshot.status,"waiting_reason":snapshot.waiting_reason,"error":snapshot.error}))?;
                    return Ok(None);
                }
                if !crate::finalization::admit_turn(transaction, snapshot)? {return Ok(None);}
                snapshot.turn_count += 1;
                transaction.execute(crate::store::queries::INSERT_TURN,params![turn_id,id,snapshot.turn_count,request_body])?;
            } else { transaction.execute(crate::store::queries::REQUEST_TURN,[&turn_id])?; }
            crate::store::messages::upsert(transaction, id, prepared)?;
            let attempt_id=Uuid::new_v4().to_string();
            if exists {
                transaction.execute(crate::store::queries::INSERT_RETRY, params![attempt_id, turn_id, now(), request_body])?;
            } else if transaction.is_postgres() {
                // Only the new Turn has the exact wire body. A retry may use a different route.
                transaction.execute(crate::store::queries::INSERT_FIRST_ATTEMPT, params![attempt_id, turn_id, now()])?;
            } else {
                transaction.execute(crate::store::queries::INSERT_ATTEMPT, params![attempt_id, turn_id, now(), request_body])?;
            }
            transaction.execute(crate::store::queries::INSERT_TURN_MODEL,
                params![attempt_id,serde_json::to_string(model)?,text_bytes])?;
            snapshot.waiting_reason = None;
            transaction.execute(crate::store::queries::INSERT_ATTEMPT_USAGE,params![attempt_id,id])?;
            let allocated = budgets::retain_reservation(transaction, snapshot, model, &attempt_id, forecast, group_limit)?;
            emit(transaction,snapshot,RunEventKind::TurnStarted,json!({"turn_id":turn_id,"attempt_id":attempt_id,"turn_count":snapshot.turn_count,"model":model,"finalization":snapshot.finalization,
                "budget_forecast":{"request_tokens":forecast.request_tokens,"input_only":forecast.input_only,"remaining_closing_tokens":forecast.remaining_closing_tokens,"allocated_closing_tokens":allocated}}))?;
            Ok(Some(AdmittedAttempt { identity: (turn_id, attempt_id), body: request_body }))
        })
    }
}

#[cfg(all(test, unix))]
#[path = "../../../storage/tests/support/postgres.rs"]
mod postgres;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ModelClient;
    use aros_execution::LocalExecutor;
    use std::sync::Arc;

    #[test]
    fn admission_reads_the_replaced_context_and_keeps_the_spirit_branch_marker() {
        let root = tempfile::tempdir().unwrap();
        let executor = Arc::new(
            LocalExecutor::open(root.path().join("workspace"), root.path().join("execution")).unwrap(),
        );
        let harness = Harness::open(root.path().join("harness.sqlite"), executor.clone()).unwrap();
        for kind in [DomainKind::ResearchStep, DomainKind::Spirit] {
            let id = kind.as_str();
            let mut initial = Message::text("initial", MessageRole::User, "Original input");
            if kind == DomainKind::Spirit {
                initial.provider_extensions.insert("aros".into(), json!({"observation":"dialogue_branch"}));
            }
            harness.submit_run(RunSpec {
                run_id: id.into(),
                scope: Scope { user_id: "owner".into(), workspace_id: "research".into(), ..Default::default() },
                domain: DomainRef { kind, id: id.into(), ..Default::default() },
                model: ModelConfig { base_url: "http://127.0.0.1:9/v1".into(), model: "fixture".into(), ..Default::default() },
                messages: vec![initial.clone()],
                finalization: Some(RunFinalizationPolicy {
                    last_work_instructions: "Finish the work.".into(),
                    final_response_instructions: "Return the answer.".into(),
                    ..Default::default()
                }),
                workspace_root: executor.workspace().root().to_string_lossy().into(),
                ..Default::default()
            }).unwrap();
            let paused = harness.pause(id).unwrap();
            let current = vec![
                Message::text("system", MessageRole::System, "Use selected context."),
                Message::text("current", MessageRole::User, "New input"),
            ];
            let replaced = harness.update_context_command(id, ContextUpdateRequest {
                command_id: format!("select-{id}"), expected_revision: Some(paused.revision),
                source_ref: "selection".into(), messages: current.clone(), ..Default::default()
            }).unwrap();
            let mut input = harness.inner.store.model_input(id).unwrap();
            assert_eq!(input.revision, replaced.revision);
            assert_eq!(input.messages, current);
            assert_eq!(input.spec.messages.is_empty(), kind != DomainKind::Spirit);
            assert_eq!(crate::runtime_observation::advise_long_context(&mut input, 250_000, false),
                kind == DomainKind::ResearchStep);
            let snapshot = harness.get_run(id).unwrap();
            assert_eq!(snapshot.spec.messages, [initial]);
            assert_eq!(snapshot.messages, current);
        }
    }

    #[test]
    fn late_human_input_and_model_changes_reprepare_before_creating_an_attempt() {
        check_attempt_requests(Default::default());
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "isolated PostgreSQL fixture; set AROS_TEST_PG_BIN and AROS_TEST_PG_SHARE"]
    fn postgres_first_attempt_and_rerouted_retry_retain_their_own_requests() {
        use aros_storage::{BackendConfig, PostgresConfig, StoreConfig, TlsMode};
        let pg = postgres::Pg::launch();
        let reference = "AROS_ADMISSION_TEST_PG";
        std::env::set_var(reference, format!("host=localhost port={} user=aros_fixture dbname=postgres", pg.port));
        check_attempt_requests(StoreConfig {
            namespace: "admission".into(),
            backend: BackendConfig::Postgres(PostgresConfig {
                connection_ref: reference.into(),
                tls_mode: TlsMode::VerifyFull,
                tls_ca_file: Some(pg.directory.path().join("server.crt")),
                connect_timeout_ms: 3000,
                operation_timeout_ms: 10000,
            }),
        });
    }

    fn check_attempt_requests(storage: aros_storage::StoreConfig) {
        let root = tempfile::tempdir().unwrap();
        let executor = Arc::new(
            LocalExecutor::open(root.path().join("workspace"), root.path().join("execution"))
                .unwrap(),
        );
        let harness = Harness::open_with_storage(
            root.path().join("harness.sqlite"), executor.clone(), Default::default(), storage.clone(),
        ).unwrap();
        harness
            .submit_run(RunSpec {
                run_id: "admission".into(),
                scope: Scope {
                    user_id: "owner".into(),
                    workspace_id: "research".into(),
                    ..Default::default()
                },
                model: ModelConfig {
                    base_url: "http://127.0.0.1:9/v1".into(),
                    model: "original".into(),
                    ..Default::default()
                },
                messages: vec![Message::text(
                    "goal",
                    MessageRole::User,
                    "Original question",
                )],
                workspace_root: executor.workspace().root().to_string_lossy().into(),
                ..Default::default()
            })
            .unwrap();
        assert!(!harness.should_stop("admission").unwrap());
        let before = harness.get_run("admission").unwrap();
        let body = ModelClient::request_body(&before.spec, &before.messages).unwrap();
        harness
            .send_input(
                "admission",
                Message::text(
                    "correction",
                    MessageRole::User,
                    "Use the corrected question",
                ),
            )
            .unwrap();
        assert!(harness
            .begin_attempt(
                "admission",
                before.revision,
                None,
                &body,
                &before.spec.model
            )
            .unwrap()
            .is_none());
        let after = harness.get_run("admission").unwrap();
        assert!(harness
            .begin_attempt("admission", after.revision, None, &body, &after.spec.model)
            .unwrap()
            .is_none());
        assert_eq!(harness.get_run("admission").unwrap().turn_count, 0);
        harness.apply_inputs("admission").unwrap();
        let prepared = harness.get_run("admission").unwrap();
        let body = ModelClient::request_body(&prepared.spec, &prepared.messages).unwrap();
        assert!(body.to_string().contains("Use the corrected question"));

        // The route may change after applying the previous update but before
        // reading the snapshot used for preparation, even at a matching revision.
        let queued = harness.update_model_command("admission", ModelUpdateRequest {
            command_id: "during-preparation".into(),
            model: ModelConfig { model: "intermediate".into(), ..prepared.spec.model.clone() },
            fallback_models: vec![],
            expected_revision: Some(prepared.revision),
        }).unwrap();
        assert!(queued.pending_model_update.is_some());
        assert!(harness.begin_attempt("admission", queued.revision, None, &body, &queued.spec.model)
            .unwrap().is_none());
        assert!(harness.apply_pending_model_update("admission").unwrap());

        let paused = harness.pause("admission").unwrap();
        let mut model = paused.spec.model.clone();
        model.model = "chosen-later".into();
        harness
            .update_model_command(
                "admission",
                ModelUpdateRequest {
                    command_id: "late-model".into(),
                    model,
                    fallback_models: vec![],
                    expected_revision: Some(paused.revision),
                },
            )
            .unwrap();
        harness.resume("admission").unwrap();
        assert!(!harness.should_stop("admission").unwrap());
        assert!(harness
            .begin_attempt(
                "admission",
                prepared.revision,
                None,
                &body,
                &prepared.spec.model
            )
            .unwrap()
            .is_none());
        let current = harness.get_run("admission").unwrap();
        assert_eq!(current.turn_count, 0);
        let body = ModelClient::request_body(&current.spec, &current.messages).unwrap();
        assert_eq!(body["model"], "chosen-later");
        let (turn, attempt) = harness
            .begin_attempt(
                "admission",
                current.revision,
                None,
                &body,
                &current.spec.model,
            )
            .unwrap()
            .unwrap();
        assert_eq!(harness.get_run("admission").unwrap().turn_count, 1);

        // A physical retry belongs to this admitted Turn. A newer human message
        // stays queued until that attempt settles instead of rewriting it.
        harness
            .record_attempt_error(
                "admission",
                &turn,
                &attempt,
                &HarnessError::Provider("temporary interruption".into()),
                "failed",
            )
            .unwrap();
        harness
            .send_input(
                "admission",
                Message::text("next", MessageRole::User, "For the next turn"),
            )
            .unwrap();
        for _ in 0..2 {
            let state = harness.get_run("admission").unwrap();
            let (_, duplicate) = harness.begin_attempt("admission", state.revision,
                Some(turn.clone()), &body, &state.spec.model).unwrap().unwrap();
            let source: String = harness.inner.store.reader().unwrap().query_row(aros_storage::Sql::new(
                "exact retry source",
                "SELECT request_source FROM model_attempts WHERE attempt_id=?1 AND request IS NULL",
                "SELECT request_source FROM model_attempts WHERE attempt_id=$1 AND request IS NULL",
            ), [&duplicate], |row| row.get(0)).unwrap();
            assert_eq!(source, attempt);
            assert_eq!(harness.read_model_attempt("admission", &duplicate).unwrap().request, body);
            harness.record_attempt_error("admission", &turn, &duplicate,
                &HarnessError::Provider("temporary interruption".into()), "failed").unwrap();
        }
        let retry = harness.get_run("admission").unwrap();
        let (pending, request) = harness.pending_turn("admission").unwrap().unwrap();
        assert_eq!(pending, turn);
        assert!(!request.to_string().contains("For the next turn"));
        assert_eq!(request, body);
        let mut alternate = retry.spec.model.clone();
        alternate.model = "alternate".into();
        let mut wire = request;
        wire["model"] = json!(alternate.model);
        let (retried, second) = harness
            .begin_attempt("admission", retry.revision, Some(pending), &wire, &alternate)
            .unwrap()
            .unwrap();
        assert_eq!(retried, turn);
        assert_eq!(harness.read_model_attempt("admission", &attempt).unwrap().request, body);
        assert_eq!(harness.read_model_attempt("admission", &second).unwrap().request, wire);
        assert_eq!(harness.get_run("admission").unwrap().turn_count, 1);

        // Only the rejected physical route carries a deadline across restart.
        // Replaying the same failure must not record a second deadline.
        let limited = HarnessError::Model {
            code: "rate_limited".into(), message: "Busy".into(), retryable: true,
            retry_after_ms: Some(60_000), details: Default::default(),
        };
        let until = chrono::Utc::now().timestamp_millis() + 60_000;
        for _ in 0..2 {
            harness.settle_attempt_error("admission", &turn, &second, &limited, "failed", Some(until)).unwrap();
        }
        drop(harness);
        let reopened = Harness::open_with_storage(
            root.path().join("harness.sqlite"), executor, Default::default(), storage,
        ).unwrap();
        let limits = &reopened.inner.scheduler.limits;
        assert!(limits.admission(&(&alternate).into(), false).is_err());
        assert!(limits.admission(&(&retry.spec.model).into(), false).is_ok());
        alternate.credential_ref = Some("connection:independent".into());
        assert!(limits.admission(&(&alternate).into(), false).is_ok());
    }

    #[test]
    fn budget_updates_win_over_stale_observations_and_apply_at_physical_admission() {
        let root = tempfile::tempdir().unwrap();
        let executor = Arc::new(LocalExecutor::open(root.path().join("workspace"), root.path().join("execution")).unwrap());
        let harness = Harness::open(root.path().join("harness.sqlite"), executor.clone()).unwrap();
        harness.submit_run(RunSpec {
            run_id: "budget-boundary".into(),
            scope: Scope { user_id: "owner".into(), workspace_id: "research".into(), ..Default::default() },
            model: ModelConfig { base_url: "http://127.0.0.1:9/v1".into(), model: "model".into(), ..Default::default() },
            budget: RunBudget { max_turns: Some(1), ..Default::default() },
            messages: vec![Message::text("goal", MessageRole::User, "Continue the research")],
            workspace_root: executor.workspace().root().to_string_lossy().into(),
            ..Default::default()
        }).unwrap();
        assert!(!harness.should_stop("budget-boundary").unwrap());
        let before = harness.get_run("budget-boundary").unwrap();
        let body = ModelClient::request_body(&before.spec, &before.messages).unwrap();
        let (turn, attempt) = harness.begin_attempt("budget-boundary", before.revision, None, &body, &before.spec.model).unwrap().unwrap();
        harness.commit_reply("budget-boundary", &turn, &attempt, &crate::model::ModelReply {
            raw: json!({"message":"intermediate result"}),
            message: Message::text("result", MessageRole::Assistant, "An intermediate result"),
            usage: Usage::default(), finish_reason: "stop".into(),
        }).unwrap();
        let old_limit = harness.get_run("budget-boundary").unwrap();
        assert_eq!(old_limit.turn_count, 1);
        let paused = harness.pause("budget-boundary").unwrap();
        harness.update_budget_command("budget-boundary", BudgetUpdateRequest {
            command_id: "increase".into(), budget: RunBudgetPatch { max_turns: Some(Some(2)), ..Default::default() },
            expected_revision: Some(paused.revision),
        }).unwrap();
        harness.resume("budget-boundary").unwrap();
        assert!(!harness.should_stop("budget-boundary").unwrap());
        assert!(harness.budget_allows_turn(&old_limit).unwrap());
        let raised = harness.get_run("budget-boundary").unwrap();
        assert_eq!(raised.status, RunStatus::Running);
        let body = ModelClient::request_body(&raised.spec, &raised.messages).unwrap();
        let (turn, attempt) = harness.begin_attempt("budget-boundary", raised.revision, None, &body, &raised.spec.model).unwrap().unwrap();
        harness.commit_reply("budget-boundary", &turn, &attempt, &crate::model::ModelReply {
            raw: json!({"message":"second result"}),
            message: Message::text("result-2", MessageRole::Assistant, "Another intermediate result"),
            usage: Usage::default(), finish_reason: "stop".into(),
        }).unwrap();
        // Admission independently respects the current cap, including a Run
        // which reached it while waiting for a model slot.
        let capped = harness.get_run("budget-boundary").unwrap();
        let body = ModelClient::request_body(&capped.spec, &capped.messages).unwrap();
        assert!(harness.begin_attempt("budget-boundary", capped.revision, None, &body, &capped.spec.model).unwrap().is_none());
        let retained = harness.get_run("budget-boundary").unwrap();
        assert_eq!(retained.turn_count, 2);
        assert_eq!(retained.waiting_reason.as_deref(), Some("budget"));
        assert_eq!(retained.messages.len(), 3);
    }

}
