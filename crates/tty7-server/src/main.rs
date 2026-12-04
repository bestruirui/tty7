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
    #[cfg(unix)]
    let handoff = tty7_server::handoff::requested();
    // Consume the private launch environment before creating runtime threads or pane shells.
    unsafe {
        std::env::remove_var("TTY7_DAEMON_CHILD");
        #[cfg(unix)]
        std::env::remove_var("TTY7_HANDOFF_FDS");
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
                tty7_server::agent_hooks::run_agent_hook(agent, event).await;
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
            tty7_server::grpc::serve(
                #[cfg(unix)]
                handoff,
            )
            .await?;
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

async fn stop() -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use windows_sys::Win32::Foundation::{
            ERROR_INVALID_PARAMETER, WAIT_OBJECT_0, WAIT_TIMEOUT,
        };
        use windows_sys::Win32::System::Threading::*;
        let path = tty7_common::paths::config_path("runtime.json").unwrap();
        let Some(runtime) =
            tty7_common::config::read_json::<tty7_common::config::ServerRuntime>(&path)?
        else {
            return Ok(());
        };
        let (Some(pid), Some(token)) = (runtime.pid, runtime.token) else {
            return Ok(());
        };
        let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
        if process.is_null() {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
                Ok(())
            } else {
                Err(error)
            };
        }
        let process = unsafe { OwnedHandle::from_raw_handle(process) };
        let name = tty7_server::stop_event_name(pid, token);
        let event = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr()) };
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        let event = unsafe { OwnedHandle::from_raw_handle(event) };
        if unsafe { SetEvent(event.as_raw_handle()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        match unsafe { WaitForSingleObject(process.as_raw_handle(), 30_000) } {
            WAIT_OBJECT_0 => Ok(()),
            WAIT_TIMEOUT => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "server did not stop",
            )),
            _ => Err(io::Error::last_os_error()),
        }
    }
    #[cfg(unix)]
    {
        let Some(pid) = tty7_common::singleton::holder_pid() else {
            return Ok(());
        };
        if unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) } != 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ESRCH) {
                return Err(error);
            }
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while tty7_common::singleton::holder_pid() == Some(pid) {
            if tokio::time::Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "server did not stop",
                ));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(())
    }
}
