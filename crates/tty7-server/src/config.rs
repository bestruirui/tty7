use std::io;
use tty7_common::config::write_json;

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct Settings {
    #[serde(default)]
    pub id: uuid::Uuid,
    #[serde(default)]
    pub mobile: Mobile,
    #[serde(flatten)]
    pub config: tty7_proto::v1::ServerSettings,
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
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

pub(crate) fn working_directory(
    cwd: Option<&str>,
    config: &tty7_proto::v1::ServerSettings,
) -> Result<std::path::PathBuf, tonic::Status> {
    use tty7_proto::v1::WorkingDirectoryStrategy;

    let path = match cwd {
        Some(path) => path,
        None => {
            let configured = config.working_directory.as_ref().unwrap();
            match configured.strategy() {
                WorkingDirectoryStrategy::Inherit => {
                    return std::env::current_dir()
                        .map_err(|error| tonic::Status::internal(error.to_string()));
                }
                WorkingDirectoryStrategy::Home => {
                    return std::env::home_dir().ok_or_else(|| {
                        tonic::Status::failed_precondition("home directory is unavailable")
                    });
                }
                WorkingDirectoryStrategy::Custom => &configured.path,
                WorkingDirectoryStrategy::Unspecified => unreachable!(),
            }
        }
    };
    tty7_common::path::native_directory(path)
        .map_err(|error| tonic::Status::invalid_argument(error.to_string()))
}

pub async fn validate(config: &mut tty7_proto::v1::ServerSettings) -> Result<(), tonic::Status> {
    use tonic::Status;
    use tty7_proto::v1::{CursorShape, TerminalColors, TerminalSettings, WorkingDirectoryStrategy};

    let terminal = config.terminal.get_or_insert_with(|| TerminalSettings {
        cursor_blink: true,
        ..Default::default()
    });
    if terminal.max_scrollback_lines == 0 {
        terminal.max_scrollback_lines = 10_000;
    }
    if !(100..=100_000).contains(&terminal.max_scrollback_lines) {
        return Err(Status::invalid_argument(
            "terminal.max_scrollback_lines must be between 100 and 100000",
        ));
    }
    match CursorShape::try_from(terminal.cursor_shape) {
        Ok(CursorShape::Unspecified) => terminal.cursor_shape = CursorShape::Block as i32,
        Err(_) => return Err(Status::invalid_argument("invalid terminal.cursor_shape")),
        Ok(_) => {}
    }
    let colors = terminal.colors.get_or_insert_with(|| TerminalColors {
        dark: false,
        foreground: 0x1c1c1e,
        background: 0xfcfcfb,
        cursor: 0x1f6bf0,
        ansi_palette: vec![
            0x24292e, 0xd1242f, 0x1a7f37, 0x9a6700, 0x0969da, 0x8250df, 0x1b7c83, 0x6e7781,
            0x57606a, 0xcf222e, 0x1f883d, 0xbf8700, 0x218bff, 0xa475f9, 0x3192aa, 0x8c959f,
        ],
    });
    if colors.ansi_palette.len() != 16 {
        return Err(Status::invalid_argument(
            "terminal.colors.ansi_palette must contain 16 colors",
        ));
    }
    if [colors.foreground, colors.background, colors.cursor]
        .iter()
        .chain(&colors.ansi_palette)
        .any(|&rgb| rgb > 0xffffff)
    {
        return Err(Status::invalid_argument(
            "terminal colors must be 24-bit RGB values",
        ));
    }
    if config.restore_session.is_none() || config.restore_agent_sessions.is_none() {
        return Err(Status::invalid_argument("restore settings are required"));
    }
    let threshold = config.notify_threshold_secs.get_or_insert(10);
    *threshold = (*threshold).clamp(1, 3600);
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
    if let Some(proxy) = &mut config.http_proxy {
        let url = tty7_common::proxy::parse_manual(proxy)
            .ok_or_else(|| Status::invalid_argument("invalid proxy URL"))?;
        *proxy = url.to_string();
    }
    Ok(())
}
