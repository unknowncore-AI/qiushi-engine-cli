//! The installed research interpreter is an execution environment, not only a
//! discovery file. Definitions stay in the existing versioned registry.
use super::{registry, EnvironmentConfig, EnvironmentConfigExt};
use crate::{
    backends::{invalid, transport},
    storage, LocalExecutor, PdfRendererConfig, Result,
};
use aros_protocol::{ExecutionEnvironmentRef, ExecutionRequest};
use serde_json::{json, Value};
use std::{fs, process::Command, time::Duration};

const ID: &str = "qiushi-python";
const PROBE: &str = "import json,sys,sysconfig,importlib.metadata as m;print(json.dumps({'prefix':sys.prefix,'python':sys.version,'implementation':sys.implementation.name,'abi':sysconfig.get_config_var('SOABI'),'platform':sysconfig.get_platform(),'packages':sorted((d.metadata['Name'],d.version) for d in m.distributions() if d.metadata['Name'])}))";

impl LocalExecutor {
    pub(crate) fn register_research_python(
        &self,
        config: &PdfRendererConfig,
    ) -> Result<ExecutionEnvironmentRef> {
        let output = transport::run_with_environment(
            Command::new(&config.python).args(["-I", "-B", "-X", "utf8", "-c", PROBE]),
            None,
            1024 * 1024,
            Duration::from_secs(15),
            crate::process::base_environment(self.workspace.root()),
        )?;
        if !output.success || output.truncated {
            return Err(invalid(
                "installed research Python could not describe its environment",
            ));
        }
        let mut base: Value = serde_json::from_slice(&output.stdout)?;
        let packages = base
            .as_object_mut()
            .ok_or_else(|| invalid("invalid research Python environment"))?
            .remove("packages")
            .unwrap_or_else(|| json!([]));
        let lock_bytes = serde_json::to_vec(&packages)?;
        let lock_digest = storage::sha256(&lock_bytes);
        let python_digest = storage::sha256(&fs::read(&config.python)?);
        let receipt = json!({"format_version": 1, "kind": "python-runtime", "base": base,
            "extension_python": config.python});
        let receipt_bytes = serde_json::to_vec(&receipt)?;
        let receipt_digest = storage::sha256(&receipt_bytes);
        let _dispatch = self.dispatch_lock()?;
        let entries = registry::list(&self.state_root)?;
        let mut next = 1;
        for entry in entries {
            let reference = entry.definition.reference()?;
            if reference.id != ID || entry.definition.backend_id() != "local" {
                continue;
            }
            if let Some(number) = reference.version.strip_prefix("installed-").and_then(|v| v.parse::<u64>().ok()) {
                next = next.max(number + 1);
            }
            let EnvironmentConfig::Python {
                receipt_sha256,
                python_sha256,
                lock_sha256,
                ..
            } = &entry.definition
            else {
                continue;
            };
            if entry.deployed
                && receipt_sha256 == &receipt_digest
                && python_sha256 == &python_digest
                && lock_sha256 == &lock_digest
            {
                return entry.definition.reference();
            }
        }
        let version = format!("installed-{next}");
        let materials = self.state_root.join("research-python").join(&version);
        fs::create_dir_all(&materials)?;
        let receipt_path = materials.join("environment.json");
        let lock_path = materials.join("packages.json");
        storage::atomic_write(&receipt_path, &receipt_bytes)?;
        storage::atomic_write(&lock_path, &lock_bytes)?;
        let definition = EnvironmentConfig::Python {
            image_id: None,
            id: ID.into(),
            version,
            backend_id: "local".into(),
            receipt_path: receipt_path.to_string_lossy().into_owned(),
            receipt_sha256: receipt_digest,
            python_sha256: python_digest,
            lock_path: lock_path.to_string_lossy().into_owned(),
            lock_sha256: lock_digest,
        };
        registry::save(&self.state_root, &definition, true, None)?;
        definition.reference()
    }

    pub(crate) fn default_python_environment(
        &self,
        request: &ExecutionRequest,
    ) -> Option<&ExecutionEnvironmentRef> {
        if request.environment_ref.is_some()
            || request
                .backend_id
                .as_deref()
                .is_some_and(|id| id != "local")
            || request.env.keys().any(|key| {
                ["PATH", "VIRTUAL_ENV", "PYTHONHOME", "PYTHONPATH", "PYTHONUSERBASE", "PYTHONNOUSERSITE"]
                    .iter()
                    .any(|name| {
                        if cfg!(windows) {
                            key.eq_ignore_ascii_case(name)
                        } else {
                            key.as_str() == *name
                        }
                    })
            })
        {
            return None;
        }
        let selected = python_command_index(&request.command).is_some();
        selected.then(|| self.research_environment.get()).flatten()
    }
}

// A short option group ends at the first format or output flag. Its value
// takes a separate argument only when there is nothing left in the group.
fn time_option_words(option: &str) -> Option<usize> {
    match option {
        "--format" | "--output" => Some(2),
        "--append" | "--portability" | "--verbose" | "--quiet" => Some(1),
        _ if option.starts_with("--format=") || option.starts_with("--output=") => Some(1),
        _ => {
            let flags = option.strip_prefix('-')?.trim_start_matches(['a', 'p', 'q', 'v']);
            match flags.as_bytes() {
                [] if option != "-" => Some(1),
                [b'f' | b'o'] => Some(2),
                [b'f' | b'o', ..] => Some(1),
                _ => None,
            }
        }
    }
}

// Only the executable slot of a known launcher can select an interpreter.
// Paths to other programs (including scripts named time or nice) stay literal.
pub(super) fn python_command_index(command: &[String]) -> Option<usize> {
    let mut index = 0;
    while let Some(program) = command.get(index) {
        if cfg!(windows) {
            return ["python", "python.exe", "python3", "python3.exe"]
                .iter()
                .any(|name| program.eq_ignore_ascii_case(name))
                .then_some(index);
        }
        if matches!(program.as_str(), "python" | "python3") {
            return Some(index);
        }
        let wrapper = program.strip_prefix("/usr/bin/")
            .or_else(|| program.strip_prefix("/bin/")).unwrap_or(program);
        if !matches!(wrapper, "time" | "nice" | "nohup") {
            return None;
        }
        index += 1;
        while let Some(arg) = command.get(index) {
            if arg == "--" {
                index += 1;
                break;
            }
            if !arg.starts_with('-') {
                break;
            }
            index += match (wrapper, arg.as_str()) {
                ("time", option) => time_option_words(option)?,
                ("nice", "-n" | "--adjustment") => 2,
                ("nice", option) => {
                    option.strip_prefix("--adjustment=")
                        .or_else(|| option.strip_prefix("-n"))
                        .or_else(|| option.strip_prefix('-'))?
                        .parse::<i32>().ok()?;
                    1
                }
                _ => return None,
            };
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::python_command_index;

    fn cmd(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn locates_direct_and_wrapped_default_python_invocations() {
        assert_eq!(python_command_index(&cmd(&["python", "-c", "pass"])), Some(0));
        assert_eq!(python_command_index(&cmd(&["python3", "solver.py"])), Some(0));
        assert_eq!(python_command_index(&cmd(&["/usr/bin/python3", "-c", "pass"])), None);
        if cfg!(windows) {
            assert_eq!(python_command_index(&cmd(&["Python.EXE", "run.py"])), Some(0));
            assert_eq!(python_command_index(&cmd(&["time", "python"])), None);
            return;
        }
        assert_eq!(python_command_index(&cmd(&["time", "python", "../deliverables/solver.py"])), Some(1));
        assert_eq!(python_command_index(&cmd(&["/usr/bin/time", "-p", "-o", "t.log", "python", "solver.py"])), Some(4));
        assert_eq!(python_command_index(&cmd(&["nice", "-n", "10", "python3", "solver.py"])), Some(3));
        assert_eq!(python_command_index(&cmd(&["nohup", "--", "python", "train.py"])), Some(2));
        assert_eq!(python_command_index(&cmd(&["time", "/usr/bin/python3", "solver.py"])), None);
        assert_eq!(python_command_index(&cmd(&["sh", "-c", "python solver.py"])), None);
        assert_eq!(python_command_index(&cmd(&["./time", "python", "raw"])), None);
        assert_eq!(python_command_index(&cmd(&["/project/nice", "python"])), None);
        assert_eq!(python_command_index(&cmd(&["time", "-o", "python", "printf", "ok"])), None);
        assert_eq!(python_command_index(&cmd(&["time", "-o", "log", "--", "nice", "-n", "5", "python3"])), Some(7));
        assert_eq!(python_command_index(&cmd(&["nohup", "time", "--format=%e", "python"])), Some(3));
        assert_eq!(python_command_index(&cmd(&["nice", "--help", "python"])), None);
        assert_eq!(python_command_index(&cmd(&["time", "--unknown", "python"])), None);
    }

    #[cfg(unix)]
    #[test]
    fn compact_launcher_options_keep_the_executable_and_option_values_distinct() {
        for (args, expected) in [
            (vec!["time", "-f%e", "python"], Some(2)),
            (vec!["time", "-oresults", "python3"], Some(2)),
            (vec!["time", "-qpf%e", "nice", "-n2", "python"], Some(4)),
            (vec!["nice", "-5", "python3"], Some(2)),
            (vec!["time", "-qpo", "python", "printf", "ok"], None),
            (vec!["time", "-qpfpython", "printf", "ok"], None),
            (vec!["time", "-ao", "python", "python3"], Some(3)),
            (vec!["time", "-qh", "python"], None),
            (vec!["nice", "-not-an-option", "python"], None),
            (vec!["time", "-", "python"], None),
        ] {
            assert_eq!(python_command_index(&cmd(&args)), expected, "{args:?}");
        }
    }
}
