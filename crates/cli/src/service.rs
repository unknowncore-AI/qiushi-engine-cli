//! Local product lifecycle. Research and model loops remain in their owners.
mod access;
mod binding;
mod config;
mod platform;
mod product;
mod runtime;
mod state_relocation;
mod store;
mod supervisor;
mod workspace;

pub(crate) use platform::prepare_cli_stdio;
pub(crate) use product::*;

use aros_protocol::{ErrorInfo, ServiceReceipt};
use binding::Binding;
use clap::{Args, Subcommand};
use std::{
    error::Error,
    fs::{File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use store::{Control, Store};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

pub(crate) fn client_state_dir(explicit: Option<&Path>) -> Result<PathBuf> {
    let selected = product::selected_data_dir(explicit)?;
    Ok(local_data(&selected)?.0.join("client"))
}

fn local_data(selected: &Path) -> Result<(PathBuf, Binding)> {
    let source = product::directory(selected)?;
    let root = aros_state_layout::resolve_state_directory(&source)?;
    let binding = Binding::selected(selected, &[&source, &root])?;
    binding.open(&root)?;
    Ok((root, binding))
}

#[derive(Subcommand)]
pub enum ServiceCommand {
    /// Start the common host and research worker independently of this CLI.
    Up(UpArgs),
    /// Read this data directory's managed instance identity and state.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Stop only this managed instance, preserving its research and settings.
    Down {
        #[arg(long)]
        json: bool,
        /// Seconds to wait for graceful research and Harness shutdown.
        #[arg(long, default_value_t = 120, value_parser = clap::value_parser!(u64).range(1..=3600))]
        timeout: u64,
        /// Force remaining owned processes only after the graceful timeout.
        #[arg(long)]
        force: bool,
    },
    #[command(
        about = "Move stopped control state outside research files while preserving existing references"
    )]
    RelocateState {
        #[arg(long)]
        destination: PathBuf,
        #[arg(long)]
        json: bool,
    },
    #[command(
        about = "Read filesystem access supported by the selected Host without starting services"
    )]
    AccessSupport(access::AccessSupportArgs),
    #[command(hide = true)]
    Supervise {
        #[arg(long)]
        instance_id: String,
    },
}

#[derive(Args, Default)]
pub struct UpArgs {
    /// Human identity for this personal installation's inbox and conversation attribution.
    #[arg(long, env = product::PERSONAL_USER_ID)]
    personal_user_id: Option<String>,
    #[command(flatten)]
    installation: product::Installation,
    /// Choose the research directory on first start. Later starts reuse the saved workspace.
    #[arg(long)]
    workspace: Option<PathBuf>,
    /// Local program access outside the workspace. This does not extend file commands or mounts.
    /// Omit to keep the saved mode (initially read_write).
    #[arg(long, value_name = "none|read|read_write")]
    external_access: Option<aros_protocol::ExternalAccess>,
    #[arg(long, env = product::HOST_BINARY)]
    host_binary: Option<PathBuf>,
    /// Independent background execution supervisor selected for this instance.
    #[arg(long, env = product::EXECUTION_SUPERVISOR)]
    execution_supervisor: Option<PathBuf>,
    #[arg(long, env = product::PYTHON)]
    python: Option<PathBuf>,
    /// Repository root, research package root, or source directory; otherwise use the installed module.
    #[arg(long, env = product::RESEARCH_ROOT)]
    research_root: Option<PathBuf>,
    /// Optional Universe executable. It is invoked by research, not a resident service.
    #[arg(long, env = product::UNIVERSE_BINARY)]
    universe: Option<PathBuf>,
    /// Host loopback port; omit to retain the saved port, or use zero for a new available port.
    #[arg(long)]
    port: Option<u16>,
    /// Research loopback port; omit to retain the saved port, or use zero for a new available port.
    #[arg(long)]
    research_port: Option<u16>,
    #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u64).range(1..=600))]
    startup_timeout: u64,
    #[arg(long)]
    json: bool,
}

pub(super) fn error(code: &str, message: impl Into<String>) -> ErrorInfo {
    ErrorInfo {
        code: code.into(),
        message: message.into(),
        ..Default::default()
    }
}

fn empty(data_dir: &Path) -> ServiceReceipt {
    ServiceReceipt {
        state: "stopped".into(),
        data_dir: data_dir.to_string_lossy().into_owned(),
        workspace_root: config::default_workspace(data_dir)
            .unwrap_or_else(|_| data_dir.join("Research"))
            .to_string_lossy()
            .into_owned(),
        ..Default::default()
    }
}

fn observe(data_dir: &Path) -> Result<ServiceReceipt> {
    Ok(observe_control(data_dir)?.0)
}

fn observe_control(data_dir: &Path) -> Result<(ServiceReceipt, Option<Control>)> {
    let path = data_dir.join("service/receipt.json");
    let saved = store::read::<ServiceReceipt>(&path)?;
    let control = store::read::<Control>(&data_dir.join("service/control.json"))?;
    let mut receipt = match saved {
        Some(receipt) => receipt,
        None => match store::read::<config::Config>(&data_dir.join("service/config.json"))? {
            Some(config) => supervisor::initial(&config),
            None if control.is_none() => return Ok((empty(data_dir), None)),
            None => {
                return Err(
                    "Missing service configuration and receipt for this control channel".into(),
                )
            }
        },
    };
    if let Some(control) = control.filter(|c| Some(&c.instance_id) == receipt.instance_id.as_ref())
    {
        let status = store::contact(&control, "status", false);
        let responded = status.is_ok();
        if let Ok(current) = status {
            let owner = Path::new(&current.data_dir);
            if owner != data_dir
                && !(owner.is_absolute() && same_file::is_same_file(owner, data_dir)?)
            {
                return Err("The running service belongs to a different data directory".into());
            }
            if store::owner_held(data_dir)? {
                return Ok((current, Some(control)));
            }
        }
        if responded || !matches!(receipt.state.as_str(), "stopped" | "failed") {
            receipt = store::read::<ServiceReceipt>(&path)?
                .filter(|saved| saved.instance_id == receipt.instance_id)
                .unwrap_or(receipt);
        }
        if responded && !matches!(receipt.state.as_str(), "stopped" | "failed") {
            return Err("The supervisor is not holding this data directory's owner lock".into());
        }
    }
    if !matches!(receipt.state.as_str(), "stopped" | "failed") {
        receipt.state = "unknown".into();
        receipt.error = Some(error("supervisor_unreachable", "The recorded supervisor is unavailable. No recorded PID was signalled; inspect the managed logs and any surviving instance before restarting."));
    }
    receipt.data_dir = data_dir.to_string_lossy().into_owned();
    Ok((receipt, None))
}

fn up(data_dir: &Path, mut binding: Binding, args: &UpArgs) -> Result<ServiceReceipt> {
    let store = binding.open_for_start(data_dir)?;
    let started = Instant::now();
    let (operation, old, existing, owner) = loop {
        let operation = store.operation_lock()?;
        if aros_state_layout::resolve_state_directory(data_dir)? != data_dir {
            return Err(
                "Control state moved while this command was waiting; repeat service up".into(),
            );
        }
        let old = store.bound_config(data_dir, &binding)?;
        let existing = observe(data_dir)?;
        if matches!(existing.state.as_str(), "ready" | "starting") {
            break (operation, old, existing, None);
        }
        if let Some(owner) = store.owner_lock()? {
            break (operation, old, existing, Some(owner));
        }
        // A worker failure is reported before the remaining processes finish
        // saving their work. Leave shutdown available and recheck ownership
        // and configuration in case another client starts the replacement.
        if existing.instance_id.is_none()
            || !matches!(existing.state.as_str(), "failed" | "stopping" | "stopped")
            || started.elapsed() >= Duration::from_secs(args.startup_timeout)
        {
            return Err("A supervisor still owns this data directory; read service status before starting another instance.".into());
        }
        drop(operation);
        std::thread::sleep(Duration::from_millis(80));
    };
    let Some(owner) = owner else {
        let config = old.ok_or("The running instance has no saved startup configuration")?;
        if !config::same_requested(args, &config)? {
            return Err("This data directory already has a running instance with different configuration; stop it explicitly before changing startup paths or ports.".into());
        }
        binding.reconnect(&config)?;
        if existing.state == "ready" {
            return Ok(existing);
        }
        drop(operation);
        return wait_for_startup(&store, &config, None, None);
    };
    if old.is_none() && existing.instance_id.is_some() {
        return Err(format!(
            "Missing service/config.json for the recorded instance at {}. Restore the original configuration or choose a new --data-dir.",
            data_dir.display()
        ).into());
    }
    if supervisor::owned_endpoint_alive(&existing) {
        return Err("A matching managed service remains reachable without its supervisor. Refusing to start a second owner; inspect service status and logs.".into());
    }
    let previous_access = old
        .as_ref()
        .and_then(|value| value.external_access)
        .unwrap_or(aros_protocol::ExternalAccess::ReadWrite);
    let executions = args
        .external_access
        .filter(|access| *access != previous_access)
        .map(|_| {
            aros_execution::lease_offline_execution_state(&data_dir.join("host/execution"))
                .map_err(|error| format!("Cannot change filesystem access: {error}"))
        })
        .transpose()?;
    let (mut config, initial) = config::resolve(data_dir, args, old.as_ref())?;
    let _runtime_lease = config.lease_runtime()?;
    let (_workspace_start, workspace_owner) = workspace::prepare_start(
        &config.workspace,
        &mut config.workspace_identity,
        initial.then_some(&store),
    )?;
    config::prepare_workspace(&config)?;
    store.write("config.json", &config)?;
    if initial {
        std::fs::remove_file(store.root.join(workspace::PENDING_OWNER))?;
    }
    binding.remember(&config)?;
    drop(executions);
    let initial = supervisor::initial(&config);
    store.write("receipt.json", &initial)?;
    let process = (|| -> Result<Child> {
        std::fs::create_dir_all(store.root.join("logs"))?;
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(store.root.join("logs/supervisor.log"))?;
        let mut command = Command::new(std::env::current_exe()?);
        command
            .env_remove(product::HOST)
            .arg("--data-dir")
            .arg(&config.data_dir)
            .args(["service", "supervise", "--instance-id", &config.instance_id])
            .current_dir(&config.data_dir)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        platform::detach(&mut command)?;
        drop(workspace_owner);
        drop(owner);
        Ok(command.spawn()?)
    })();
    let process = match process {
        Ok(process) => process,
        Err(failure) => {
            let mut receipt = initial;
            receipt.state = "failed".into();
            receipt.error = Some(error("supervisor_start", failure.to_string()));
            store.write("receipt.json", &receipt)?;
            return Ok(receipt);
        }
    };
    wait_for_startup(&store, &config, Some(process), Some(operation))
}

fn wait_for_startup(
    store: &Store,
    config: &config::Config,
    mut process: Option<Child>,
    mut operation: Option<File>,
) -> Result<ServiceReceipt> {
    let contact_timeout = Duration::from_secs(config.startup_timeout_secs + 5);
    let mut last_contact = Instant::now();
    loop {
        let receipt = observe(&config.data_dir)?;
        if receipt.instance_id.as_deref() != Some(config.instance_id.as_str()) {
            return Err("Service startup was replaced by another instance".into());
        }
        if matches!(receipt.state.as_str(), "ready" | "failed" | "stopped") {
            return Ok(receipt);
        }
        if receipt.state != "unknown" {
            operation.take();
            last_contact = Instant::now();
        }
        let exited = match process.as_mut() {
            Some(process) => process.try_wait()?.map(|status| (process.id(), status)),
            None => None,
        };
        if let Some((pid, status)) = exited {
            let _operation = match operation.take() {
                Some(lock) => lock,
                None => store.operation_lock()?,
            };
            let mut receipt = observe(&config.data_dir)?;
            if receipt.instance_id.as_deref() != Some(config.instance_id.as_str()) {
                return Err("Service startup was replaced by another instance".into());
            }
            if matches!(receipt.state.as_str(), "ready" | "failed" | "stopped") {
                return Ok(receipt);
            }
            receipt.state = "failed".into();
            receipt.migration = None;
            receipt.supervisor_pid = Some(pid);
            receipt.error = Some(error(
                "supervisor_exited",
                format!(
                    "Supervisor exited ({status}); inspect {}",
                    store.root.join("logs/supervisor.log").display()
                ),
            ));
            store.write("receipt.json", &receipt)?;
            return Ok(receipt);
        }
        if last_contact.elapsed() >= contact_timeout {
            let mut receipt = receipt;
            receipt.error = Some(error("supervisor_unreachable", "The service supervisor did not respond. Startup was not confirmed; no shutdown was requested. Read service status and supervisor.log."));
            return Ok(receipt);
        }
        std::thread::sleep(Duration::from_millis(80));
    }
}

fn stopped_unowned(store: &Store, receipt: &ServiceReceipt) -> Result<Option<ServiceReceipt>> {
    if !matches!(receipt.state.as_str(), "failed" | "unknown") {
        return Ok(None);
    }
    let Some(_owner) = store.owner_lock()? else {
        return Ok(None);
    };
    let Some(mut stopped): Option<ServiceReceipt> = store.read("receipt.json")? else {
        return Ok(None);
    };
    if stopped.instance_id != receipt.instance_id {
        return Err("Service instance changed during shutdown".into());
    }
    if stopped.state == "stopped" {
        return Ok(Some(stopped));
    }
    if stopped.state == "failed"
        && stopped
            .processes
            .iter()
            .any(|process| !matches!(process.state.as_str(), "stopped" | "failed"))
    {
        return Ok(None);
    }
    if supervisor::owned_endpoint_alive(&stopped) {
        return Ok(None);
    }
    if stopped.state != "failed" {
        stopped.error = receipt.error.clone();
        for process in &mut stopped.processes {
            if !matches!(process.state.as_str(), "stopped" | "failed") {
                process.state = "unknown".into();
            }
        }
    }
    stopped.state = "stopped".into();
    stopped.migration = None;
    store.write("receipt.json", &stopped)?;
    Ok(Some(stopped))
}

fn down(data_dir: &Path, binding: &Binding, timeout: u64, force: bool) -> Result<ServiceReceipt> {
    if !data_dir.join("service").exists() {
        return Ok(empty(data_dir));
    }
    let store = Store::open(data_dir)?;
    let _operation = store.operation_lock()?;
    if aros_state_layout::resolve_state_directory(data_dir)? != data_dir {
        return Err(
            "Control state moved while this command was waiting; repeat service down".into(),
        );
    }
    binding.open(data_dir)?;
    let (current, control) = observe_control(data_dir)?;
    if current.state == "stopped" {
        return Ok(current);
    }
    if let Some(stopped) = stopped_unowned(&store, &current)? {
        return Ok(stopped);
    }
    let Some(control) = control else {
        return Ok(current);
    };
    let mut deadline = Instant::now() + Duration::from_secs(timeout);
    let mut forced = false;
    let mut acknowledged = false;
    let mut contact_error = None;
    loop {
        if !acknowledged {
            match store::contact(&control, "shutdown", forced) {
                Ok(_) => {
                    acknowledged = true;
                    contact_error = None;
                }
                Err(error) => contact_error = Some(error.to_string()),
            }
        }
        let receipt = observe(data_dir)?;
        if receipt.state == "stopped" {
            return Ok(receipt);
        }
        if let Some(stopped) = stopped_unowned(&store, &receipt)? {
            return Ok(stopped);
        }
        if Instant::now() >= deadline {
            if force && !forced {
                forced = true;
                acknowledged = false;
                contact_error = None;
                deadline = Instant::now() + Duration::from_secs(10);
            } else {
                let mut receipt = receipt;
                let phase = if forced { "Forced" } else { "Graceful" };
                let mut message = format!("{phase} shutdown did not complete before its timeout.");
                if let Some(error) = contact_error {
                    message.push_str(&format!(
                        " The shutdown request was not acknowledged: {error}."
                    ));
                }
                receipt.error = Some(error("shutdown_pending", message));
                return Ok(receipt);
            }
        }
        std::thread::sleep(Duration::from_millis(80));
    }
}

fn output(receipt: &ServiceReceipt, json: bool) -> Result<()> {
    if json {
        writeln!(io::stdout().lock(), "{}", serde_json::to_string(receipt)?)?;
    } else {
        let mut output = io::stdout().lock();
        if receipt.instance_id.is_none() && receipt.state == "stopped" && receipt.error.is_none() {
            writeln!(
                output,
                "No managed instance recorded.\nData: {}\nDefault workspace: {}",
                receipt.data_dir, receipt.workspace_root
            )?;
            writeln!(
                output,
                "If reopening existing work, check the selected directory and storage first."
            )?;
            return Ok(());
        }
        writeln!(output, "Research service: {}", receipt.state)?;
        if let Some(id) = &receipt.instance_id {
            writeln!(output, "Instance: {id}")?;
        }
        if let Some(url) = &receipt.host_url {
            writeln!(output, "Host: {url}")?;
        }
        writeln!(
            output,
            "Workspace: {}\nData: {}",
            receipt.workspace_root, receipt.data_dir
        )?;
        if receipt.state == "stopped" && !Path::new(&receipt.workspace_root).is_dir() {
            writeln!(output, "{}", product::WORKSPACE_UNAVAILABLE)?;
        }
        for process in &receipt.processes {
            writeln!(
                output,
                "{}: {}{}",
                process.name,
                process.state,
                process
                    .pid
                    .map(|pid| format!(" (PID {pid})"))
                    .unwrap_or_default()
            )?;
        }
        if let Some(migration) = &receipt.migration {
            writeln!(
                output,
                "Migration: {} {} -> {} ({})",
                migration.component, migration.from_version, migration.to_version, migration.stage
            )?;
        }
        if let Some(error) = &receipt.error {
            writeln!(output, "{}: {}", error.code, error.message)?;
        }
    }
    Ok(())
}

pub fn run(data_dir: Option<PathBuf>, command: ServiceCommand) -> Result<()> {
    let selected = product::selected_data_dir(data_dir.as_deref())?;
    if let ServiceCommand::AccessSupport(args) = command {
        return access::support(&selected, &args);
    }
    if let ServiceCommand::Supervise { instance_id } = command {
        return supervisor::run(
            &aros_state_layout::resolve_state_directory(&product::directory(&selected)?)?,
            &instance_id,
        );
    }
    let json = match &command {
        ServiceCommand::Up(args) => args.json,
        ServiceCommand::Status { json }
        | ServiceCommand::Down { json, .. }
        | ServiceCommand::RelocateState { json, .. } => *json,
        _ => unreachable!(),
    };
    let stop_requested = matches!(&command, ServiceCommand::Down { .. });
    let start_requested = matches!(&command, ServiceCommand::Up(_));
    let result = if let ServiceCommand::RelocateState { destination, .. } = &command {
        state_relocation::relocate(&selected, destination)
    } else {
        local_data(&selected).and_then(|(root, binding)| match &command {
            ServiceCommand::Up(args) => up(&root, binding, args),
            ServiceCommand::Status { .. } => observe(&root),
            ServiceCommand::Down { timeout, force, .. } => down(&root, &binding, *timeout, *force),
            _ => unreachable!(),
        })
    };
    let command_failed = result.is_err();
    let receipt = result.unwrap_or_else(|failure| {
        let mut receipt = match &command {
            ServiceCommand::Status { .. } => None,
            _ => local_data(&selected)
                .and_then(|(root, _)| observe(&root))
                .ok(),
        }
        .unwrap_or_else(|| ServiceReceipt {
            state: "unknown".into(),
            ..empty(&selected)
        });
        receipt.error = Some(error("service_command", failure.to_string()));
        receipt
    });
    output(&receipt, json)?;
    if !command_failed && receipt.state == "ready" {
        if let ServiceCommand::Up(args) = &command {
            args.installation.on_ready(&receipt);
        }
    }
    if command_failed
        || (start_requested && receipt.state != "ready")
        || (stop_requested && receipt.state != "stopped")
        || matches!(
            receipt.state.as_str(),
            "failed" | "unknown" | "starting" | "stopping"
        )
    {
        return Err(receipt
            .error
            .map(|error| error.message)
            .unwrap_or_else(|| format!("Service is {}", receipt.state))
            .into());
    }
    Ok(())
}

#[test]
fn only_the_live_owner_can_replace_a_missing_receipt() -> Result<()> {
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;

    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let store = Store::open(root)?;
    let owner = store.owner_lock()?.unwrap();
    let config = serde_json::json!({
        "instance_id": "original", "data_dir": root, "workspace": root.join("work"),
        "host_binary": "host", "python": "python", "python_paths": [],
        "host_port": 0, "research_port": 0, "startup_timeout_secs": 60
    });
    store.write("config.json", &config)?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let control = Control {
        instance_id: "original".into(),
        token: "test".into(),
        address: listener.local_addr()?,
    };
    store.write("control.json", &control)?;
    let mut live = supervisor::initial(&store.config()?.unwrap());
    live.state = "ready".into();
    let server = std::thread::spawn(move || {
        let mut reads = 0;
        loop {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            if BufReader::new(&stream).read_line(&mut line).unwrap() == 0 {
                return reads;
            }
            let request: store::Command = serde_json::from_str(&line).unwrap();
            assert_eq!(request.operation, "status");
            reads += 1;
            store::write_frame(&mut stream, &live).unwrap();
        }
    });
    let (active, channel) = observe_control(root)?;
    assert_eq!(active.state, "ready");
    assert!(channel.is_some());
    assert!(!store.root.join("receipt.json").exists());

    let copy = root.join("copy");
    let backup = Store::open(&copy)?;
    backup.write("receipt.json", &active)?;
    backup.write("control.json", &control)?;
    let _other = backup.owner_lock()?.unwrap();
    assert!(observe(&copy).is_err());
    drop(owner);
    assert!(run(Some(root.to_owned()), ServiceCommand::Status { json: true }).is_err());
    std::net::TcpStream::connect(control.address)?;
    assert_eq!(server.join().unwrap(), 3);
    Ok(())
}
