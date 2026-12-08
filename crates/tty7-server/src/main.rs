#![cfg_attr(windows, windows_subsystem = "windows")]

use std::io;
use std::process::{ExitCode, Stdio};
use std::time::Duration;
use tty7_proto::v1::{GetServerInfoRequest, tty7_service_client::Tty7ServiceClient};

const USAGE: &str = "Usage:
    tty7-server --daemon
    tty7-server --stop
    tty7-server --version
    tty7-server agent-hook <agent> <event>";

fn main() -> ExitCode {
    let daemon = std::env::var_os("TTY7_DAEMON_CHILD").is_some();
    // Consume the private launch environment before creating runtime threads or pane shells.
    unsafe {
        std::env::remove_var("TTY7_DAEMON_CHILD");
    }
    let args: Vec<_> = std::env::args().skip(1).collect();
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    if matches!(args.as_slice(), ["--version"] | ["-V"]) {
        println!("tty7-server {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let result: anyhow::Result<()> = runtime.block_on(async {
        match args.as_slice() {
            ["agent-hook", agent, event] => {
                tty7_server::agent::hooks::run_agent_hook(agent, event).await;
                return Ok(());
            }
            ["agent-hook"] => return Ok(()),
            ["--daemon"] | ["--stop"] => {}
            _ => anyhow::bail!("{USAGE}"),
        }
        tty7_common::paths::prepare_config_dir()?;
        tty7_common::crash::install("server");
        tty7_common::logfile::install("server");
        if args == ["--stop"] {
            stop().await?;
        } else if daemon {
            tty7_server::grpc::serve().await?;
        } else {
            start().await?;
        }
        Ok(())
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            log::error!("{error:#}");
            eprintln!("tty7-server: {error:#}");
            ExitCode::FAILURE
        }
    }
}

async fn start() -> anyhow::Result<()> {
    let mut command = tokio::process::Command::new(std::env::current_exe()?);
    command
        .arg("--daemon")
        .env("TTY7_DAEMON_CHILD", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    unsafe {
        // setsid is async-signal-safe between fork and exec.
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    #[cfg(windows)]
    use windows_sys::Win32::System::Threading::{CREATE_BREAKAWAY_FROM_JOB, DETACHED_PROCESS};
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::{
            HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
        };
        // Close the launcher's output pipes at its exit, even if its caller made them inheritable.
        for handle in [
            io::stdin().as_raw_handle(),
            io::stdout().as_raw_handle(),
            io::stderr().as_raw_handle(),
        ] {
            if !handle.is_null()
                && handle != INVALID_HANDLE_VALUE
                && unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } == 0
            {
                return Err(io::Error::last_os_error().into());
            }
        }
    }
    #[cfg(windows)]
    let mut child = match command
        .creation_flags(DETACHED_PROCESS | CREATE_BREAKAWAY_FROM_JOB)
        .spawn()
    {
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            command.creation_flags(DETACHED_PROCESS).spawn()?
        }
        result => result?,
    };
    #[cfg(not(windows))]
    let mut child = command.spawn()?;
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Some(status) = child.try_wait()?
                && !status.success()
            {
                let path = tty7_common::paths::config_path("logs/tty7.log").unwrap();
                anyhow::bail!("server exited ({status}); see {}", path.display());
            }
            if server_ready().await.is_ok() {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("server did not start within 15 seconds"))?
}

async fn server_ready() -> io::Result<()> {
    use tty7_transport::{Loopback, Transport};
    let path = tty7_common::paths::config_path("runtime.json")
        .ok_or_else(|| io::Error::other("configuration directory is unavailable"))?;
    let Some(runtime) =
        tty7_common::config::read_json::<tty7_common::config::ServerRuntime>(&path)?
    else {
        return Err(io::ErrorKind::NotConnected.into());
    };
    let (Some(port), Some(token)) = (runtime.port, runtime.token) else {
        return Err(io::ErrorKind::NotConnected.into());
    };
    let channel = Loopback(port.get())
        .connect()
        .await
        .map_err(io::Error::other)?;
    let mut request = tonic::Request::new(GetServerInfoRequest {});
    request
        .metadata_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    Tty7ServiceClient::new(channel)
        .get_server_info(request)
        .await
        .map_err(io::Error::other)?;
    Ok(())
}

async fn stop() -> io::Result<()> {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System};

    let path = tty7_common::paths::config_path("runtime.json").unwrap();
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let published = file.metadata()?.modified()?;
    let json = io::read_to_string(file)?;
    let runtime: tty7_common::config::ServerRuntime =
        serde_json::from_str(tty7_common::config::strip_bom(&json))?;
    let (Some(pid), Some(_)) = (runtime.pid, runtime.token) else {
        return Ok(());
    };
    if !(2..=i32::MAX as u32).contains(&pid) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid server PID",
        ));
    }
    let process_id = Pid::from_u32(pid);
    let mut system = System::new().map_err(io::Error::other)?;
    let mut process_start = || {
        system.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[process_id]),
            true,
            ProcessRefreshKind::nothing().without_tasks(),
        );
        system
            .process(process_id)
            .filter(|process| process.status() != ProcessStatus::Zombie)
            .map(|process| process.start_time())
    };
    let Some(started) = process_start() else {
        return Ok(());
    };
    // A process born after this record was published has reused the server's PID.
    if std::time::UNIX_EPOCH + Duration::from_secs(started) > published {
        return Ok(());
    }

    #[cfg(unix)]
    if unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) } != 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            return Ok(());
        }
        return Err(error);
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use windows_sys::Win32::System::Threading::{EVENT_MODIFY_STATE, OpenEventW, SetEvent};
        let name = tty7_server::stop_event_name(pid, runtime.token.unwrap());
        let event = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr()) };
        if event.is_null() {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::NotFound {
                return Err(error);
            }
        } else {
            let event = unsafe { OwnedHandle::from_raw_handle(event) };
            if unsafe { SetEvent(event.as_raw_handle()) } == 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    tokio::time::timeout(Duration::from_secs(30), async {
        while process_start() == Some(started) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "server did not stop"))
}
