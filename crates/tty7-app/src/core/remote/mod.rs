use std::io;
use std::sync::{Arc, Mutex, OnceLock};

use tty7_common::shell_quote::{Quoting, quote_literal};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct InstallRequest {
    pub host: String,
    pub version: String,
    pub asset: String,
    pub source_url: String,
    pub remote_path: String,
    pub size_bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallPhase {
    Downloading {
        done: u64,
        total: Option<u64>,
    },
    Uploading {
        done: u64,
        total: u64,
    },
    /// The bytes are there and the far end is being waited on. Both a first
    /// install and a restart end here, which is why its caption says starting
    /// rather than restarting.
    Restarting,
}

impl InstallPhase {
    pub fn fraction(&self) -> Option<f32> {
        let (done, total) = match *self {
            InstallPhase::Downloading { done, total } => (done, total?),
            InstallPhase::Uploading { done, total } => (done, total),
            InstallPhase::Restarting => return None,
        };
        if total == 0 {
            return None;
        }
        Some((done as f32 / total as f32).clamp(0.0, 1.0))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallDecision {
    Approve,
    Decline,
}

pub trait InstallConfirm: Send + Sync {
    fn confirm(&self, request: &InstallRequest) -> InstallDecision;
}

pub struct DenyInstall;

impl InstallConfirm for DenyInstall {
    fn confirm(&self, _request: &InstallRequest) -> InstallDecision {
        InstallDecision::Decline
    }
}

static CONFIRM: OnceLock<Mutex<Arc<dyn InstallConfirm>>> = OnceLock::new();

fn confirm_slot() -> &'static Mutex<Arc<dyn InstallConfirm>> {
    CONFIRM.get_or_init(|| Mutex::new(Arc::new(DenyInstall)))
}

pub fn set_install_confirm(confirm: Arc<dyn InstallConfirm>) {
    if let Ok(mut slot) = confirm_slot().lock() {
        *slot = confirm;
    }
}

pub fn install_confirm() -> Arc<dyn InstallConfirm> {
    confirm_slot()
        .lock()
        .map(|slot| slot.clone())
        .unwrap_or_else(|_| Arc::new(DenyInstall))
}

pub trait InstallProgress: Send + Sync {
    fn report(&self, host: &str, phase: InstallPhase);
}

pub struct SilentProgress;

impl InstallProgress for SilentProgress {
    fn report(&self, _host: &str, _phase: InstallPhase) {}
}

static PROGRESS: OnceLock<Mutex<Arc<dyn InstallProgress>>> = OnceLock::new();

fn progress_slot() -> &'static Mutex<Arc<dyn InstallProgress>> {
    PROGRESS.get_or_init(|| Mutex::new(Arc::new(SilentProgress)))
}

pub fn set_install_progress(progress: Arc<dyn InstallProgress>) {
    if let Ok(mut slot) = progress_slot().lock() {
        *slot = progress;
    }
}

#[cfg(test)]
thread_local! {
    static SCOPED_PROGRESS: std::cell::RefCell<Option<Arc<dyn InstallProgress>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub fn with_install_progress<T>(progress: Arc<dyn InstallProgress>, f: impl FnOnce() -> T) -> T {
    let previous = SCOPED_PROGRESS.with(|slot| slot.borrow_mut().replace(progress));
    let out = f();
    SCOPED_PROGRESS.with(|slot| *slot.borrow_mut() = previous);
    out
}

pub fn install_progress() -> Arc<dyn InstallProgress> {
    #[cfg(test)]
    if let Some(scoped) = SCOPED_PROGRESS.with(|slot| slot.borrow().clone()) {
        return scoped;
    }
    progress_slot()
        .lock()
        .map(|slot| slot.clone())
        .unwrap_or_else(|_| Arc::new(SilentProgress))
}

pub mod asset;
mod deploy;
pub(crate) mod route;
pub use tty7_common::checksums;
pub use tty7_common::download;
pub mod windows_host;

pub use asset::{RemotePaths, RemotePlatform, UnsupportedTarget};
pub use checksums::ChecksumError;

use crate::core::ssh::SshConnection;

const BINARY_MODE: u32 = 0o755;
const DIR_MODE: u32 = 0o700;

use crate::core::ssh::command::ExecOutput;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoteStat {
    pub mode: u32,
    pub is_dir: bool,
}

pub trait RemoteOps: Send + Sync {
    fn home_dir(&self) -> Result<String, String>;
    fn run(&self, cmd: &str) -> Result<ExecOutput, String>;
    fn stat(&self, path: &str) -> Result<Option<RemoteStat>, String>;
    fn mkdir(&self, path: &str) -> Result<(), String>;
    fn chmod(&self, path: &str, mode: u32) -> Result<(), String>;
    fn put(&self, path: &str, bytes: &[u8]) -> Result<(), String>;
    fn put_with_progress(
        &self,
        path: &str,
        bytes: &[u8],
        on_progress: &(dyn Fn(u64) + Send + Sync),
    ) -> Result<(), String> {
        let result = self.put(path, bytes);
        if result.is_ok() {
            on_progress(bytes.len() as u64);
        }
        result
    }
    fn rename(&self, from: &str, to: &str) -> Result<(), String>;
    fn remove_file(&self, path: &str) -> Result<(), String>;
    fn list_dir(&self, path: &str) -> Result<Option<Vec<String>>, String>;
}

pub use tty7_common::download::AssetFetcher;

pub struct LoadedBinary {
    pub bytes: Vec<u8>,
    pub origin: String,
}

impl std::fmt::Debug for LoadedBinary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoadedBinary")
            .field("bytes", &format_args!("{} bytes", self.bytes.len()))
            .field("origin", &self.origin)
            .finish()
    }
}

pub trait ServerBinarySource: Send + Sync {
    fn load(&self, version: &str, asset: &'static str) -> Result<LoadedBinary, InstallError>;

    fn load_with_progress(
        &self,
        version: &str,
        asset: &'static str,
        on_progress: &dyn Fn(u64, Option<u64>),
    ) -> Result<LoadedBinary, InstallError> {
        let _ = on_progress;
        self.load(version, asset)
    }
}

pub struct ReleaseDownload<'a> {
    pub fetch: &'a dyn AssetFetcher,
}

impl ServerBinarySource for ReleaseDownload<'_> {
    fn load(&self, version: &str, asset: &'static str) -> Result<LoadedBinary, InstallError> {
        self.load_with_progress(version, asset, &|_, _| {})
    }

    fn load_with_progress(
        &self,
        version: &str,
        asset: &'static str,
        on_progress: &dyn Fn(u64, Option<u64>),
    ) -> Result<LoadedBinary, InstallError> {
        let tag = asset::release_tag(version);
        let manifest_url = asset::download_url(&tag, asset::CHECKSUMS_ASSET);
        let manifest = self
            .fetch
            .get(&manifest_url)
            .map_err(|reason| InstallError::Download {
                url: manifest_url.clone(),
                reason,
            })?;
        let manifest = String::from_utf8(manifest).map_err(|_| InstallError::Download {
            url: manifest_url.clone(),
            reason: "checksums.txt is not valid UTF-8".to_string(),
        })?;

        let asset_url = asset::download_url(&tag, asset);
        let bytes = self
            .fetch
            .get_with_progress(&asset_url, on_progress)
            .map_err(|reason| InstallError::Download {
                url: asset_url.clone(),
                reason,
            })?;

        checksums::verify(&manifest, asset, &bytes).map_err(InstallError::Checksum)?;
        Ok(LoadedBinary {
            bytes,
            origin: asset_url,
        })
    }
}

#[derive(Debug)]
pub enum InstallError {
    Probe(String),
    Unsupported(UnsupportedTarget),
    NoHome(String),
    Download {
        url: String,
        reason: String,
    },
    Checksum(ChecksumError),
    Declined {
        host: String,
        path: String,
    },
    Write {
        path: String,
        reason: String,
    },
    Launch {
        reason: String,
    },
    /// Asked to restart a server this machine does not have. Nothing was
    /// stopped — see [`Installer::restart_daemon`].
    NoServerToRestart {
        host: String,
        path: String,
    },
}

impl std::fmt::Display for InstallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Probe(reason) => write!(f, "could not identify the remote machine: {reason}"),
            Self::Unsupported(target) => write!(f, "{target}"),
            Self::NoHome(reason) => {
                write!(f, "could not resolve the remote home directory: {reason}")
            }
            Self::Download { url, reason } => {
                write!(f, "could not download {url}: {reason}")
            }
            Self::Checksum(e) => write!(f, "{e}"),
            Self::Declined { host, path } => write!(
                f,
                "installing tty7-server at {path} on {host} was not confirmed; nothing was written"
            ),
            Self::Write { path, reason } => {
                write!(f, "could not write {path} on the remote machine: {reason}")
            }
            Self::Launch { reason } => write!(f, "the remote tty7-server did not start: {reason}"),
            Self::NoServerToRestart { host, path } => write!(
                f,
                "{host} has no tty7-server at {path} for this build to start, so nothing was \
                 stopped; install the matching server there and it will be started as part of that"
            ),
        }
    }
}

impl std::error::Error for InstallError {}

impl From<InstallError> for io::Error {
    fn from(e: InstallError) -> io::Error {
        let kind = match &e {
            InstallError::Unsupported(_) | InstallError::NoServerToRestart { .. } => {
                io::ErrorKind::Unsupported
            }
            InstallError::Declined { .. } => io::ErrorKind::PermissionDenied,
            InstallError::Checksum(_) => io::ErrorKind::InvalidData,
            InstallError::Launch { .. } => io::ErrorKind::TimedOut,
            _ => io::ErrorKind::Other,
        };
        io::Error::new(kind, e.to_string())
    }
}

pub struct Installer<'a> {
    ops: &'a dyn RemoteOps,
    source: &'a dyn ServerBinarySource,
    confirm: &'a dyn InstallConfirm,
    host: String,
    version: String,
}

impl<'a> Installer<'a> {
    pub fn with_source(
        ops: &'a dyn RemoteOps,
        source: &'a dyn ServerBinarySource,
        confirm: &'a dyn InstallConfirm,
        host: impl Into<String>,
    ) -> Self {
        Self {
            ops,
            source,
            confirm,
            host: host.into(),
            version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }

    #[cfg(test)]
    pub fn with_version(mut self, version: impl Into<String>) -> Self {
        self.version = version.into();
        self
    }

    /// Which server this machine needs, and what kind of machine it is.
    ///
    /// `uname -sm` first, exactly as before, so a Linux or macOS host is asked
    /// nothing new. Only when that fails — `cmd.exe` and PowerShell have no
    /// `uname` — or answers from a POSIX layer on Windows (Git for Windows,
    /// MSYS2, Cygwin) is the Windows probe tried. And if that does not answer
    /// either, the error is `uname`'s: on a machine that is neither, it is the
    /// more useful of the two to read.
    fn detect_target(&self) -> Result<(RemotePlatform, &'static str), InstallError> {
        let unix_error = match self.ops.run("uname -sm") {
            Ok(out) if out.success() => match asset::asset_for_uname(&out.stdout) {
                Ok(asset) => return Ok((RemotePlatform::Unix, asset)),
                Err(target) if asset::uname_reports_windows(&out.stdout) => {
                    InstallError::Unsupported(target)
                }
                Err(target) => return Err(InstallError::Unsupported(target)),
            },
            Ok(out) => InstallError::Probe(out.failure_reason()),
            Err(reason) => InstallError::Probe(reason),
        };
        let arch = self
            .ops
            .run(&windows_host::probe_command())
            .ok()
            .filter(ExecOutput::success)
            .and_then(|out| windows_host::parse_probe(&out.stdout));
        match arch {
            Some(arch) => asset::asset_for_windows_arch(&arch)
                .map(|asset| (RemotePlatform::Windows, asset))
                .map_err(InstallError::Unsupported),
            None => Err(unix_error),
        }
    }

    /// The platform the probe found has to be the one SFTP is serving, or the
    /// binary would land where the shell running it cannot see it.
    fn check_platform(&self, detected: RemotePlatform, home: &str) -> Result<(), InstallError> {
        let served = RemotePlatform::of_sftp_home(home);
        if detected == served {
            return Ok(());
        }
        Err(InstallError::Probe(format!(
            "the login shell answers like a {detected:?} machine, but SFTP reports a home of \
             {home:?}, which is a {served:?} path; a remote workspace needs the shell and SFTP \
             to see the same file system (on Windows, set OpenSSH's DefaultShell back to \
             cmd.exe or PowerShell)"
        )))
    }

    pub fn start_daemon(&self, paths: &RemotePaths) -> Result<(), InstallError> {
        if !self.binary_installed(paths)? {
            let (platform, asset) = self.detect_target()?;
            let home = self.ops.home_dir().map_err(InstallError::NoHome)?;
            self.check_platform(platform, &home)?;
            self.install(asset, paths, None)?;
        }
        install_progress().report(&self.host, InstallPhase::Restarting);
        self.launch_daemon(paths)
    }

    pub fn deploy(&self) -> Result<RemotePaths, InstallError> {
        let (platform, asset) = self.detect_target()?;
        let home = self.ops.home_dir().map_err(InstallError::NoHome)?;
        self.check_platform(platform, &home)?;
        let paths = asset::remote_paths_on(platform, &home);
        let running = read_server_runtime(self.ops, platform, &home)
            .map_err(|error| InstallError::Launch {
                reason: error.to_string(),
            })?
            .and_then(|(pid, _, _)| self.running_server_exe(platform, pid));
        self.install(asset, &paths, running.as_deref())?;
        install_progress().report(&self.host, InstallPhase::Restarting);
        self.launch_daemon(&paths)?;
        Ok(paths)
    }

    fn binary_installed(&self, paths: &RemotePaths) -> Result<bool, InstallError> {
        self.ops
            .stat(&paths.binary)
            .map(|stat| stat.is_some_and(|stat| runnable(paths.platform, stat)))
            .map_err(|reason| InstallError::Write {
                path: paths.binary.clone(),
                reason,
            })
    }

    /// The running server's image, in the same spelling as the paths the
    /// installer keeps — on Windows the native path the process list reports
    /// is turned back into SFTP's, so it compares equal to ours.
    fn running_server_exe(&self, platform: RemotePlatform, pid: u32) -> Option<String> {
        match platform {
            RemotePlatform::Unix => {
                let out = self.ops.run(&under_sh(&running_exe_command(pid))).ok()?;
                let exe = out.stdout.trim();
                (!exe.is_empty()).then(|| exe.to_string())
            }
            RemotePlatform::Windows => {
                let out = self.ops.run(&windows_host::running_exe_command(pid)).ok()?;
                asset::sftp_path_from_windows(out.stdout.trim())
            }
        }
    }

    fn install(
        &self,
        asset: &'static str,
        paths: &RemotePaths,
        stop: Option<&str>,
    ) -> Result<(), InstallError> {
        let LoadedBinary {
            bytes,
            origin: asset_url,
        } = self.load_binary(asset)?;

        if self.is_first_install(paths) {
            let request = InstallRequest {
                host: self.host.clone(),
                version: self.version.clone(),
                asset: asset.to_string(),
                source_url: asset_url,
                remote_path: paths.binary.clone(),
                size_bytes: bytes.len() as u64,
                sha256: checksums::hex(&checksums::sha256(&bytes)),
            };
            if self.confirm.confirm(&request) == InstallDecision::Decline {
                return Err(InstallError::Declined {
                    host: self.host.clone(),
                    path: paths.binary.clone(),
                });
            }
        }

        for dir in &paths.dir_chain {
            self.ops.mkdir(dir).map_err(|reason| InstallError::Write {
                path: dir.clone(),
                reason,
            })?;
        }
        match paths.platform {
            RemotePlatform::Unix => {
                let _ = self.ops.chmod(&paths.bin_dir, DIR_MODE);
            }
            // Mode bits mean nothing to NTFS; what needs doing there instead is
            // clearing out the images earlier upgrades had to move aside.
            RemotePlatform::Windows => self.sweep_moved_aside(paths),
        }

        if let Some(exe) = stop {
            self.stop_daemon(paths, exe)?;
        }
        let temp = unique_temp(&paths.temp);

        let sink = install_progress();
        let total = bytes.len() as u64;
        self.ops
            .put_with_progress(&temp, &bytes, &|done| {
                sink.report(&self.host, InstallPhase::Uploading { done, total });
            })
            .map_err(|reason| InstallError::Write {
                path: temp.clone(),
                reason,
            })?;

        if paths.platform == RemotePlatform::Unix {
            self.ops
                .chmod(&temp, BINARY_MODE)
                .map_err(|reason| InstallError::Write {
                    path: temp.clone(),
                    reason,
                })?;
        }

        if let Err(reason) = self.ops.rename(&temp, &paths.binary) {
            match paths.platform {
                RemotePlatform::Unix => {
                    let _ = self.ops.remove_file(&paths.binary);
                }
                // Windows may still hold the stopped image open. Moving it
                // aside frees its name for the replacement.
                RemotePlatform::Windows => {
                    let aside = moved_aside(&paths.binary);
                    if self.ops.rename(&paths.binary, &aside).is_err() {
                        let _ = self.ops.remove_file(&paths.binary);
                    }
                }
            }
            self.ops
                .rename(&temp, &paths.binary)
                .map_err(|_| InstallError::Write {
                    path: paths.binary.clone(),
                    reason,
                })?;
        }

        Ok(())
    }

    /// Best-effort removal of images [`Installer::install`] moved aside on
    /// earlier upgrades. One still running refuses, and stays for the next
    /// install to try again.
    fn sweep_moved_aside(&self, paths: &RemotePaths) {
        let Ok(Some(entries)) = self.ops.list_dir(&paths.bin_dir) else {
            return;
        };
        for name in entries {
            if name.starts_with(".tty7-server.exe.") && name.ends_with(MOVED_ASIDE_SUFFIX) {
                let _ = self.ops.remove_file(&format!("{}/{name}", paths.bin_dir));
            }
        }
    }

    fn load_binary(&self, asset: &'static str) -> Result<LoadedBinary, InstallError> {
        let sink = install_progress();
        let on_progress = |done: u64, total: Option<u64>| {
            sink.report(&self.host, InstallPhase::Downloading { done, total });
        };
        self.source
            .load_with_progress(&self.version, asset, &on_progress)
    }

    /// First installation at the deployment path requires consent.
    fn is_first_install(&self, paths: &RemotePaths) -> bool {
        match self.ops.list_dir(&paths.bin_dir) {
            Ok(Some(entries)) => !entries
                .iter()
                .any(|name| name == paths.binary.rsplit('/').next().unwrap()),
            Ok(None) => true,
            Err(_) => true,
        }
    }

    fn launch_daemon(&self, paths: &RemotePaths) -> Result<(), InstallError> {
        let command = match paths.platform {
            RemotePlatform::Unix => format!(
                "{} --daemon",
                quote_literal(&paths.binary, Quoting::PosixOrFish)
            ),
            RemotePlatform::Windows => windows_host::launch_command(&paths.binary),
        };
        let output = self
            .ops
            .run(&command)
            .map_err(|reason| InstallError::Launch { reason })?;
        if !output.success() {
            return Err(InstallError::Launch {
                reason: format!("{}: {}", paths.binary, output.failure_reason()),
            });
        }
        Ok(())
    }

    /// Verify the replacement before stopping this environment's server,
    /// so a missing binary cannot end sessions without a server to restart.
    pub fn restart_daemon(&self) -> Result<RemotePaths, InstallError> {
        let home = self.ops.home_dir().map_err(InstallError::NoHome)?;
        let paths = asset::remote_paths_on(RemotePlatform::of_sftp_home(&home), &home);
        if !self.binary_installed(&paths)? {
            return Err(InstallError::NoServerToRestart {
                host: self.host.clone(),
                path: paths.binary.clone(),
            });
        }
        self.stop_daemon(&paths, &paths.binary)?;
        self.launch_daemon(&paths)?;
        Ok(paths)
    }

    fn stop_daemon(&self, paths: &RemotePaths, exe: &str) -> Result<(), InstallError> {
        install_progress().report(&self.host, InstallPhase::Restarting);
        let stop = match paths.platform {
            RemotePlatform::Unix => format!("{} --stop", quote_literal(exe, Quoting::PosixOrFish)),
            RemotePlatform::Windows => windows_host::stop_command(exe),
        };
        let output = self
            .ops
            .run(&stop)
            .map_err(|reason| InstallError::Launch { reason })?;
        if !output.success() {
            return Err(InstallError::Launch {
                reason: output.failure_reason(),
            });
        }
        Ok(())
    }
}

fn running_exe_command(pid: u32) -> String {
    format!(
        "if [ -d /proc ]; then readlink /proc/{pid}/exe 2>/dev/null; else ps -p {pid} -o comm=; fi"
    )
}

fn unique_temp(shared: &str) -> String {
    let pid = std::process::id();
    if let Some(stem) = shared.strip_suffix(".tmp.exe") {
        return format!("{stem}.{pid}.tmp.exe");
    }
    match shared.strip_suffix(".tmp") {
        Some(stem) => format!("{stem}.{pid}.tmp"),
        None => format!("{shared}.{pid}"),
    }
}

/// Whether a file SFTP describes can be run as the server. Unix wants the
/// owner's execute bit; Windows has none to want — an `.exe` runs because of
/// its name, and SFTP's mode bits there are a translation of ACLs that says
/// nothing reliable about it.
fn runnable(platform: RemotePlatform, stat: RemoteStat) -> bool {
    !stat.is_dir
        && match platform {
            RemotePlatform::Unix => stat.mode & 0o100 != 0,
            RemotePlatform::Windows => true,
        }
}

const MOVED_ASIDE_SUFFIX: &str = ".old";

/// Where a running Windows image is renamed to make room for its upgrade: a
/// hidden sibling, so [`Installer::is_first_install`] never counts it, and
/// unique per attempt: an image still running from an earlier move-aside
/// holds its name, and a second upgrade must not need it.
fn moved_aside(binary: &str) -> String {
    let (dir, name) = binary.rsplit_once('/').unwrap_or(("", binary));
    let id = uuid::Uuid::new_v4().simple().to_string();
    format!("{dir}/.{name}.{}{MOVED_ASIDE_SUFFIX}", &id[..12])
}

/// `script` as a command line any login shell hands to `sh`.
///
/// What `exec` sends over SSH is parsed by the user's login shell before
/// anything runs, and that shell need not be a POSIX one: on a machine whose
/// shell is fish, `out=…`, `if …; then` and `$(…)` are each a syntax error,
/// the command dies on its first line, and the caller is left waiting on a
/// daemon nobody started. Every script past a single plain command goes out
/// through this.
pub(crate) fn under_sh(script: &str) -> String {
    format!("sh -c {}", quote_literal(script, Quoting::PosixOrFish))
}

pub fn server_endpoint(
    conn: &Arc<SshConnection>,
    home: &str,
) -> io::Result<Option<(u16, uuid::Uuid)>> {
    let platform = RemotePlatform::of_sftp_home(home);
    let Some((pid, port, token)) = read_server_runtime(conn, platform, home)? else {
        return Ok(None);
    };
    let command = match platform {
        RemotePlatform::Unix => under_sh(&running_exe_command(pid)),
        RemotePlatform::Windows => windows_host::running_exe_command(pid),
    };
    let output = conn.run(&command).map_err(io::Error::other)?;
    if !output.success() || output.stdout.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some((port, token)))
}

fn read_server_runtime(
    ops: &dyn RemoteOps,
    platform: RemotePlatform,
    home: &str,
) -> io::Result<Option<(u32, u16, uuid::Uuid)>> {
    let path = format!("{home}/{}/runtime.json", tty7_common::paths::CONFIG_SUBDIR);
    if ops.stat(&path).map_err(io::Error::other)?.is_none() {
        return Ok(None);
    }
    let output = ops
        .run(&runtime_file_command(platform))
        .map_err(io::Error::other)?;
    if !output.success() {
        // Shutdown can remove the file between the stat and the read.
        if ops.stat(&path).map_err(io::Error::other)?.is_none() {
            return Ok(None);
        }
        return Err(io::Error::other(output.failure_reason()));
    }
    let runtime: tty7_common::config::ServerRuntime = serde_json::from_str(&output.stdout)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok(match (runtime.pid, runtime.port, runtime.token) {
        (Some(pid), Some(port), Some(token)) => Some((pid, port.get(), token)),
        _ => None,
    })
}

fn runtime_file_command(platform: RemotePlatform) -> String {
    match platform {
        RemotePlatform::Unix => {
            format!(
                "cat \"$HOME/{}/runtime.json\"",
                tty7_common::paths::CONFIG_SUBDIR
            )
        }
        RemotePlatform::Windows => {
            let directory = format!(
                "Join-Path $env:USERPROFILE '{}'",
                tty7_common::paths::CONFIG_SUBDIR
            );
            windows_host::powershell(
                "server-endpoint",
                &format!(
                    "$dir = {directory}\ntry {{ [Console]::Out.Write([IO.File]::ReadAllText((Join-Path $dir 'runtime.json'))) }} catch {{ [Console]::Error.WriteLine($_.Exception.Message); exit 1 }}\n"
                ),
            )
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod windows_tests;
