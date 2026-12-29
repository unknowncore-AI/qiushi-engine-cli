#![cfg(target_os = "linux")]

use aros_execution::{ExecutionPolicy, ExecutorOptions, LocalExecutor};
use aros_protocol::{ExecutionRequest, ExecutionStatus, ExternalAccess};
use std::{fs, path::Path, time::Duration};

#[test]
fn restricted_jobs_can_use_installed_fonts_and_tex_formats() {
    let inputs = [
        "/etc/fonts/fonts.conf",
        "/var/lib/texmf/web2c/pdftex/pdflatex.fmt",
    ];
    let mut command = String::new();
    for path in inputs {
        if Path::new(path).is_file() {
            command.push_str(&format!("test -r {path} && ! test -w {path} || exit 1\n"));
        }
    }
    if command.is_empty() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let work = temp.path().join("work");
    fs::write(temp.path().join("outside"), "unrelated").unwrap();
    let options = ExecutorOptions {
        background_supervisor: Some(env!("CARGO_BIN_EXE_aros-execution-supervisor").into()),
        policy: ExecutionPolicy {
            filesystem: ExternalAccess::None.into(),
            ..Default::default()
        },
        ..Default::default()
    };
    let executor =
        LocalExecutor::open_with_options(&work, &temp.path().join("state"), options).unwrap();
    command.push_str("test ! -e ../outside");
    executor
        .start_background(ExecutionRequest {
            execution_id: "typeset".into(),
            command: vec!["/bin/sh".into(), "-c".into(), command],
            ..Default::default()
        })
        .unwrap();
    let result = executor.wait("typeset", Duration::from_secs(15)).unwrap();
    assert_eq!(result.status, ExecutionStatus::Completed, "{result:?}");
}
