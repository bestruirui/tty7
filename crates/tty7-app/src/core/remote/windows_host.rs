//! The commands the installer sends to a remote Windows host.
//!
//! Windows OpenSSH runs an exec request through whatever `DefaultShell` the
//! machine is configured with — `cmd.exe` out of the box, PowerShell or even a
//! Git-for-Windows `bash` on machines that changed it. None of the POSIX
//! scripts in [`super`] survive any of those, and no single quoting scheme
//! survives all three. So every command here is a PowerShell script shipped as
//! `-EncodedCommand`: base64 of UTF-16LE, which is nothing but letters, digits,
//! `+`, `/` and `=` — words every one of those shells passes through untouched.
//! Windows PowerShell 5.1 ships with every supported Windows, so there is
//! nothing to install first.
//!
//! Each script opens with a `# tty7:<tag>` comment. It costs nothing on the far
//! end, and it is how a log line — or a test's fake host — can tell which
//! script an opaque blob of base64 is.
//!
//! Paths arrive in the SFTP spelling the installer keeps (`/C:/Users/me/…`) and
//! are turned into native ones (`C:\Users\me\…`) here, at the last moment.

use base64::Engine as _;

use super::asset;

/// Starts the line [`probe_command`] prints, so nothing a profile or banner
/// prints can pass for the answer.
pub(crate) const PROBE_MARK: &str = "__tty7_windows__";

const TAG_PREFIX: &str = "# tty7:";

/// Quiet progress bars (Windows PowerShell serialises them to stderr as CLIXML
/// when output is redirected) and answer in UTF-8, so a profile directory with
/// a non-ASCII user name survives the trip.
const PREAMBLE: &str = "$ProgressPreference='SilentlyContinue'\n\
     try { [Console]::OutputEncoding = [Text.Encoding]::UTF8 } catch {}\n";

/// `powershell.exe … -EncodedCommand <base64>` for `body`, tagged `tag`.
pub(crate) fn powershell(tag: &str, body: &str) -> String {
    format!(
        "powershell.exe -NoLogo -NoProfile -NonInteractive -EncodedCommand {}",
        encode(&script(tag, body))
    )
}

fn script(tag: &str, body: &str) -> String {
    format!("{TAG_PREFIX}{tag}\n{PREAMBLE}{body}")
}

/// What `-EncodedCommand` takes: base64 over UTF-16LE.
fn encode(script: &str) -> String {
    let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    base64::engine::general_purpose::STANDARD.encode(utf16)
}

/// The tag and script behind a command [`powershell`] built, or `None` for
/// anything else. The inverse the tests and the logs read commands through.
pub(crate) fn decode(command: &str) -> Option<(String, String)> {
    let b64 = command
        .strip_prefix("powershell.exe ")?
        .rsplit_once("-EncodedCommand ")?
        .1
        .trim();
    let bytes = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    if bytes.len() % 2 != 0 {
        return None;
    }
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    let script = String::from_utf16(&units).ok()?;
    let tag = script.lines().next()?.strip_prefix(TAG_PREFIX)?.to_string();
    Some((tag, script))
}

/// How to name `command` in a message: an encoded script by its tag, since a
/// few kilobytes of base64 tell a reader nothing; anything else as itself.
pub(crate) fn label(command: &str) -> std::borrow::Cow<'_, str> {
    match decode(command) {
        Some((tag, _)) => format!("powershell `tty7:{tag}` script").into(),
        None => command.into(),
    }
}

/// A PowerShell single-quoted literal. PowerShell treats the typographic
/// single quotes as quote characters too, so each of them is doubled along
/// with the ASCII one — a path is data, and must never end the literal.
pub(crate) fn ps_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
            out.push(c);
        }
        out.push(c);
    }
    out.push('\'');
    out
}

/// The native spelling of an installer path, quoted for PowerShell.
fn native(sftp: &str) -> String {
    ps_quote(&asset::windows_native_path(sftp).unwrap_or_else(|| sftp.to_string()))
}

/// Asks the machine what it is. Printed rather than returned through the exit
/// status: a machine that is not Windows at all fails to run `powershell.exe`,
/// and that failure is the answer too.
///
/// `PROCESSOR_ARCHITEW6432` first: a 32-bit shell on a 64-bit machine reports
/// `x86` in `PROCESSOR_ARCHITECTURE`, and the machine is what the server has to
/// run on.
pub(crate) fn probe_command() -> String {
    powershell(
        "probe",
        &format!(
            "$a = $env:PROCESSOR_ARCHITEW6432\n\
             if (-not $a) {{ $a = $env:PROCESSOR_ARCHITECTURE }}\n\
             [Console]::Out.Write('{PROBE_MARK} ' + $a + \"`n\")\n"
        ),
    )
}

/// The architecture [`probe_command`] reported, or `None` when nothing
/// answered in its words.
pub(crate) fn parse_probe(stdout: &str) -> Option<String> {
    stdout.lines().find_map(|line| {
        line.trim()
            .strip_prefix(PROBE_MARK)
            .map(|arch| arch.trim().to_string())
    })
}

/// The image of the tty7 daemon this account is running, native-spelled, or
/// nothing.
///
/// Only this account's: an administrator can see every user's
/// processes, and another user's daemon is not the one this client talks to.
pub(crate) fn running_exe_command(pid: u32) -> String {
    powershell(
        "running-exe",
        &format!(
            "try {{ $process = Get-CimInstance Win32_Process -Filter \"ProcessId={pid}\"; if ($process.CommandLine -like '*--daemon*' -and (Invoke-CimMethod -InputObject $process -MethodName GetOwner).User -eq $env:USERNAME) {{ [Console]::Out.Write($process.ExecutablePath) }} }} catch {{}}\nexit 0\n"
        ),
    )
}

pub(crate) fn stop_command(binary: &str) -> String {
    powershell(
        "stop",
        &format!("& {} --stop\nexit $LASTEXITCODE\n", native(binary)),
    )
}

pub(crate) fn launch_command(binary: &str) -> String {
    powershell(
        "launch",
        &format!("& {} --daemon\nexit $LASTEXITCODE\n", native(binary)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const BINARY: &str = "/C:/Users/me/.tty7/bin/tty7-server.exe";

    #[test]
    fn an_encoded_command_round_trips_and_carries_its_tag() {
        let cmd = powershell("probe", "Write-Output 'héllo ✓'");
        let (tag, script) = decode(&cmd).expect("our own encoding decodes");
        assert_eq!(tag, "probe");
        assert!(script.ends_with("Write-Output 'héllo ✓'"), "{script}");
        assert!(script.contains("OutputEncoding"), "{script}");
        assert_eq!(decode("uname -sm"), None);
    }

    /// The whole point of the encoding: whatever the far end's default shell
    /// is, nothing in the line means anything to it.
    #[test]
    fn an_encoded_command_is_inert_in_every_windows_shell() {
        for cmd in [
            probe_command(),
            launch_command(BINARY),
            running_exe_command(42),
            stop_command(BINARY),
        ] {
            let (_, b64) = cmd.rsplit_once(' ').unwrap();
            assert!(
                b64.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=')),
                "{cmd}"
            );
            assert!(
                cmd.len() < 8000,
                "cmd.exe refuses lines over 8191 characters: {} for {:?}",
                cmd.len(),
                decode(&cmd).map(|(tag, _)| tag)
            );
        }
    }

    #[test]
    fn quoting_doubles_every_single_quote_powershell_knows() {
        assert_eq!(ps_quote(r"C:\Users\me"), r"'C:\Users\me'");
        assert_eq!(ps_quote("O'Brien"), "'O''Brien'");
        assert_eq!(ps_quote("O\u{2019}Brien"), "'O\u{2019}\u{2019}Brien'");
        assert_eq!(ps_quote("$env:x `n"), "'$env:x `n'");
    }

    #[test]
    fn commands_name_the_native_path() {
        let (tag, script) = decode(&launch_command(BINARY)).unwrap();
        assert_eq!(tag, "launch");
        assert!(
            script.contains(r"& 'C:\Users\me\.tty7\bin\tty7-server.exe' --daemon"),
            "{script}"
        );
        let (tag, script) = decode(&stop_command(BINARY)).unwrap();
        assert_eq!(tag, "stop");
        assert!(script.contains("tty7-server.exe' --stop"), "{script}");
    }

    #[test]
    fn the_probe_answer_is_found_among_banner_noise() {
        let out = "Windows PowerShell\r\nCopyright (C) Microsoft\r\n__tty7_windows__ AMD64\r\n";
        assert_eq!(parse_probe(out).as_deref(), Some("AMD64"));
        assert_eq!(parse_probe("__tty7_windows__ \n").as_deref(), Some(""));
        assert_eq!(
            parse_probe("'powershell.exe' is not recognized as an internal or external command"),
            None
        );
    }
}
