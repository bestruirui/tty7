use std::io;
use std::sync::{LazyLock, Mutex};
use tty7_common::config::{config_path, write_json};

static RUNTIME: LazyLock<Mutex<tty7_common::config::ServerRuntime>> =
    LazyLock::new(Default::default);

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct Settings {
    #[serde(default)]
    pub id: uuid::Uuid,
    #[serde(default)]
    pub dark: bool,
    #[serde(default)]
    pub mobile: Mobile,
    #[serde(flatten)]
    pub config: tty7_proto::v1::ServerConfig,
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(crate) struct Mobile {
    pub enabled: bool,
    pub devices: Vec<tty7_proto::v1::PairedDevice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<[u8; 32]>,
}

impl Settings {
    pub(crate) fn save(&self, path: &std::path::Path) -> io::Result<()> {
        write_json(path, self, true)
    }
}

pub fn publish_endpoint(port: std::num::NonZeroU16, token: uuid::Uuid) -> io::Result<()> {
    let path = config_path("runtime.json")
        .ok_or_else(|| io::Error::other("server configuration directory is unavailable"))?;
    let mut runtime = RUNTIME.lock().unwrap();
    *runtime = tty7_common::config::ServerRuntime {
        pid: Some(std::process::id()),
        port: Some(port),
        token: Some(token),
    };
    write_json(&path, &*runtime, true)
}

pub fn clear_endpoint() -> io::Result<()> {
    let path = config_path("runtime.json")
        .ok_or_else(|| io::Error::other("server configuration directory is unavailable"))?;
    let mut runtime = RUNTIME.lock().unwrap();
    runtime.port = None;
    runtime.token = None;
    write_json(&path, &*runtime, true)
}

pub async fn validate(config: &mut tty7_proto::v1::ServerConfig) -> Result<(), tonic::Status> {
    use tonic::Status;
    use tty7_proto::v1::WorkingDirectoryStrategy;
    if config.restore_session.is_none() || config.restore_agent_sessions.is_none() {
        return Err(Status::invalid_argument("restore settings are required"));
    }
    for shell in config.shell.iter_mut() {
        let program = shell
            .program
            .as_mut()
            .ok_or_else(|| Status::invalid_argument("shell program is required"))?;
        *program = program.trim().to_owned();
        if program.is_empty() {
            return Err(Status::invalid_argument("shell program is empty"));
        }
    }
    for shell in &mut config.custom_shells {
        if shell.program.as_deref().is_none_or(str::is_empty) || shell.label.is_none() {
            return Err(Status::invalid_argument(
                "custom shell needs a program and label",
            ));
        }
    }
    let directory = config
        .working_directory
        .as_ref()
        .ok_or_else(|| Status::invalid_argument("working directory configuration is required"))?;
    let strategy = directory
        .strategy
        .and_then(|value| WorkingDirectoryStrategy::try_from(value).ok())
        .filter(|value| *value != WorkingDirectoryStrategy::Unspecified)
        .ok_or_else(|| Status::invalid_argument("working directory strategy is required"))?;
    if strategy == WorkingDirectoryStrategy::Custom
        && !tokio::fs::metadata(&directory.path)
            .await
            .is_ok_and(|value| value.is_dir())
    {
        return Err(Status::invalid_argument("working directory does not exist"));
    }
    config.http_proxy = config
        .http_proxy
        .take()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    Ok(())
}
