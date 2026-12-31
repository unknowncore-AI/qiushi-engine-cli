use super::{config::Config, Binding, Result};
use aros_execution::{read_published_file, ExecutionError, Workspace};
use aros_protocol::{ServiceMigration, ServiceReceipt};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpStream},
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Control {
    pub instance_id: String,
    pub address: SocketAddr,
    pub token: String,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Command {
    pub token: String,
    pub operation: String,
    #[serde(default)]
    pub force: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub migration: Option<ServiceMigration>,
}

pub(super) struct Store {
    pub root: PathBuf,
}

impl Store {
    pub fn open(data_dir: &Path) -> Result<Self> {
        let root = data_dir.join("service");
        if !root.is_dir() {
            if aros_state_layout::read_relocation(data_dir)?.is_some() {
                return Err(
                    "Control state is moving; repeat the original relocation command".into(),
                );
            }
            fs::create_dir_all(&root)?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        }
        Ok(Self { root })
    }

    pub fn read<T: for<'de> Deserialize<'de>>(&self, name: &str) -> Result<Option<T>> {
        read(&self.root.join(name))
    }
    pub fn write(&self, name: &str, value: &impl Serialize) -> Result<()> {
        Workspace::open(&self.root)?.write(name, &serde_json::to_vec_pretty(value)?, None)?;
        Ok(())
    }
    fn lock_file(&self, name: &str) -> Result<File> {
        Ok(OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.root.join(name))?)
    }
    pub fn operation_lock(&self) -> Result<File> {
        let lock = self.lock_file("operation.lock")?;
        lock.lock_exclusive()?;
        Ok(lock)
    }
    pub fn owner_lock(&self) -> Result<Option<File>> {
        let lock = self.lock_file("owner.lock")?;
        match lock.try_lock_exclusive() {
            Ok(()) => Ok(Some(lock)),
            Err(error) if contended(&error) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }
    pub fn config(&self) -> Result<Option<Config>> {
        self.read("config.json")
    }

    pub fn bound_config(&self, root: &Path, binding: &Binding) -> Result<Option<Config>> {
        let Some(bytes) = read_bytes(&self.root.join("config.json"))? else {
            binding.verify(root, None)?;
            return Ok(None);
        };
        let config = match serde_json::from_slice::<Config>(&bytes) {
            Ok(config) => config,
            Err(error) => {
                #[derive(Deserialize)]
                struct Owner {
                    workspace_identity: String,
                }
                if let Ok(owner) = serde_json::from_slice::<Owner>(&bytes) {
                    binding.verify(root, Some(&owner.workspace_identity))?;
                }
                return Err(error.into());
            }
        };
        binding.verify(root, config.workspace_identity.as_deref())?;
        Ok(Some(config))
    }
}

pub(super) fn read<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Option<T>> {
    let bytes = read_bytes(path)?;
    Ok(bytes.as_deref().map(serde_json::from_slice).transpose()?)
}

pub(super) fn owner_held(data_dir: &Path) -> Result<bool> {
    let lock = match File::open(data_dir.join("service/owner.lock")) {
        Ok(lock) => lock,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    match FileExt::try_lock_shared(&lock) {
        Ok(()) => Ok(false),
        Err(error) if contended(&error) => Ok(true),
        Err(error) => Err(error.into()),
    }
}

fn read_bytes(path: &Path) -> Result<Option<Vec<u8>>> {
    match read_published_file(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(ExecutionError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("Reading service state {}: {error}", path.display()).into()),
    }
}

pub(super) fn contended(error: &std::io::Error) -> bool {
    if error.kind() == std::io::ErrorKind::WouldBlock {
        return true;
    }
    #[cfg(windows)]
    {
        return error.raw_os_error() == Some(33);
    }
    #[cfg(not(windows))]
    {
        false
    }
}

pub(super) fn write_frame(stream: &mut impl Write, value: &impl Serialize) -> Result<()> {
    let mut frame = serde_json::to_vec(value)?;
    frame.push(b'\n');
    stream.write_all(&frame)?;
    Ok(())
}

pub(super) fn contact(control: &Control, operation: &str, force: bool) -> Result<ServiceReceipt> {
    if !control.address.ip().is_loopback() {
        return Err("Invalid non-loopback service control address".into());
    }
    let mut stream = TcpStream::connect_timeout(&control.address, Duration::from_secs(1))?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    write_frame(
        &mut stream,
        &Command {
            token: control.token.clone(),
            operation: operation.into(),
            force,
            instance_id: None,
            pid: None,
            migration: None,
        },
    )?;
    let mut line = String::new();
    BufReader::new(stream.take(65_537)).read_line(&mut line)?;
    if line.len() > 64 * 1024 {
        return Err("Invalid service control response".into());
    }
    let response: ServiceReceipt = serde_json::from_str(&line)?;
    if response.instance_id.as_deref() != Some(control.instance_id.as_str()) {
        return Err("Service control identity changed".into());
    }
    Ok(response)
}

#[test]
fn control_frames_require_the_trailing_newline_to_be_written() {
    let mut bytes = [0; 4];
    assert!(write_frame(&mut bytes.as_mut_slice(), &true).is_err());
    assert_eq!(&bytes, b"true");
}
