pub use crate::paths::*;
use serde::Deserialize;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub enum JsonReadError {
    Io(io::Error),
    Parse(serde_json::Error),
}

impl std::fmt::Display for JsonReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => error.fmt(f),
            Self::Parse(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for JsonReadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Parse(error) => Some(error),
        }
    }
}

impl From<JsonReadError> for io::Error {
    fn from(error: JsonReadError) -> Self {
        match error {
            JsonReadError::Io(error) => error,
            JsonReadError::Parse(error) => io::Error::new(io::ErrorKind::InvalidData, error),
        }
    }
}

/// Missing files are distinct from unreadable or malformed files so callers
/// can choose defaults without hiding a failure or overwriting user data.
pub fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>, JsonReadError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(JsonReadError::Io(error)),
    };
    serde_json::from_str(strip_bom(&text))
        .map(Some)
        .map_err(JsonReadError::Parse)
}

pub fn write_json<T: serde::Serialize + ?Sized>(
    path: &Path,
    value: &T,
    private: bool,
) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(value).map_err(io::Error::other)?;
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)?;
    }
    write_atomic_mode(path, &bytes, private)
}

pub fn strip_bom(text: &str) -> &str {
    text.strip_prefix('\u{FEFF}').unwrap_or(text)
}

/// Sets a corrupt state file aside (copied, the original left in place) so the
/// caller can fall back to defaults without silently destroying what was there.
pub fn quarantine(path: &std::path::Path) {
    // Preserve one copy of identical contents across repeated failed launches.
    if let Ok(bytes) = std::fs::read(path)
        && already_kept(path, &bytes)
    {
        return;
    }
    let aside = quarantine_path(path);
    match std::fs::copy(path, &aside) {
        Ok(_) => log::warn!("the previous contents were kept at {}", aside.display()),
        Err(e) => log::warn!("could not keep a copy at {}: {e}", aside.display()),
    }
}

/// Whether an earlier quarantine of `path` already holds exactly `bytes`.
fn already_kept(path: &std::path::Path, bytes: &[u8]) -> bool {
    quarantine_candidates(path).any(|kept| std::fs::read(&kept).is_ok_and(|held| held == bytes))
}

/// Every name a quarantined copy of `path` may go under, oldest first.
pub fn quarantine_candidates(path: &std::path::Path) -> impl Iterator<Item = PathBuf> + use<'_> {
    const MAX_QUARANTINED: u32 = 8;

    std::iter::once(path.with_extension("json.corrupt"))
        .chain((1..MAX_QUARANTINED).map(|n| path.with_extension(format!("json.corrupt.{n}"))))
}

fn quarantine_path(path: &std::path::Path) -> PathBuf {
    let mut candidates = quarantine_candidates(path);
    let base = candidates.next().expect("the base name is always offered");
    if !base.exists() {
        return base;
    }
    candidates
        .find(|candidate| !candidate.exists())
        .unwrap_or(base)
}

pub fn write_atomic(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    write_atomic_mode(path, bytes, false)
}

fn write_atomic_mode(path: &std::path::Path, bytes: &[u8], private: bool) -> std::io::Result<()> {
    use std::io::Write as _;
    // Renaming over a symlink replaces the link itself, so a config.json
    // symlinked into a dotfiles repo would silently turn into a plain file and
    // stop syncing. Write next to (and rename over) the file it points at.
    let resolved = resolve_symlinks(path);
    let path = resolved.as_path();
    let dir = path.parent().unwrap_or_else(|| std::path::Path::new("."));
    let tmp = dir.join(format!(
        ".{}.tmp.{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("out"),
        std::process::id()
    ));
    {
        let mut open = std::fs::OpenOptions::new();
        open.write(true).create(true).truncate(true);
        #[cfg(unix)]
        if private {
            use std::os::unix::fs::OpenOptionsExt as _;
            open.mode(0o600);
        }
        let mut f = open.open(&tmp)?;
        #[cfg(windows)]
        if private {
            crate::paths::restrict_to_current_user(&tmp, false)?;
        }
        f.write_all(bytes)?;
        f.flush()?;
        let _ = f.sync_all();
    }
    match std::fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// Follows `path` through any chain of symlinks to the file it finally names,
/// which need not exist yet. Gives up after a bounded number of hops, so a
/// symlink loop falls back to writing over the last link reached.
fn resolve_symlinks(path: &std::path::Path) -> PathBuf {
    const MAX_HOPS: usize = 40;

    let mut resolved = path.to_path_buf();
    for _ in 0..MAX_HOPS {
        let Ok(target) = std::fs::read_link(&resolved) else {
            break;
        };
        resolved = match resolved.parent() {
            Some(parent) => parent.join(target),
            None => target,
        };
    }
    resolved
}

pub fn de_lenient<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned + Default,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(T::deserialize(&value).unwrap_or_else(|e| {
        log::warn!("ignoring invalid config value {value}: {e}; using default");
        T::default()
    }))
}

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct ServerRuntime {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<std::num::NonZeroU16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<uuid::Uuid>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct ForwardedServer {
    pub key: String,
    pub port: u16,
    pub token: uuid::Uuid,
}

impl ForwardedServer {
    pub fn host(&self) -> Option<&str> {
        self.key
            .split('|')
            .next()?
            .split_once('@')?
            .1
            .rsplit_once(':')
            .map(|(host, _)| host)
    }
}

impl std::fmt::Debug for ForwardedServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ForwardedServer")
            .field("key", &self.key)
            .field("port", &self.port)
            .finish()
    }
}
