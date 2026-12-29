use aros_execution::{
    canonical_research_path, LocalExecutor, Workspace, KNOWLEDGE_DIRECTORIES, SYSTEM_DIRECTORIES,
};
use serde_json::{json, Value};
use std::{collections::BTreeSet, fs, path::Path};

fn names(path: &Path) -> BTreeSet<String> {
    fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect()
}

#[test]
fn new_research_space_has_four_roots_and_retains_unique_buffer_content() {
    let temporary = tempfile::tempdir().unwrap();
    let workspace = Workspace::open(temporary.path()).unwrap();
    workspace
        .write("Knowledge/buffer/original", b"only copy", None)
        .unwrap();
    workspace.initialize_user_research_space().unwrap();
    assert!(workspace.root().join("Universe/README.md").is_file());
    assert!(workspace.root().join("System/connections/README.md").is_file());
    assert!(
        String::from_utf8_lossy(
            &workspace
                .read("System/connections/README.md", 0, 512)
                .unwrap()
                .data
        )
        .contains("# Connections")
    );
    assert_eq!(
        names(&workspace.root().join("Universe")),
        ["README.md", "buffer", "filter", "topics", "dreaming"]
            .map(str::to_owned)
            .into()
    );
    workspace
        .write("Universe/README.md", b"Our research directions", None)
        .unwrap();
    workspace
        .write("System/connections/README.md", b"Saved connection guide", None)
        .unwrap();
    workspace
        .write(
            "Universe/dreaming/projects/Lab/mind.md",
            b"Retained understanding",
            None,
        )
        .unwrap();
    workspace.initialize_user_research_space().unwrap();
    assert_eq!(
        workspace.read("Universe/README.md", 0, 100).unwrap().data,
        b"Our research directions"
    );
    assert_eq!(
        workspace
            .read("System/connections/README.md", 0, 100)
            .unwrap()
            .data,
        b"Saved connection guide"
    );
    assert_eq!(
        workspace
            .read("Universe/dreaming/projects/Lab/mind.md", 0, 100)
            .unwrap()
            .data,
        b"Retained understanding"
    );
    assert_eq!(
        names(workspace.root()),
        [
            "Sessions",
            "Knowledge",
            "Universe",
            "System",
        ]
        .map(str::to_owned)
        .into()
    );
    assert_eq!(
        names(&workspace.root().join("System")),
        SYSTEM_DIRECTORIES.map(str::to_owned).into()
    );
    assert_eq!(
        names(&workspace.root().join("Knowledge")),
        KNOWLEDGE_DIRECTORIES.map(str::to_owned).into()
    );
    assert_eq!(
        workspace
            .read("Knowledge/buffer/original", 0, 100)
            .unwrap()
            .data,
        b"only copy"
    );
    assert!(workspace.root().join("Knowledge/buffer/uploads").is_dir());
}

#[test]
fn relocated_environment_paths_remain_usable_without_duplicate_folders() {
    let temporary = tempfile::tempdir().unwrap();
    let workspace = Workspace::open(temporary.path()).unwrap();
    workspace.initialize_user_research_space().unwrap();
    workspace.write("System/env/lab/README.md", b"environment", None).unwrap();
    workspace.write("System/state/extensions/.workspace-layout-v2", &serde_json::to_vec(&json!({
        "from":"Extensions", "to":"System/state/extensions",
        "packages":[
            {"from":"Plugins", "to":"System/plugins", "alias_target":"System/plugins"},
            {"from":"Plugins/lab", "to":"System/env/lab", "alias_target":"../env/lab"}
        ]
    })).unwrap(), None).unwrap();
    assert_eq!(workspace.read("Plugins/lab/README.md", 0, 100).unwrap().data, b"environment");
    workspace.write("Plugins/lab/notes.txt", b"one copy", None).unwrap();
    assert!(workspace.root().join("System/env/lab/notes.txt").is_file());
    assert!(!workspace.root().join("Plugins").exists());
    #[cfg(unix)] {
        std::os::unix::fs::symlink("System/plugins", workspace.root().join("Plugins")).unwrap();
        std::os::unix::fs::symlink("../env/lab", workspace.root().join("System/plugins/lab")).unwrap();
        assert!(!workspace.list(".", 100).unwrap().entries.iter().any(|entry| entry.path == "Plugins"));
        assert!(!workspace.list_page(".", None, 100).unwrap().entries.iter().any(|entry| entry.path == "Plugins"));
        assert_eq!(workspace.read("Plugins/lab/notes.txt", 0, 100).unwrap().data, b"one copy");
        fs::remove_file(workspace.root().join("Plugins")).unwrap();
        fs::create_dir(workspace.root().join("Plugins")).unwrap();
        fs::write(workspace.root().join("Plugins/personal.txt"), b"user file").unwrap();
        assert!(workspace.list(".", 100).unwrap().entries.iter().any(|entry| entry.path == "Plugins"));
        assert_eq!(workspace.read("Plugins/personal.txt", 0, 100).unwrap().data, b"user file");
    }
}

#[test]
fn only_known_legacy_locations_are_mapped_and_owner_migration_preserves_one_store() {
    assert_eq!(
        canonical_research_path("usr/env/catalog.json").unwrap(),
        Path::new("System/env/catalog.json")
    );
    assert_eq!(
        canonical_research_path("usr/env/my-venv/bin/python").unwrap(),
        Path::new("usr/env/my-venv/bin/python")
    );
    assert_eq!(
        canonical_research_path("usr/data/original").unwrap(),
        Path::new("usr/data/original")
    );
    assert!(canonical_research_path("../other-user").is_err());
    assert!(canonical_research_path("/usr/bin/python").is_err());

    let fresh = tempfile::tempdir().unwrap();
    let workspace = Workspace::open(fresh.path()).unwrap();
    workspace.initialize_user_research_space().unwrap();
    workspace
        .write("usr/env/catalog.json", b"one current store", None)
        .unwrap();
    assert_eq!(
        fs::read(fresh.path().join("System/env/catalog.json")).unwrap(),
        b"one current store"
    );
    assert!(!fresh.path().join("usr").exists());

    let temporary = tempfile::tempdir().unwrap();
    let workspace = Workspace::open(temporary.path()).unwrap();
    workspace.initialize_user_research_space().unwrap();
    for (old, current) in [
        ("usr/universe", "Universe"),
        ("usr/uploads", "Knowledge/buffer/uploads"),
        ("Extensions/.versions", "System/state/extensions/.versions"),
    ] {
        let legacy = workspace.root().join(old);
        let destination = workspace.root().join(current);
        if destination.exists() {
            fs::create_dir_all(legacy.parent().unwrap()).unwrap();
            fs::rename(&destination, &legacy).unwrap();
        } else {
            fs::create_dir_all(&legacy).unwrap();
        }
        workspace
            .write(&format!("{old}/before"), b"old", None)
            .unwrap();
        assert!(legacy.join("before").is_file());
        assert!(!destination.exists());

        fs::create_dir_all(destination.parent().unwrap()).unwrap();
        fs::rename(&legacy, &destination).unwrap();
        assert_eq!(
            workspace
                .read(&format!("{old}/before"), 0, 100)
                .unwrap()
                .data,
            b"old"
        );
        workspace
            .write(&format!("{old}/after"), b"new", None)
            .unwrap();
        assert_eq!(fs::read(destination.join("after")).unwrap(), b"new");
        assert!(!legacy.exists());
    }
    assert!(workspace.root().join("Universe/README.md").is_file());
}

#[test]
fn generated_software_views_migrate_without_moving_existing_installations_or_notes() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("research");
    let executor = LocalExecutor::open(&root, temporary.path().join("execution")).unwrap();
    fs::create_dir_all(root.join("usr/env/scientific/bin")).unwrap();
    fs::write(
        root.join("usr/env/scientific/bin/python"),
        b"original installed executable",
    )
    .unwrap();
    fs::write(root.join("usr/env/README.md"), b"My environment notes").unwrap();
    fs::write(
        root.join("usr/env/catalog.json"),
        serde_json::to_vec(&json!({
            "_generated": "aros-software-view:v1", "environments": []
        }))
        .unwrap(),
    )
    .unwrap();
    fs::create_dir_all(root.join("usr/tool")).unwrap();
    fs::write(
        root.join("usr/tool/catalog.json"),
        serde_json::to_vec(&json!({
            "_generated": "aros-software-view:v1", "commands": []
        }))
        .unwrap(),
    )
    .unwrap();
    executor
        .workspace()
        .initialize_user_research_space()
        .unwrap();
    executor.refresh_local_software().unwrap();
    executor.refresh_local_software().unwrap();

    assert_eq!(
        fs::read(root.join("usr/env/scientific/bin/python")).unwrap(),
        b"original installed executable"
    );
    assert!(!root.join("System/env/scientific").exists());
    assert_eq!(
        fs::read(root.join("usr/env/README.md")).unwrap(),
        b"My environment notes"
    );
    for (old, current) in [
        ("usr/env/catalog.json", "System/env/catalog.json"),
        ("usr/tool/catalog.json", "System/software/catalog.json"),
    ] {
        let new = fs::read(root.join(current)).unwrap();
        assert_eq!(
            executor.workspace().read(old, 0, new.len()).unwrap().data,
            new
        );
        #[cfg(unix)]
        {
            assert!(fs::symlink_metadata(root.join(old)).unwrap().is_symlink());
            assert_eq!(fs::read(root.join(old)).unwrap(), new);
            assert!(!fs::read_link(root.join(old)).unwrap().is_absolute());
        }
        executor
            .workspace()
            .write(old, b"my customized projection", None)
            .unwrap();
        assert_eq!(
            fs::read(root.join(current)).unwrap(),
            b"my customized projection"
        );
    }
    // A later refresh preserves explicit user replacements and the old aliases
    // continue resolving that same file.
    executor.refresh_local_software().unwrap();
    assert_eq!(
        fs::read(root.join("System/software/catalog.json")).unwrap(),
        b"my customized projection"
    );
}

#[test]
fn existing_canonical_user_file_is_not_replaced_by_a_generated_legacy_view() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("research");
    let executor = LocalExecutor::open(&root, temporary.path().join("execution")).unwrap();
    fs::create_dir_all(root.join("usr/tool")).unwrap();
    let old = json!({"_generated": "aros-software-view:v1", "commands": ["old view"]});
    fs::write(
        root.join("usr/tool/catalog.json"),
        serde_json::to_vec(&old).unwrap(),
    )
    .unwrap();
    executor
        .workspace()
        .write(
            "System/software/catalog.json",
            b"My software inventory",
            None,
        )
        .unwrap();
    executor.refresh_local_software().unwrap();
    assert_eq!(
        fs::read(root.join("System/software/catalog.json")).unwrap(),
        b"My software inventory"
    );
    let retained: Value = serde_json::from_slice(
        &executor
            .workspace()
            .read("usr/tool/catalog.json", 0, 1000)
            .unwrap()
            .data,
    )
    .unwrap();
    assert_eq!(retained, old);
}

#[cfg(unix)]
#[test]
fn historical_aliases_do_not_bypass_workspace_containment() {
    let temporary = tempfile::tempdir().unwrap();
    let workspace = Workspace::open(temporary.path().join("research")).unwrap();
    workspace.initialize_user_research_space().unwrap();
    let outside = temporary.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("catalog.json"), b"external").unwrap();
    fs::remove_dir(workspace.root().join("System/env")).unwrap();
    std::os::unix::fs::symlink(&outside, workspace.root().join("System/env")).unwrap();
    assert!(workspace.read("usr/env/catalog.json", 0, 100).is_err());
    assert!(workspace
        .write("usr/env/catalog.json", b"changed", None)
        .is_err());
    assert_eq!(fs::read(outside.join("catalog.json")).unwrap(), b"external");
}

#[test]
fn generic_and_scoped_workspaces_keep_literal_source_tree_paths() {
    let temporary = tempfile::tempdir().unwrap();
    let workspace = Workspace::open(temporary.path()).unwrap();
    workspace.initialize_user_research_space().unwrap();
    workspace
        .ensure_directory("Sessions/example/workspace")
        .unwrap();
    let scoped = workspace
        .scope_directory("Sessions/example/workspace")
        .unwrap();
    scoped
        .write("usr/env/catalog.json", b"project source", None)
        .unwrap();
    assert_eq!(
        fs::read(scoped.root().join("usr/env/catalog.json")).unwrap(),
        b"project source"
    );
    assert!(!scoped.root().join("System").exists());
}

#[cfg(unix)]
#[test]
fn existing_canonical_link_to_legacy_view_is_not_reversed_into_a_loop() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("research");
    let executor = LocalExecutor::open(&root, temporary.path().join("execution")).unwrap();
    fs::create_dir_all(root.join("usr/tool")).unwrap();
    fs::create_dir_all(root.join("System/software")).unwrap();
    fs::write(
        root.join("usr/tool/catalog.json"),
        br#"{"_generated":"aros-software-view:v1"}"#,
    )
    .unwrap();
    std::os::unix::fs::symlink(
        "../../usr/tool/catalog.json",
        root.join("System/software/catalog.json"),
    )
    .unwrap();
    executor.refresh_local_software().unwrap();
    assert_eq!(
        fs::canonicalize(root.join("usr/tool/catalog.json")).unwrap(),
        fs::canonicalize(root.join("System/software/catalog.json")).unwrap()
    );
    let view: Value =
        serde_json::from_slice(&fs::read(root.join("System/software/catalog.json")).unwrap())
            .unwrap();
    assert!(view["commands"].is_array());
}
