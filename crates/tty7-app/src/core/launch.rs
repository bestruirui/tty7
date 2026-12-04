#[cfg(target_os = "linux")]
use std::io;
#[cfg(any(unix, test))]
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tty7_client::connection as transport;
use tty7_client::v1::{GetServerInfoRequest, HandoffRequest, ServerInfo};
#[cfg(target_os = "linux")]
use tty7_common::config;

#[cfg(windows)]
mod windows;

static MISMATCHED_DAEMON: std::sync::Mutex<Option<ServerInfo>> = std::sync::Mutex::new(None);
static LOCAL_DAEMON: std::sync::Mutex<Option<(tty7_client::Client, ServerInfo)>> =
    std::sync::Mutex::new(None);

pub fn take_mismatched_daemon() -> Option<ServerInfo> {
    MISMATCHED_DAEMON.lock().unwrap().take()
}
pub fn note_daemon_mismatch(info: ServerInfo) {
    *MISMATCHED_DAEMON.lock().unwrap() = Some(info);
}

pub fn local_daemon_supports(feature: &str) -> bool {
    LOCAL_DAEMON
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|(_, info)| info.features.iter().any(|value| value == feature))
}

pub fn local_daemon_stale_build() -> Option<String> {
    LOCAL_DAEMON
        .lock()
        .unwrap()
        .as_ref()
        .filter(|(_, info)| info.api_version == Some(1))
        .and_then(|(_, info)| info.build.clone())
        .filter(|build| build != env!("CARGO_PKG_VERSION"))
}

pub fn local_connection() -> Option<(tty7_client::Client, ServerInfo)> {
    LOCAL_DAEMON.lock().unwrap().clone()
}

pub fn remember_local_connection(client: tty7_client::Client, info: ServerInfo) {
    *LOCAL_DAEMON.lock().unwrap() = Some((client, info));
}

async fn query_server() -> anyhow::Result<ServerInfo> {
    let (client, info) = tokio::time::timeout(Duration::from_secs(1), async {
        let mut client = tty7_client::Client::local().await?;
        let info = client
            .rpc
            .get_server_info(GetServerInfoRequest {})
            .await?
            .into_inner();
        Ok::<_, tonic::Status>((client, info))
    })
    .await??;
    *MISMATCHED_DAEMON.lock().unwrap() = (info.api_version != Some(1)).then(|| info.clone());
    remember_local_connection(client, info.clone());
    Ok(info)
}

pub async fn ensure_running() -> anyhow::Result<()> {
    if query_server().await.is_ok() {
        return Ok(());
    }
    #[cfg(windows)]
    {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tty7_common::update_guard::held() {
            if tokio::time::Instant::now() >= deadline {
                anyhow::bail!("a tty7 update is being installed");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    tokio::task::spawn_blocking(start_server).await??;
    query_server().await?;
    Ok(())
}

pub async fn restart() -> anyhow::Result<()> {
    stop().await?;
    ensure_running().await
}

pub async fn adopt_this_build() -> anyhow::Result<()> {
    if cfg!(debug_assertions)
        || local_daemon_stale_build().is_none()
        || !local_daemon_supports("handoff")
    {
        return Ok(());
    }
    hand_off().await
}

pub async fn hand_off() -> anyhow::Result<()> {
    let (mut client, before) = match local_connection() {
        Some(connection) => connection,
        None => {
            query_server().await?;
            local_connection().unwrap()
        }
    };
    let exe = tokio::task::spawn_blocking(server_executable).await??;
    client
        .rpc
        .handoff(HandoffRequest {
            exe: Some(exe.to_string_lossy().into_owned()),
        })
        .await?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(info) = query_server().await {
            if info.instance != before.instance {
                if info.api_version != Some(1)
                    || info.build.as_deref() != Some(env!("CARGO_PKG_VERSION"))
                {
                    anyhow::bail!("replacement server does not match this build");
                }
                return Ok(());
            }
        }
        if tokio::time::Instant::now() >= deadline {
            anyhow::bail!("server handoff did not complete within 30 seconds");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

pub async fn stop() -> anyhow::Result<()> {
    let exe = tokio::task::spawn_blocking(server_executable).await??;
    let output = tokio::process::Command::new(exe)
        .arg("--stop")
        .output()
        .await?;
    if !output.status.success() {
        anyhow::bail!(
            "server stop failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    *LOCAL_DAEMON.lock().unwrap() = None;
    *MISMATCHED_DAEMON.lock().unwrap() = None;
    Ok(())
}

pub fn recorded_daemon_is_dead() -> bool {
    recorded_daemon_is_dead_with(transport::recorded_pid(), daemon_process_alive)
}

/// The rule alone, so it can be tested without a runtime record on disk — pinning a
/// config directory would mean an env var, and that is process-global state
/// every other test running beside this one would inherit.
///
/// Note what a missing runtime record answers: **not dead**, because nothing here
/// knows otherwise. Callers must not read that as "alive" — a refused connect
/// is still the authority, and `ensure_running` keeps its own stale branch for
/// exactly that.
fn recorded_daemon_is_dead_with(recorded: Option<u32>, alive: impl Fn(u32) -> bool) -> bool {
    let Some(pid) = recorded else {
        return false;
    };
    pid > 4 && pid != std::process::id() && !alive(pid)
}

#[cfg(windows)]
fn daemon_process_alive(pid: u32) -> bool {
    !tty7_common::winproc::wait_for_exit(pid, Duration::ZERO)
}

#[cfg(not(windows))]
fn daemon_process_alive(pid: u32) -> bool {
    let Ok(mut system) = sysinfo::System::new() else {
        return true;
    };
    let pid = sysinfo::Pid::from_u32(pid);
    system.refresh_processes_specifics(
        sysinfo::ProcessesToUpdate::Some(&[pid]),
        true,
        sysinfo::ProcessRefreshKind::nothing().without_tasks(),
    );
    system
        .process(pid)
        .is_some_and(|p| p.status() != sysinfo::ProcessStatus::Zombie)
}

pub fn server_executable() -> anyhow::Result<PathBuf> {
    let exe = std::env::current_exe()
        .map_err(|e| anyhow::anyhow!("could not locate own executable: {e}"))?;
    #[cfg(target_os = "linux")]
    let exe = {
        use std::os::unix::ffi::OsStrExt;
        match exe.as_os_str().as_bytes().strip_suffix(b" (deleted)") {
            Some(path) => PathBuf::from(std::ffi::OsStr::from_bytes(path)),
            None => exe,
        }
    };
    let name = format!("tty7-server{}", std::env::consts::EXE_SUFFIX);
    let server = if exe.file_name().is_some_and(|n| n == name.as_str()) {
        exe
    } else {
        let server = exe.with_file_name(name);
        #[cfg(target_os = "linux")]
        if std::env::var_os("APPIMAGE").is_some() {
            return appimage_server(&server);
        }
        server
    };
    Ok(server)
}

#[cfg(target_os = "linux")]
// An AppImage mount can disappear with its GUI. Keep the server and its
// relative library paths available for surviving sessions and their hooks.
fn appimage_server(server: &Path) -> anyhow::Result<PathBuf> {
    if !server.is_file() {
        anyhow::bail!(
            "tty7-server is missing at {}; reinstall this application",
            server.display()
        );
    }
    let root = config::config_dir_path()
        .ok_or_else(|| anyhow::anyhow!("configuration directory is unavailable"))?
        .join("bin");
    std::fs::create_dir_all(&root)?;
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join("install.lock"))?;
    lock.lock()?;
    let version = format!("{}-v1", env!("CARGO_PKG_VERSION"));
    let installed = root.join(&version);
    let executable = installed.join("usr/bin/tty7-server");
    if executable.is_file() {
        return Ok(executable);
    }
    let stage = root.join(format!(".{version}-{}", std::process::id()));
    std::fs::create_dir(&stage)?;
    let result = (|| -> anyhow::Result<()> {
        std::fs::create_dir_all(stage.join("usr/bin"))?;
        std::fs::copy(server, stage.join("usr/bin/tty7-server"))?;
        let libraries = server
            .parent()
            .and_then(Path::parent)
            .ok_or_else(|| anyhow::anyhow!("AppImage server has no usr directory"))?
            .join("lib");
        copy_server_libraries(&libraries, &stage.join("usr/lib"))?;
        std::fs::rename(&stage, &installed)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&stage);
    }
    result?;
    Ok(executable)
}

#[cfg(target_os = "linux")]
fn copy_server_libraries(source: &Path, destination: &Path) -> io::Result<()> {
    std::fs::create_dir_all(destination)?;
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let target = destination.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            std::os::unix::fs::symlink(std::fs::read_link(entry.path())?, target)?;
        } else if kind.is_dir() {
            copy_server_libraries(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn start_server() -> anyhow::Result<()> {
    if crate::core::QUITTING.load(Ordering::Acquire) {
        anyhow::bail!("application is quitting");
    }
    let exe = server_executable()?;
    if !exe.is_file() {
        anyhow::bail!(
            "tty7-server is missing at {}; reinstall this application",
            exe.display()
        );
    }

    // Some Windows shell brokers enforce Redirection Trust on processes they
    // launch. An ordinary child inherits it and cannot traverse Scoop's
    // user-created `current` junctions. The policy cannot be relaxed in place,
    // so create the daemon through the clean interactive desktop shell only
    // when the enforcing bit is actually present.
    #[cfg(windows)]
    if windows::redirection_trust_enforced() {
        let args = vec![std::ffi::OsString::from("--daemon")];

        match windows::run_with_clean_parent(&exe, &args) {
            Ok(status) if status.success() => return Ok(()),
            Ok(status) => anyhow::bail!("server startup failed ({status})"),
            // The clean parent is unavailable whenever there is no interactive
            // Explorer to borrow — it is restarting, the shell was replaced, or
            // the session has no desktop at all. Losing it only costs junction
            // traversal inside the shells, so degrade to the ordinary path
            // instead of refusing to start tty7 at all.
            Err(error) => log::warn!(
                "could not spawn the daemon through the Windows desktop shell while \
                 Redirection Trust is enforced ({error}); falling back to the ordinary \
                 path, where Scoop-style junctions may be unreachable"
            ),
        }
    }

    let mut cmd = Command::new(&exe);
    cmd.arg("--daemon");
    #[cfg(target_os = "linux")]
    if std::env::var_os("APPIMAGE").is_some() {
        let bin = exe
            .parent()
            .ok_or_else(|| anyhow::anyhow!("server has no directory"))?;
        let lib = bin
            .parent()
            .ok_or_else(|| anyhow::anyhow!("server has no usr directory"))?
            .join("lib");
        for (name, directory) in [("PATH", bin.to_path_buf()), ("LD_LIBRARY_PATH", lib)] {
            let mut paths = vec![directory];
            if let Some(existing) = std::env::var_os(name) {
                paths.extend(std::env::split_paths(&existing));
            }
            cmd.env(name, std::env::join_paths(paths)?);
        }
    }

    if let Some(shell) = detect_parent_shell() {
        cmd.env("TTY7_DETECTED_SHELL", shell);
    }

    let output = cmd.output()?;
    if !output.status.success() {
        anyhow::bail!(
            "server startup failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn detect_parent_shell() -> Option<PathBuf> {
    let parent = sysinfo::Pid::from_u32(unsafe { libc::getppid() } as u32);
    let mut system = sysinfo::System::new().ok()?;
    system.refresh_processes_specifics(
        sysinfo::ProcessesToUpdate::Some(&[parent]),
        true,
        sysinfo::ProcessRefreshKind::nothing()
            .without_tasks()
            .with_exe(sysinfo::UpdateKind::Always),
    );
    system
        .process(parent)?
        .exe()
        .filter(|path| is_supported_shell(path))
        .map(Path::to_owned)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn detect_parent_shell() -> Option<PathBuf> {
    None
}

#[cfg(unix)]
fn is_supported_shell(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    matches!(
        name.to_ascii_lowercase().as_str(),
        "zsh"
            | "bash"
            | "fish"
            | "nu"
            | "nu.exe"
            | "pwsh"
            | "powershell"
            | "powershell.exe"
            | "pwsh.exe"
    )
}

#[cfg(all(test, windows))]
mod windows_spawn_tests {
    use super::*;
    use std::mem::size_of;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
    use windows_sys::Win32::System::Threading::{
        ProcessRedirectionTrustPolicy, SetProcessMitigationPolicy,
    };

    const INNER_ENV: &str = "TTY7_REDIRECTION_TRUST_INNER";
    const CLEAN_PARENT_ENV: &str = "TTY7_REDIRECTION_TRUST_CLEAN_PARENT";
    const PROBE_RESULT_ENV: &str = "TTY7_REDIRECTION_TRUST_PROBE_RESULT";
    const TEST_NAME: &str =
        "core::launch::windows_spawn_tests::daemon_spawn_does_not_inherit_redirection_trust";

    /// Redirection Trust cannot be disabled after it is enforced, so the outer
    /// test delegates the destructive policy change to a short-lived copy of
    /// the test executable. This keeps the remaining test process clean.
    #[test]
    fn daemon_spawn_does_not_inherit_redirection_trust() {
        // A probe process reports both its inherited policy and whether it can
        // traverse the fixture. Checking the policy directly keeps this test
        // deterministic on elevated CI runners, whose own junctions may remain
        // trusted even while Redirection Trust is enforced.
        if let Some(result) = std::env::var_os(PROBE_RESULT_ENV) {
            let result = PathBuf::from(result);
            let junction_probe = result
                .parent()
                .expect("probe result has a fixture directory")
                .join("current")
                .join("probe.txt");
            let verdict = if windows::redirection_trust_enforced() {
                "ENFORCED"
            } else if junction_probe.exists() {
                "CLEAN_OK"
            } else {
                "CLEAN_BLOCKED"
            };
            std::fs::write(result, verdict).expect("write mitigation probe verdict");
            return;
        }

        if std::env::var_os(INNER_ENV).is_none() {
            let output = Command::new(std::env::current_exe().expect("locate test executable"))
                .args(["--exact", TEST_NAME, "--nocapture"])
                .env(INNER_ENV, "1")
                .env(CLEAN_PARENT_ENV, std::process::id().to_string())
                .output()
                .expect("spawn isolated mitigation test process");
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success(),
                "isolated mitigation test failed:\nstdout:\n{stdout}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            // libtest exits 0 when `--exact` matches nothing, so a stale
            // TEST_NAME would turn this whole regression into a silent pass.
            assert!(
                stdout.contains("1 passed"),
                "the isolated mitigation test must actually run; TEST_NAME is probably stale:\n{stdout}"
            );
            return;
        }

        let clean_parent_pid: u32 = std::env::var(CLEAN_PARENT_ENV)
            .expect("clean parent pid")
            .parse()
            .expect("clean parent pid is numeric");

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time after epoch")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "tty7-redirection-trust-{}-{unique}",
            std::process::id()
        ));
        let target = root.join("version");
        let junction = root.join("current");
        let inherited_result = root.join("inherited-result.txt");
        let result = root.join("result.txt");
        let batch = root.join("junction probe.cmd");
        std::fs::create_dir_all(&target).expect("create junction target");
        std::fs::write(target.join("probe.txt"), b"ok").expect("write junction probe");

        let comspec = std::env::var_os("ComSpec").unwrap_or_else(|| "cmd.exe".into());
        let linked = Command::new(&comspec)
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&junction)
            .arg(&target)
            .status()
            .expect("create junction fixture");
        assert!(linked.success(), "mklink must create the junction fixture");

        let mut policy = 1u32;
        // SAFETY: The DWORD buffer exactly matches the Windows policy layout,
        // and only this disposable inner test process receives the policy.
        let enabled = unsafe {
            SetProcessMitigationPolicy(
                ProcessRedirectionTrustPolicy,
                (&raw mut policy).cast(),
                size_of::<u32>(),
            )
        };
        assert!(
            enabled != 0,
            "enable Redirection Trust: {}",
            std::io::Error::last_os_error()
        );
        assert!(
            windows::redirection_trust_enforced(),
            "tty7 must detect the enforcing policy before selecting the alternate spawn path"
        );

        // First prove that an ordinary child inherits the enforced policy.
        // This is the red-capable half of the regression and does not depend on
        // how Windows classifies the junction created by the current account.
        let inherited = Command::new(std::env::current_exe().expect("locate test executable"))
            .args(["--exact", TEST_NAME, "--nocapture"])
            .env(PROBE_RESULT_ENV, &inherited_result)
            .status()
            .expect("spawn ordinary mitigation probe");
        assert!(inherited.success(), "ordinary mitigation probe must run");
        assert_eq!(
            std::fs::read_to_string(&inherited_result)
                .expect("read inherited mitigation verdict")
                .trim(),
            "ENFORCED",
            "an ordinary child must demonstrate the policy inheritance that the alternate spawn path removes"
        );

        // The clean helper inherits INNER_ENV from this disposable process. A
        // batch wrapper adds the result path before launching another copy of
        // the test executable, whose first branch records its actual policy.
        let test_exe = std::env::current_exe().expect("locate test executable");
        let script = format!(
            "@echo off\r\nset \"{PROBE_RESULT_ENV}={}\"\r\n\"{}\" --exact \"{TEST_NAME}\" --nocapture\r\n",
            result.display(),
            test_exe.display(),
        );
        std::fs::write(&batch, script).expect("write mitigation probe batch");

        windows::run_with_parent(
            Path::new(&comspec),
            &[
                std::ffi::OsString::from("/d"),
                std::ffi::OsString::from("/c"),
                batch.as_os_str().to_owned(),
            ],
            clean_parent_pid,
        )
        .expect("spawn mitigation probe through clean logical parent");

        let deadline = Instant::now() + Duration::from_secs(5);
        while !result.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
        }

        let verdict = std::fs::read_to_string(&result).unwrap_or_else(|_| "MISSING".into());
        let _ = std::fs::remove_dir(&junction);
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(
            verdict.trim(),
            "CLEAN_OK",
            "a tty7 daemon child must drop the inherited policy and retain access to user-created junctions"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    #[test]
    fn supported_shell_detection_matches_shell_basenames_only() {
        assert!(is_supported_shell(Path::new("/opt/homebrew/bin/fish")));
        assert!(is_supported_shell(Path::new("/bin/zsh")));
        assert!(is_supported_shell(Path::new("/usr/bin/bash")));
        assert!(is_supported_shell(Path::new("/opt/homebrew/bin/nu")));
        assert!(is_supported_shell(Path::new("/portable/Nu.EXE")));
        assert!(!is_supported_shell(Path::new(
            "/Applications/kitty.app/kitty"
        )));
        assert!(!is_supported_shell(Path::new("/usr/bin/omp")));
    }

    #[test]
    fn a_missing_runtime_record_is_not_a_dead_daemon() {
        let dead = |_| false;
        let alive = |_| true;

        // A server may hold its lock before publishing runtime information.
        assert!(!recorded_daemon_is_dead_with(None, dead));

        // A live recorded pid alone does not establish that the server died.
        assert!(!recorded_daemon_is_dead_with(Some(4242), alive));

        // Our own pid: an in-process daemon, so certainly not dead.
        assert!(!recorded_daemon_is_dead_with(
            Some(std::process::id()),
            dead
        ));

        // Reserved low pids are never a daemon of ours; refuse to call them
        // dead so nothing downstream reaps them.
        for reserved in [0, 1, 4] {
            assert!(
                !recorded_daemon_is_dead_with(Some(reserved), dead),
                "pid {reserved} must never be treated as our dead daemon"
            );
        }

        // The one case that is evidence: a plausible pid that is gone.
        assert!(recorded_daemon_is_dead_with(Some(4242), dead));
    }
}
