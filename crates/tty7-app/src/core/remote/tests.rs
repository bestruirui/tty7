use std::collections::HashMap;
use std::sync::Mutex;

use super::*;
use crate::core::remote::asset::{ASSET_LINUX_X86_64, CHECKSUMS_ASSET};

const VERSION: &str = "26.7.5";
const HOME: &str = "/home/me";
const BIN_DIR: &str = if cfg!(debug_assertions) {
    "/home/me/.tty7/dev/bin"
} else {
    "/home/me/.tty7/bin"
};
const BINARY: &str = if cfg!(debug_assertions) {
    "/home/me/.tty7/dev/bin/tty7-server"
} else {
    "/home/me/.tty7/bin/tty7-server"
};
const TEMP_BASE: &str = if cfg!(debug_assertions) {
    "/home/me/.tty7/dev/bin/.tty7-server.tmp"
} else {
    "/home/me/.tty7/bin/.tty7-server.tmp"
};

fn temp() -> String {
    unique_temp(TEMP_BASE)
}

const SERVER_BYTES: &[u8] = b"\x7fELF...a static musl tty7-server, pretend it is 6 MB";

#[derive(Clone, Debug)]
struct FakeFile {
    bytes: Vec<u8>,
    mode: u32,
    is_dir: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Journal {
    Mkdir(String),
    Put { path: String, len: usize },
    Chmod { path: String, mode: u32 },
    Rename { from: String, to: String },
    Remove(String),
    Exec(String),
    Launch,
}

struct FakeRemote {
    files: Mutex<HashMap<String, FakeFile>>,
    journal: Mutex<Vec<Journal>>,
    uname: String,
    put_error: Option<String>,
    daemon_running: Mutex<bool>,
    running_exe: Mutex<Option<String>>,
    startup_error: Option<String>,
    /// The stop command comes back as a failure and the daemon keeps serving —
    /// a login shell that could not read the script, which is the shape the
    /// no-`/proc` bug took on every Mac.
    stop_fails: bool,
}

impl FakeRemote {
    fn new() -> Self {
        let mut files = HashMap::new();
        files.insert(
            HOME.to_string(),
            FakeFile {
                bytes: Vec::new(),
                mode: 0o755,
                is_dir: true,
            },
        );
        Self {
            files: Mutex::new(files),
            journal: Mutex::new(Vec::new()),
            uname: "Linux x86_64\n".to_string(),
            put_error: None,
            daemon_running: Mutex::new(false),
            running_exe: Mutex::new(None),
            startup_error: None,
            stop_fails: false,
        }
    }

    fn refusing_to_stop(mut self) -> Self {
        self.stop_fails = true;
        self
    }

    fn with_previous_install(self) -> Self {
        self.preinstall(BINARY, 0o755);
        self
    }

    fn preinstall(&self, path: &str, mode: u32) {
        let mut files = self.files.lock().unwrap();
        for dir in asset::remote_paths_on(RemotePlatform::Unix, HOME).dir_chain {
            files.entry(dir).or_insert(FakeFile {
                bytes: Vec::new(),
                mode: 0o700,
                is_dir: true,
            });
        }
        files.insert(
            path.to_string(),
            FakeFile {
                bytes: SERVER_BYTES.to_vec(),
                mode,
                is_dir: false,
            },
        );
    }

    fn serving(self, exe: &str) -> Self {
        *self.daemon_running.lock().unwrap() = true;
        self.files.lock().unwrap().insert(
            format!("{HOME}/{}/runtime.json", tty7_common::paths::CONFIG_SUBDIR),
            FakeFile {
                bytes: Vec::new(),
                mode: 0o600,
                is_dir: false,
            },
        );
        *self.running_exe.lock().unwrap() = Some(exe.to_string());
        self
    }

    fn journal(&self) -> Vec<Journal> {
        self.journal.lock().unwrap().clone()
    }

    fn file(&self, path: &str) -> Option<FakeFile> {
        self.files.lock().unwrap().get(path).cloned()
    }

    fn writes(&self) -> Vec<Journal> {
        self.journal()
            .into_iter()
            .filter(|j| !matches!(j, Journal::Exec(_)))
            .collect()
    }
}

impl RemoteOps for FakeRemote {
    fn home_dir(&self) -> Result<String, String> {
        Ok(HOME.to_string())
    }

    fn run(&self, cmd: &str) -> Result<ExecOutput, String> {
        self.journal.lock().unwrap().push(Journal::Exec(cmd.into()));
        let ok = |stdout: &str| {
            Ok(ExecOutput {
                status: Some(0),
                stdout: stdout.to_string(),
                stderr: String::new(),
            })
        };
        if cmd == "uname -sm" {
            return ok(&self.uname);
        }
        if cmd == under_sh(&running_exe_command(42)) {
            let exe = self.running_exe.lock().unwrap().clone().unwrap_or_default();
            return ok(&exe);
        }
        if cmd.contains("--stop") {
            if self.stop_fails {
                return Ok(ExecOutput {
                    status: Some(127),
                    stdout: String::new(),
                    stderr: "no shell over here would read that".into(),
                });
            }
            *self.daemon_running.lock().unwrap() = false;
            *self.running_exe.lock().unwrap() = None;
            return ok("");
        }
        if cmd.contains("runtime.json") {
            return ok(r#"{"pid":42,"port":12345,"token":"00000000-0000-4000-8000-000000000001"}"#);
        }
        if cmd.contains("--daemon") {
            self.journal.lock().unwrap().push(Journal::Launch);
            if let Some(error) = &self.startup_error {
                return Ok(ExecOutput {
                    status: Some(1),
                    stderr: error.clone(),
                    stdout: String::new(),
                });
            }
            *self.daemon_running.lock().unwrap() = true;
            *self.running_exe.lock().unwrap() = Some(BINARY.to_string());
            return ok("");
        }
        Err(format!("the fake remote does not know `{cmd}`"))
    }

    fn stat(&self, path: &str) -> Result<Option<RemoteStat>, String> {
        Ok(self.file(path).map(|f| RemoteStat {
            mode: f.mode,
            is_dir: f.is_dir,
        }))
    }

    fn mkdir(&self, path: &str) -> Result<(), String> {
        self.journal
            .lock()
            .unwrap()
            .push(Journal::Mkdir(path.into()));
        self.files
            .lock()
            .unwrap()
            .entry(path.to_string())
            .or_insert(FakeFile {
                bytes: Vec::new(),
                mode: 0o755,
                is_dir: true,
            });
        Ok(())
    }

    fn chmod(&self, path: &str, mode: u32) -> Result<(), String> {
        self.journal.lock().unwrap().push(Journal::Chmod {
            path: path.into(),
            mode,
        });
        match self.files.lock().unwrap().get_mut(path) {
            Some(f) => {
                f.mode = mode;
                Ok(())
            }
            None => Err("2: No such file".into()),
        }
    }

    fn put(&self, path: &str, bytes: &[u8]) -> Result<(), String> {
        self.journal.lock().unwrap().push(Journal::Put {
            path: path.into(),
            len: bytes.len(),
        });
        if let Some(e) = &self.put_error {
            return Err(e.clone());
        }
        self.files.lock().unwrap().insert(
            path.to_string(),
            FakeFile {
                bytes: bytes.to_vec(),
                mode: 0o644,
                is_dir: false,
            },
        );
        Ok(())
    }

    fn rename(&self, from: &str, to: &str) -> Result<(), String> {
        self.journal.lock().unwrap().push(Journal::Rename {
            from: from.into(),
            to: to.into(),
        });
        let mut files = self.files.lock().unwrap();
        match files.remove(from) {
            Some(f) => {
                files.insert(to.to_string(), f);
                Ok(())
            }
            None => Err("2: No such file".into()),
        }
    }

    fn remove_file(&self, path: &str) -> Result<(), String> {
        self.journal
            .lock()
            .unwrap()
            .push(Journal::Remove(path.into()));
        self.files.lock().unwrap().remove(path);
        Ok(())
    }

    fn list_dir(&self, path: &str) -> Result<Option<Vec<String>>, String> {
        let files = self.files.lock().unwrap();
        if !files.get(path).is_some_and(|f| f.is_dir) {
            return Ok(None);
        }
        let prefix = format!("{path}/");
        Ok(Some(
            files
                .keys()
                .filter_map(|k| k.strip_prefix(&prefix))
                .filter(|rest| !rest.contains('/'))
                .map(str::to_string)
                .collect(),
        ))
    }
}

struct FakeRelease {
    asset_bytes: Vec<u8>,
    manifest_of: Vec<u8>,
    fetched: Mutex<Vec<String>>,
    fail: Option<String>,
}

impl FakeRelease {
    fn new() -> Self {
        Self {
            asset_bytes: SERVER_BYTES.to_vec(),
            manifest_of: SERVER_BYTES.to_vec(),
            fetched: Mutex::new(Vec::new()),
            fail: None,
        }
    }

    fn corrupt(mut self) -> Self {
        self.asset_bytes = b"something else entirely".to_vec();
        self
    }

    fn manifest(&self) -> String {
        format!(
            "{}  {ASSET_LINUX_X86_64}\n{}  checksums-are-not-self-describing\n",
            checksums::hex(&checksums::sha256(&self.manifest_of)),
            checksums::hex(&checksums::sha256(b"noise")),
        )
    }

    fn fetched(&self) -> Vec<String> {
        self.fetched.lock().unwrap().clone()
    }
}

impl AssetFetcher for FakeRelease {
    fn get(&self, url: &str) -> Result<Vec<u8>, String> {
        self.fetched.lock().unwrap().push(url.to_string());
        if let Some(e) = &self.fail {
            return Err(e.clone());
        }
        if url.ends_with(CHECKSUMS_ASSET) {
            return Ok(self.manifest().into_bytes());
        }
        if url.ends_with(ASSET_LINUX_X86_64) {
            return Ok(self.asset_bytes.clone());
        }
        Err(format!("404: {url}"))
    }
}

struct FakeUser {
    decision: InstallDecision,
    asked: Mutex<Vec<InstallRequest>>,
}

impl FakeUser {
    fn approving() -> Self {
        Self {
            decision: InstallDecision::Approve,
            asked: Mutex::new(Vec::new()),
        }
    }
    fn declining() -> Self {
        Self {
            decision: InstallDecision::Decline,
            asked: Mutex::new(Vec::new()),
        }
    }
    fn asked(&self) -> Vec<InstallRequest> {
        self.asked.lock().unwrap().clone()
    }
}

impl InstallConfirm for FakeUser {
    fn confirm(&self, request: &InstallRequest) -> InstallDecision {
        self.asked.lock().unwrap().push(request.clone());
        self.decision
    }
}

#[test]
fn first_install_runs_all_six_steps() {
    let remote = FakeRemote::new();
    let release = FakeRelease::new();
    let user = FakeUser::approving();

    let paths = asset::remote_paths_on(RemotePlatform::Unix, HOME);
    Installer::with_source(
        &remote,
        &ReleaseDownload { fetch: &release },
        &user,
        "me@fresh-box:22",
    )
    .with_version(VERSION)
    .start_daemon(&paths)
    .expect("first connection deploys and starts the server");

    assert_eq!(user.asked()[0].asset, ASSET_LINUX_X86_64);
    assert_eq!(paths.binary, BINARY);
    assert!(
        remote
            .journal()
            .iter()
            .any(|step| matches!(step, Journal::Put { .. })),
        "bytes were transferred"
    );
    assert!(!user.asked().is_empty(), "a new machine is confirmed once");
    assert!(
        remote.journal().contains(&Journal::Launch),
        "nothing was serving, so a daemon was started"
    );

    let installed = remote
        .file(BINARY)
        .expect("the binary is at its final path");
    assert_eq!(installed.bytes, SERVER_BYTES, "the verified bytes landed");
    assert_eq!(installed.mode, 0o755, "and are executable");
    assert!(
        remote.file(&temp()).is_none(),
        "the temp name is consumed by the rename"
    );

    assert_eq!(
        release.fetched(),
        vec![
            format!(
                "https://github.com/bestruirui/tty7/releases/download/v{VERSION}/checksums.txt"
            ),
            format!(
                "https://github.com/bestruirui/tty7/releases/download/v{VERSION}/{ASSET_LINUX_X86_64}"
            ),
        ]
    );
}

#[test]
fn the_final_path_is_only_ever_reached_by_renaming_a_ready_temp() {
    let remote = FakeRemote::new();
    let release = FakeRelease::new();
    let user = FakeUser::approving();
    Installer::with_source(
        &remote,
        &ReleaseDownload { fetch: &release },
        &user,
        "me@fresh-box:22",
    )
    .with_version(VERSION)
    .deploy()
    .unwrap();

    let writes = remote.writes();

    assert!(
        !writes
            .iter()
            .any(|j| matches!(j, Journal::Put { path, .. } if path == BINARY)),
        "the binary path is never written to, only renamed onto: {writes:?}"
    );

    let put = writes
        .iter()
        .position(|j| matches!(j, Journal::Put { path, .. } if path == &temp()))
        .expect("the bytes go to the temp path");
    let chmod = writes
        .iter()
        .position(
            |j| matches!(j, Journal::Chmod { path, mode } if path == &temp() && *mode == 0o755),
        )
        .expect("the temp is made executable");
    let rename = writes
        .iter()
        .position(|j| matches!(j, Journal::Rename { from, to } if from == &temp() && to == BINARY))
        .expect("the temp is renamed onto the binary");

    assert!(put < chmod, "bytes before mode: {writes:?}");
    assert!(
        chmod < rename,
        "the temp is executable before it becomes visible: {writes:?}"
    );
    assert!(
        !writes[rename + 1..]
            .iter()
            .any(|j| matches!(j, Journal::Chmod { path, .. } if path == BINARY)),
        "no chmod after publication — that would be the window this ordering exists to close"
    );
}

#[test]
fn the_install_directory_is_created_in_order_and_locked_down() {
    let remote = FakeRemote::new();
    let release = FakeRelease::new();
    let user = FakeUser::approving();
    Installer::with_source(
        &remote,
        &ReleaseDownload { fetch: &release },
        &user,
        "me@fresh-box:22",
    )
    .with_version(VERSION)
    .deploy()
    .unwrap();

    let mkdirs: Vec<String> = remote
        .journal()
        .into_iter()
        .filter_map(|j| match j {
            Journal::Mkdir(p) => Some(p),
            _ => None,
        })
        .collect();
    assert_eq!(
        mkdirs,
        asset::remote_paths_on(RemotePlatform::Unix, HOME).dir_chain
    );
    assert_eq!(remote.file(BIN_DIR).unwrap().mode, 0o700);
}

#[test]
fn a_sha256_mismatch_aborts_before_touching_the_remote() {
    let remote = FakeRemote::new();
    let release = FakeRelease::new().corrupt();
    let user = FakeUser::approving();

    let err = Installer::with_source(
        &remote,
        &ReleaseDownload { fetch: &release },
        &user,
        "me@fresh-box:22",
    )
    .with_version(VERSION)
    .deploy()
    .expect_err("bytes that fail verification must never be installed");

    match err {
        InstallError::Checksum(ChecksumError::Mismatch {
            ref expected,
            ref actual,
            ..
        }) => assert_ne!(expected, actual),
        other => panic!("expected a checksum mismatch, got {other}"),
    }

    assert!(
        remote.writes().is_empty(),
        "nothing may be written after a failed verification: {:?}",
        remote.writes()
    );
    assert!(remote.file(&temp()).is_none());
    assert!(remote.file(BINARY).is_none());
    assert!(
        user.asked().is_empty(),
        "there is nothing to ask about — the download already failed its own check"
    );
    assert_eq!(
        release.fetched().len(),
        2,
        "and it is not retried: one manifest fetch, one asset fetch, then stop"
    );
}

#[test]
fn a_release_missing_our_asset_aborts() {
    let remote = FakeRemote::new();
    let mut release = FakeRelease::new();
    release.manifest_of = b"unrelated".to_vec();
    let user = FakeUser::approving();

    let err = Installer::with_source(
        &remote,
        &ReleaseDownload { fetch: &release },
        &user,
        "me@fresh-box:22",
    )
    .with_version(VERSION)
    .deploy()
    .unwrap_err();
    assert!(matches!(err, InstallError::Checksum(_)), "got {err}");
    assert!(remote.writes().is_empty());
}

#[test]
fn the_confirmation_states_path_size_and_origin() {
    let remote = FakeRemote::new();
    let release = FakeRelease::new();
    let user = FakeUser::approving();
    Installer::with_source(
        &remote,
        &ReleaseDownload { fetch: &release },
        &user,
        "me@fresh-box:22",
    )
    .with_version(VERSION)
    .deploy()
    .unwrap();

    let asked = user.asked();
    assert_eq!(asked.len(), 1, "asked exactly once");
    let request = &asked[0];
    assert_eq!(request.host, "me@fresh-box:22");
    assert_eq!(request.remote_path, BINARY);
    assert_eq!(request.asset, ASSET_LINUX_X86_64);
    assert_eq!(
        request.size_bytes,
        SERVER_BYTES.len() as u64,
        "the size quoted is the verified byte count, not a Content-Length promise"
    );
    assert!(request.source_url.contains("github.com"));
    assert!(request.source_url.contains(ASSET_LINUX_X86_64));
    assert_eq!(
        request.sha256,
        checksums::hex(&checksums::sha256(SERVER_BYTES))
    );
    assert_eq!(request.version, VERSION);
}

#[test]
fn declining_installs_nothing() {
    let remote = FakeRemote::new();
    let release = FakeRelease::new();
    let user = FakeUser::declining();

    let err = Installer::with_source(
        &remote,
        &ReleaseDownload { fetch: &release },
        &user,
        "me@fresh-box:22",
    )
    .with_version(VERSION)
    .deploy()
    .unwrap_err();
    assert!(matches!(err, InstallError::Declined { .. }), "got {err}");
    assert!(
        err.to_string().contains(BINARY),
        "the message names the path"
    );
    assert!(remote.writes().is_empty());
    assert!(remote.file(BINARY).is_none());
}

#[test]
fn the_default_confirmation_declines() {
    let request = InstallRequest {
        host: "me@somewhere:22".into(),
        version: VERSION.into(),
        asset: ASSET_LINUX_X86_64.into(),
        source_url: "https://example/x".into(),
        remote_path: BINARY.into(),
        size_bytes: 42,
        sha256: "00".repeat(32),
    };
    assert_eq!(
        DenyInstall.confirm(&request),
        InstallDecision::Decline,
        "no UI means no consent means no install"
    );
}

#[test]
fn upgrading_a_known_machine_does_not_ask_again() {
    let remote = FakeRemote::new().with_previous_install();
    let release = FakeRelease::new();
    let user = FakeUser::declining();

    Installer::with_source(
        &remote,
        &ReleaseDownload { fetch: &release },
        &user,
        "me@known-box:22",
    )
    .with_version(VERSION)
    .deploy()
    .expect("a requested update must not repeat first-install consent");

    assert!(
        remote
            .journal()
            .iter()
            .any(|step| matches!(step, Journal::Put { .. }))
    );
    assert!(
        user.asked().is_empty(),
        "no prompt on a machine we already use"
    );
    assert!(remote.file(BINARY).is_some());
}

#[test]
fn a_present_but_unexecutable_binary_is_reinstalled() {
    let remote = FakeRemote::new();
    remote.preinstall(BINARY, 0o644);
    let release = FakeRelease::new();
    let user = FakeUser::approving();

    Installer::with_source(
        &remote,
        &ReleaseDownload { fetch: &release },
        &user,
        "me@half-installed:22",
    )
    .with_version(VERSION)
    .start_daemon(&asset::remote_paths_on(RemotePlatform::Unix, HOME))
    .unwrap();

    assert!(
        remote
            .journal()
            .iter()
            .any(|step| matches!(step, Journal::Put { .. })),
        "a non-executable binary is not usable"
    );
    assert_eq!(remote.file(BINARY).unwrap().mode, 0o755);
}

#[test]
fn an_unsupported_machine_is_refused_before_any_work() {
    // A machine we publish nothing for on a system we do, on both systems we
    // do, and a system we do not — the three ways this can end, none of which
    // may touch the network or the remote box.
    for (uname, expect_unknown_machine) in [
        ("Linux armv7l", true),
        ("Darwin i386", true),
        ("FreeBSD amd64", false),
    ] {
        let mut remote = FakeRemote::new();
        remote.uname = format!("{uname}\n");
        let release = FakeRelease::new();
        let user = FakeUser::approving();

        let err = Installer::with_source(
            &remote,
            &ReleaseDownload { fetch: &release },
            &user,
            "me@odd-box:22",
        )
        .with_version(VERSION)
        .deploy()
        .unwrap_err();
        match err {
            InstallError::Unsupported(ref target) => {
                assert_eq!(target.raw(), uname);
                assert_eq!(
                    matches!(target, UnsupportedTarget::UnknownMachine { .. }),
                    expect_unknown_machine,
                    "{uname} was refused as {target:?}"
                );
            }
            other => panic!("{uname} must be refused, got {other}"),
        }
        assert!(err.to_string().contains(uname), "the refusal quotes itself");
        assert!(release.fetched().is_empty(), "nothing downloaded");
        assert!(remote.writes().is_empty(), "nothing written");
    }
}

#[test]
fn a_failed_write_names_the_path_and_does_not_fall_back() {
    let mut remote = FakeRemote::new();
    remote.put_error = Some("4: Failure (no space left on device)".to_string());
    let release = FakeRelease::new();
    let user = FakeUser::approving();

    let err = Installer::with_source(
        &remote,
        &ReleaseDownload { fetch: &release },
        &user,
        "me@full-disk:22",
    )
    .with_version(VERSION)
    .deploy()
    .unwrap_err();

    match err {
        InstallError::Write {
            ref path,
            ref reason,
        } => {
            assert_eq!(path, &temp(), "the exact path that failed");
            assert!(reason.contains("no space left"), "the server's own reason");
        }
        other => panic!("expected a write failure, got {other}"),
    }
    let message = err.to_string();
    assert!(message.contains(&temp()), "{message}");
    assert!(message.contains("no space left"), "{message}");

    let puts: Vec<_> = remote
        .journal()
        .into_iter()
        .filter(|j| matches!(j, Journal::Put { .. }))
        .collect();
    assert_eq!(puts.len(), 1, "not retried: {puts:?}");
    assert!(remote.file(BINARY).is_none());
}

#[test]
fn a_download_failure_names_the_url() {
    let remote = FakeRemote::new();
    let mut release = FakeRelease::new();
    release.fail = Some("connection refused".to_string());
    let user = FakeUser::approving();

    let err = Installer::with_source(
        &remote,
        &ReleaseDownload { fetch: &release },
        &user,
        "me@offline:22",
    )
    .with_version(VERSION)
    .deploy()
    .unwrap_err();
    match err {
        InstallError::Download { ref url, .. } => assert!(url.contains(&format!("v{VERSION}"))),
        other => panic!("expected a download failure, got {other}"),
    }
    assert!(remote.writes().is_empty());
}

#[test]
fn a_failed_launch_reports_the_server_error() {
    let mut remote = FakeRemote::new();
    remote.startup_error = Some("gRPC listener unavailable".into());
    remote.preinstall(BINARY, 0o755);
    let release = FakeRelease::new();
    let user = FakeUser::declining();
    let error = Installer::with_source(
        &remote,
        &ReleaseDownload { fetch: &release },
        &user,
        "me@broken-box:22",
    )
    .with_version(VERSION)
    .start_daemon(&asset::remote_paths_on(RemotePlatform::Unix, HOME))
    .unwrap_err();
    assert!(error.to_string().contains("gRPC listener unavailable"));
    remote.startup_error = None;
    Installer::with_source(
        &remote,
        &ReleaseDownload { fetch: &release },
        &user,
        "me@broken-box:22",
    )
    .with_version(VERSION)
    .start_daemon(&asset::remote_paths_on(RemotePlatform::Unix, HOME))
    .unwrap();
    assert!(*remote.daemon_running.lock().unwrap());
    assert!(release.fetched().is_empty());
    assert!(user.asked().is_empty());
    assert!(
        !remote
            .journal()
            .iter()
            .any(|entry| matches!(entry, Journal::Exec(command) if command.contains("--stop")))
    );
}

#[test]
fn restart_replaces_the_running_daemon() {
    let remote = FakeRemote::new().with_previous_install().serving(BINARY);
    remote.preinstall(BINARY, 0o755);
    let release = FakeRelease::new();
    let user = FakeUser::declining();

    Installer::with_source(
        &remote,
        &ReleaseDownload { fetch: &release },
        &user,
        "me@restart-box:22",
    )
    .with_version(VERSION)
    .restart_daemon()
    .expect("restart must succeed");

    let journal = remote.journal();
    let killed = journal
        .iter()
        .position(
            |j| matches!(j, Journal::Exec(c) if *c == format!("{} --stop", shell_quote(BINARY))),
        )
        .expect("the old daemon is asked to stop");
    let launched = journal.iter().position(|j| *j == Journal::Launch).unwrap();
    assert!(killed < launched, "stop before start — one socket, not two");
    assert!(*remote.daemon_running.lock().unwrap());
}

#[test]
fn a_restart_with_nothing_to_start_leaves_the_running_daemon_alone() {
    // A server is running elsewhere, but the deployment path has no executable.
    // Restart must leave those sessions running.
    let old = "/opt/tty7/tty7-server".to_string();
    let remote = FakeRemote::new().serving(&old);
    remote.preinstall(&old, 0o755);
    let release = FakeRelease::new();
    let user = FakeUser::declining();

    let refused = Installer::with_source(
        &remote,
        &ReleaseDownload { fetch: &release },
        &user,
        "me@behind-box:22",
    )
    .with_version(VERSION)
    .restart_daemon()
    .expect_err("there is no matching server to restart into");

    assert!(
        matches!(&refused, InstallError::NoServerToRestart { path, .. } if path == BINARY),
        "{refused:?}"
    );
    assert!(
        !remote.journal().iter().any(
            |j| matches!(j, Journal::Exec(c) if *c == format!("{} --stop", shell_quote(BINARY)))
        ),
        "nothing was stopped: {:?}",
        remote.journal()
    );
    assert!(
        *remote.daemon_running.lock().unwrap(),
        "the machine is still serving the build it was serving before"
    );
    assert_eq!(
        remote.running_exe.lock().unwrap().as_deref(),
        Some(old.as_str())
    );
}

#[test]
fn replacing_installs_the_matching_server_and_then_restarts_into_it() {
    let old = "/opt/tty7/tty7-server".to_string();
    let remote = FakeRemote::new().serving(&old);
    remote.preinstall(&old, 0o755);
    let release = FakeRelease::new();
    let user = FakeUser::approving();

    Installer::with_source(
        &remote,
        &ReleaseDownload { fetch: &release },
        &user,
        "me@behind-box:22",
    )
    .with_version(VERSION)
    .deploy()
    .expect("replace installs what restart could not find");

    assert!(remote.file(BINARY).is_some(), "the matching server landed");
    let journal = remote.journal();
    let killed = journal
        .iter()
        .position(
            |j| matches!(j, Journal::Exec(c) if *c == format!("{} --stop", shell_quote(&old))),
        )
        .expect("the old daemon is asked to stop");
    let written = journal
        .iter()
        .position(|j| matches!(j, Journal::Rename { to, .. } if to == BINARY))
        .expect("the new server is put in place");
    assert!(
        killed < written,
        "stop before replacing the executable: {journal:?}"
    );
    assert!(*remote.daemon_running.lock().unwrap());
}

/// An installed server whose bytes differ from the selected update.
fn installed_old_binary() -> FakeRemote {
    let remote = FakeRemote::new().with_previous_install().serving(BINARY);
    remote
        .files
        .lock()
        .unwrap()
        .get_mut(BINARY)
        .expect("preinstalled")
        .bytes = b"last month's tty7-server".to_vec();
    remote
}

#[test]
fn manual_deployment_replaces_the_installed_binary_and_restarts() {
    let remote = installed_old_binary();
    let release = FakeRelease::new();
    let user = FakeUser::declining();

    Installer::with_source(
        &remote,
        &ReleaseDownload { fetch: &release },
        &user,
        "me@stale-box:22",
    )
    .with_version(VERSION)
    .deploy()
    .expect("manual deployment replaces the installed binary");

    assert_eq!(
        remote.file(BINARY).unwrap().bytes,
        SERVER_BYTES.to_vec(),
        "this build's server replaced the one that was there"
    );
    assert!(
        user.asked().is_empty(),
        "a machine we already installed onto is not asked for consent again"
    );
    let journal = remote.journal();
    let written = journal
        .iter()
        .position(|j| matches!(j, Journal::Rename { from, to } if to == BINARY && from != BINARY))
        .expect("the upload lands under a temp name and is renamed into place");
    assert!(
        !journal
            .iter()
            .any(|j| matches!(j, Journal::Put { path, .. } if path == BINARY)),
        "never written in place over the file the running server was started from: {journal:?}"
    );
    let killed = journal
        .iter()
        .position(
            |j| matches!(j, Journal::Exec(c) if *c == format!("{} --stop", shell_quote(BINARY))),
        )
        .expect("the old daemon is asked to stop");
    let launched = journal
        .iter()
        .rposition(|j| *j == Journal::Launch)
        .expect("and the new one started");
    assert!(
        killed < written && written < launched,
        "stop, then install, then start: {journal:?}"
    );
    assert!(*remote.daemon_running.lock().unwrap());
}

#[test]
fn remote_paths_are_shell_quoted() {
    assert_eq!(shell_quote("/home/me/bin"), "'/home/me/bin'");
    assert_eq!(
        shell_quote("/home/my box/tty7-server"),
        "'/home/my box/tty7-server'"
    );
    assert_eq!(shell_quote("/home/o'brien/x"), r"'/home/o'\''brien/x'");
    let quoted = shell_quote("/tmp/x'; rm -rf ~; echo '");
    let inner = quoted
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
        .expect("wrapped in single quotes");
    assert!(
        !inner.replace(r"'\''", "\u{0}").contains('\''),
        "every interior quote is escaped, so nothing escapes the quoting: {quoted}"
    );
}

/// A stop that never reached the far end has to say so. It used to be
/// discarded outright, so the only thing anyone saw was the wait timing out —
/// which reads as "the daemon refused to die" when the truth was that the
/// command asking it to had fallen over before the `kill`.
#[test]
fn a_stop_that_failed_is_named_in_the_timeout() {
    let remote = FakeRemote::new()
        .with_previous_install()
        .refusing_to_stop()
        .serving(BINARY);
    remote.preinstall(BINARY, 0o755);
    let release = FakeRelease::new();
    let user = FakeUser::declining();

    let failed = Installer::with_source(
        &remote,
        &ReleaseDownload { fetch: &release },
        &user,
        "me@stubborn-box:22",
    )
    .with_version(VERSION)
    .restart_daemon()
    .expect_err("nothing stopped, so the restart cannot claim to have worked");

    let InstallError::Launch { reason } = &failed else {
        panic!("{failed:?}");
    };
    assert!(
        reason.contains("no shell over here"),
        "the reason has to carry why the stop failed, not just that it did: {reason}"
    );
    assert!(
        *remote.daemon_running.lock().unwrap(),
        "and the machine is left exactly as it was, not half stopped"
    );
}

#[test]
fn exec_failures_quote_stderr_when_there_is_any() {
    let with_stderr = ExecOutput {
        status: Some(127),
        stdout: String::new(),
        stderr: "sh: uname: not found\nmore noise\n".into(),
    };
    assert_eq!(with_stderr.failure_reason(), "sh: uname: not found");

    let silent = ExecOutput {
        status: Some(127),
        stdout: String::new(),
        stderr: "   \n".into(),
    };
    assert_eq!(silent.failure_reason(), "exit status 127");

    let killed = ExecOutput {
        status: None,
        stdout: String::new(),
        stderr: String::new(),
    };
    assert!(killed.failure_reason().contains("killed"));
    assert!(!killed.success());
}

#[test]
fn a_bundle_is_used_instead_of_downloading() {
    let dir = std::env::temp_dir().join(format!("tty7-bundle-src-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(ASSET_LINUX_X86_64), b"\x7fELF local build").unwrap();

    let release = FakeRelease::new();
    let source = BundledOrRelease {
        fetch: &release,
        bundled: bundled::BundledServerBinary::in_dirs(vec![dir.clone()]),
    };
    let loaded = source
        .load("26.7.5", ASSET_LINUX_X86_64)
        .expect("loads locally");
    assert_eq!(loaded.bytes, b"\x7fELF local build");
    assert!(
        release.fetched().is_empty(),
        "a local install must not touch the network"
    );
    assert!(
        loaded.origin.contains(&dir.display().to_string()),
        "the prompt names where the bytes came from: {}",
        loaded.origin
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn missing_bundled_binary_respects_the_build_channel() {
    let dir = std::env::temp_dir().join(format!("tty7-bundle-discover-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let release = FakeRelease::new();
    let source = BundledOrRelease {
        fetch: &release,
        bundled: bundled::BundledServerBinary::in_dirs(vec![dir.clone()]),
    };
    let loaded = source.load("26.7.5", ASSET_LINUX_X86_64);
    if cfg!(debug_assertions) {
        assert!(matches!(loaded, Err(InstallError::MissingBundled { .. })));
        assert!(release.fetched().is_empty());
    } else {
        assert_eq!(loaded.unwrap().bytes, SERVER_BYTES);
        assert_eq!(release.fetched().len(), 2);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[derive(Default)]
struct Reports(Mutex<Vec<(String, InstallPhase)>>);

impl InstallProgress for Reports {
    fn report(&self, host: &str, phase: InstallPhase) {
        self.0.lock().unwrap().push((host.to_string(), phase));
    }
}

impl Reports {
    fn all(&self) -> Vec<(String, InstallPhase)> {
        self.0.lock().unwrap().clone()
    }

    fn phases(&self) -> Vec<InstallPhase> {
        self.all().into_iter().map(|(_, phase)| phase).collect()
    }
}

struct ChunkedRelease {
    inner: FakeRelease,
    chunks: usize,
}

impl AssetFetcher for ChunkedRelease {
    fn get(&self, url: &str) -> Result<Vec<u8>, String> {
        self.inner.get(url)
    }

    fn get_with_progress(
        &self,
        url: &str,
        on_progress: &dyn Fn(u64, Option<u64>),
    ) -> Result<Vec<u8>, String> {
        let bytes = self.inner.get(url)?;
        let total = bytes.len() as u64;
        let step = total.div_ceil(self.chunks as u64).max(1);
        let mut done = 0;
        while done < total {
            done = (done + step).min(total);
            on_progress(done, Some(total));
        }
        Ok(bytes)
    }
}

#[test]
fn an_install_reports_both_transfers_to_completion() {
    let remote = FakeRemote::new();
    let release = ChunkedRelease {
        inner: FakeRelease::new(),
        chunks: 4,
    };
    let user = FakeUser::approving();
    let reports = Arc::new(Reports::default());

    with_install_progress(reports.clone(), || {
        Installer::with_source(
            &remote,
            &ReleaseDownload { fetch: &release },
            &user,
            "me@build-box:22",
        )
        .with_version(VERSION)
        .deploy()
    })
    .expect("install");
    assert!(
        remote
            .journal()
            .iter()
            .any(|step| matches!(step, Journal::Put { .. })),
        "the fake remote started empty"
    );

    let total = SERVER_BYTES.len() as u64;
    let phases = reports.phases();

    let downloads: Vec<(u64, Option<u64>)> = phases
        .iter()
        .filter_map(|p| match p {
            InstallPhase::Downloading { done, total } => Some((*done, *total)),
            _ => None,
        })
        .collect();
    assert!(
        downloads.len() > 1,
        "a chunked body should report more than once: {downloads:?}"
    );
    assert_eq!(
        downloads.last().map(|(done, _)| *done),
        Some(total),
        "the download's last report is the whole asset"
    );
    assert!(
        downloads.windows(2).all(|w| w[0].0 <= w[1].0),
        "a bar that goes backwards reads as a restart: {downloads:?}"
    );

    let uploads: Vec<u64> = phases
        .iter()
        .filter_map(|p| match p {
            InstallPhase::Uploading { done, .. } => Some(*done),
            _ => None,
        })
        .collect();
    assert_eq!(
        uploads.last(),
        Some(&total),
        "the upload reaches the byte count the consent prompt quoted"
    );

    let first_upload = phases
        .iter()
        .position(|p| matches!(p, InstallPhase::Uploading { .. }))
        .expect("an upload");
    let last_download = phases
        .iter()
        .rposition(|p| matches!(p, InstallPhase::Downloading { .. }))
        .expect("a download");
    assert!(
        last_download < first_upload,
        "downloading finishes before uploading starts: {phases:?}"
    );
}

#[test]
fn every_report_carries_the_host() {
    let remote = FakeRemote::new();
    let release = ChunkedRelease {
        inner: FakeRelease::new(),
        chunks: 3,
    };
    let user = FakeUser::approving();
    let reports = Arc::new(Reports::default());

    with_install_progress(reports.clone(), || {
        Installer::with_source(
            &remote,
            &ReleaseDownload { fetch: &release },
            &user,
            "me@build-box:22",
        )
        .with_version(VERSION)
        .deploy()
    })
    .expect("install");

    let hosts: Vec<String> = reports.all().into_iter().map(|(host, _)| host).collect();
    assert!(!hosts.is_empty(), "the install reported something");
    assert!(
        hosts.iter().all(|h| h == "me@build-box:22"),
        "one install, one machine: {hosts:?}"
    );
}

/// The upload's caption used to be the last thing an install said, so the
/// strip sat on "copying… 100%" through the whole startup wait — and when the
/// wait failed, that stale caption is what the user was left looking at. The
/// last word has to be the phase actually in progress.
#[test]
fn the_caption_moves_on_once_the_bytes_are_across() {
    let remote = FakeRemote::new();
    let release = FakeRelease::new();
    let user = FakeUser::approving();
    let reports = Arc::new(Reports::default());

    with_install_progress(reports.clone(), || {
        Installer::with_source(
            &remote,
            &ReleaseDownload { fetch: &release },
            &user,
            "me@build-box:22",
        )
        .with_version(VERSION)
        .deploy()
    })
    .expect("install");

    let phases = reports.phases();
    assert!(
        phases
            .iter()
            .any(|p| matches!(p, InstallPhase::Uploading { .. })),
        "the copy is still reported: {phases:?}"
    );
    assert_eq!(
        phases.last(),
        Some(&InstallPhase::Restarting),
        "and the wait for the far end is what the caption ends on: {phases:?}"
    );
}

#[test]
fn a_scoped_progress_sink_outranks_the_global_one() {
    let scoped = Arc::new(Reports::default());
    let phase = InstallPhase::Uploading { done: 1, total: 2 };

    install_progress().report("before", phase);
    with_install_progress(scoped.clone(), || {
        install_progress().report("inside", phase);
    });
    install_progress().report("after", phase);

    let seen: Vec<String> = scoped.all().into_iter().map(|(host, _)| host).collect();
    assert_eq!(
        seen,
        vec!["inside".to_string()],
        "only the reports raised inside the scope land in it"
    );
}

#[test]
fn a_fraction_is_either_absent_or_in_range() {
    assert_eq!(
        InstallPhase::Downloading {
            done: 0,
            total: None
        }
        .fraction(),
        None,
        "no Content-Length means no fraction to draw"
    );
    assert_eq!(
        InstallPhase::Uploading { done: 5, total: 0 }.fraction(),
        None,
        "a zero total is unknown, not complete"
    );
    assert_eq!(
        InstallPhase::Uploading {
            done: 50,
            total: 100
        }
        .fraction(),
        Some(0.5)
    );
    assert_eq!(
        InstallPhase::Uploading {
            done: 200,
            total: 100
        }
        .fraction(),
        Some(1.0),
        "an over-count is clamped rather than overflowing the track"
    );
}

#[test]
fn the_staging_path_carries_the_pid() {
    let staged = temp();
    assert_ne!(staged, TEMP_BASE);
    assert!(staged.contains(&std::process::id().to_string()), "{staged}");
    assert!(staged.ends_with(".tmp"), "still recognisable as staging");
    assert!(
        staged.rsplit('/').next().unwrap().starts_with('.'),
        "still hidden, so a killed upload is not mistaken for an install"
    );
    assert_eq!(
        staged.rsplit_once('/').unwrap().0,
        BINARY.rsplit_once('/').unwrap().0,
        "same directory, so the publishing rename is still atomic"
    );
}
