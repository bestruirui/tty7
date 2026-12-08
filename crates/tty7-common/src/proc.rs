use std::io::{self, Read};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const REAP_POLL: Duration = Duration::from_millis(25);

pub fn hide_console(cmd: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

pub fn hide_console_tokio(cmd: &mut tokio::process::Command) -> &mut tokio::process::Command {
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

pub fn output_within(cmd: &mut Command, timeout: Duration) -> io::Result<Output> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let out = std::thread::spawn({
        let pipe = child.stdout.take();
        move || drain(pipe)
    });
    let err = std::thread::spawn({
        let pipe = child.stderr.take();
        move || drain(pipe)
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        let status = child.try_wait()?;
        if let Some(status) = status
            && out.is_finished()
            && err.is_finished()
        {
            break status;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            if status.is_none() {
                let _ = child.kill();
                let _ = child.wait();
            }
            // Descendants can still hold the pipes, so do not join the readers.
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "{} or its output did not finish within {timeout:?}",
                    cmd.get_program().to_string_lossy()
                ),
            ));
        }
        std::thread::sleep(REAP_POLL.min(remaining));
    };

    Ok(Output {
        status,
        stdout: out.join().unwrap_or_default(),
        stderr: err.join().unwrap_or_default(),
    })
}

fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> Vec<u8> {
    let mut buf = Vec::new();
    if let Some(mut pipe) = pipe {
        let _ = pipe.read_to_end(&mut buf);
    }
    buf
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_command_that_hangs_is_killed_and_reported_as_timed_out() {
        let mut cmd = Command::new("sleep");
        cmd.arg("30");
        let started = Instant::now();
        let err = output_within(&mut cmd, Duration::from_millis(200))
            .expect_err("sleep 30 must not finish");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the call should return as soon as the deadline passes, took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_descendant_cannot_hold_output_past_the_deadline() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "(sleep 3) & exit 0"]);
        let started = Instant::now();
        let err = output_within(&mut cmd, Duration::from_millis(200))
            .expect_err("the background process keeps the output pipes open");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "output collection exceeded its deadline: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn output_larger_than_a_pipe_buffer_does_not_deadlock() {
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            "head -c 400000 /dev/zero | tr '\\0' x; printf error >&2",
        ]);
        let out = output_within(&mut cmd, Duration::from_secs(20)).expect("sh runs");
        assert!(out.status.success());
        assert_eq!(out.stdout, vec![b'x'; 400_000]);
        assert_eq!(out.stderr.as_slice(), b"error");
    }
}
