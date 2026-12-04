use std::path::Path;
use std::process::Stdio;

use tokio::io::AsyncReadExt;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::Status;
use tty7_proto::v1::{
    RunCommandRequest, RunCommandResponse, RunCommandResult, run_command_response,
};

pub fn run(
    request: RunCommandRequest,
    directory: &Path,
    env: &std::collections::HashMap<String, String>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<ReceiverStream<Result<RunCommandResponse, Status>>, Status> {
    let mut command = tokio::process::Command::new(request.program.unwrap());
    command
        .args(request.args)
        .current_dir(directory)
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    if let Some(workspace) = request.workspace_id {
        command.env("TTY7_WS", workspace);
    }
    tty7_common::proc::hide_console_tokio(&mut command);
    let mut child = command.spawn().map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => Status::not_found(error.to_string()),
        std::io::ErrorKind::PermissionDenied => Status::permission_denied(error.to_string()),
        std::io::ErrorKind::InvalidInput => Status::invalid_argument(error.to_string()),
        _ => Status::internal(error.to_string()),
    })?;
    let task = Task::new(&child).map_err(|error| Status::internal(error.to_string()))?;
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let (sender, receiver) = mpsc::channel(32);
    tokio::spawn(async move {
        let mut task = task;
        let mut out = vec![0; 16 * 1024];
        let mut err = vec![0; 16 * 1024];
        let (mut out_open, mut err_open) = (true, true);
        let mut exited = None;
        while out_open || err_open || exited.is_none() {
            let result = tokio::select! {
                _ = sender.closed() => return,
                _ = shutdown.changed() => return,
                result = child.wait(), if exited.is_none() => {
                    match result {
                        Ok(status) => { exited = Some(status); continue; }
                        Err(error) => Err(error),
                    }
                }
                result = stdout.read(&mut out), if out_open => {
                    match result {
                        Ok(0) => { out_open = false; continue; }
                        Ok(count) => Ok(run_command_response::Event::Stdout(out[..count].to_vec())),
                        Err(error) => Err(error),
                    }
                }
                result = stderr.read(&mut err), if err_open => {
                    match result {
                        Ok(0) => { err_open = false; continue; }
                        Ok(count) => Ok(run_command_response::Event::Stderr(err[..count].to_vec())),
                        Err(error) => Err(error),
                    }
                }
            };
            let event = match result {
                Ok(event) => event,
                Err(error) => {
                    let _ = sender.send(Err(Status::internal(error.to_string()))).await;
                    return;
                }
            };
            if sender
                .send(Ok(RunCommandResponse { event: Some(event) }))
                .await
                .is_err()
            {
                return;
            }
        }
        let _ = sender
            .send(Ok(RunCommandResponse {
                event: Some(run_command_response::Event::Finished(RunCommandResult {
                    exit_code: exited.unwrap().code(),
                })),
            }))
            .await;
        task.complete = true;
    });
    Ok(ReceiverStream::new(receiver))
}

struct Task {
    complete: bool,
    #[cfg(unix)]
    group: u32,
    #[cfg(windows)]
    job: std::os::windows::io::OwnedHandle,
}

impl Task {
    fn new(child: &tokio::process::Child) -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            Ok(Self {
                complete: false,
                group: child.id().unwrap(),
            })
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
            use windows_sys::Win32::System::JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject,
            };
            // 作业对象在取消时终止本次命令及其子进程。
            let raw = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if raw.is_null() {
                return Err(std::io::Error::last_os_error());
            }
            let job = unsafe { OwnedHandle::from_raw_handle(raw) };
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if unsafe {
                SetInformationJobObject(
                    job.as_raw_handle(),
                    JobObjectExtendedLimitInformation,
                    (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                    std::mem::size_of_val(&limits) as u32,
                )
            } == 0
                || unsafe {
                    AssignProcessToJobObject(job.as_raw_handle(), child.raw_handle().unwrap())
                } == 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(Self {
                complete: false,
                job,
            })
        }
    }
}

impl Drop for Task {
    fn drop(&mut self) {
        #[cfg(unix)]
        if !self.complete {
            // 进程组在启动时单独创建，只属于本次命令。
            unsafe {
                libc::kill(-(self.group as i32), libc::SIGKILL);
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            if self.complete {
                use windows_sys::Win32::System::JobObjects::{
                    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                    SetInformationJobObject,
                };
                let limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
                unsafe {
                    SetInformationJobObject(
                        self.job.as_raw_handle(),
                        JobObjectExtendedLimitInformation,
                        (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                        std::mem::size_of_val(&limits) as u32,
                    );
                }
            }
        }
    }
}
