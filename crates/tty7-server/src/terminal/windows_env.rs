//! Refresh the Windows environment when a pane is created, so registry changes
//! reach new shells without restarting the daemon. Windows builds the user
//! environment; tty7 preserves additional paths inherited from its launcher.

use std::collections::BTreeMap;
use std::path::Path;
use tty7_common::path::same_local_path;
use windows_sys::Win32::Foundation::{BOOL, CloseHandle, HANDLE};
use windows_sys::Win32::Security::{TOKEN_DUPLICATE, TOKEN_QUERY};
use windows_sys::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

const MAX_EXPANSION_DEPTH: u8 = 8;

/// Returns variables to apply before the pane's configured overrides. On failure,
/// the caller keeps the environment already inherited by its command.
pub(crate) fn refreshed_pane_environment() -> Vec<(String, String)> {
    let mut token = std::ptr::null_mut();
    // SAFETY: the current process handle is valid and `token` is an out-parameter.
    if unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_QUERY | TOKEN_DUPLICATE,
            &mut token,
        )
    } == 0
    {
        log::warn!(
            "cannot open the Windows process token; pane keeps the inherited environment: {}",
            std::io::Error::last_os_error()
        );
        return Vec::new();
    }

    let machine = read_environment(std::ptr::null_mut(), 0);
    let environment = read_environment(token, 1);
    // SAFETY: `token` was opened above and neither environment block needs it now.
    unsafe { CloseHandle(token) };
    let mut environment = match environment {
        Ok(environment) => environment,
        Err(error) => {
            log::warn!(
                "cannot refresh the Windows environment; pane keeps the inherited block: {error}"
            );
            return Vec::new();
        }
    };

    // Preserve both scopes of PSModulePath even when the user value replaces the
    // machine value in the user environment block.
    match machine {
        Ok(machine) => {
            if let (Some((_, machine_path)), Some((_, user_path))) = (
                machine
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case("PSModulePath")),
                environment
                    .iter_mut()
                    .find(|(name, _)| name.eq_ignore_ascii_case("PSModulePath")),
            ) {
                *user_path = append_missing_entries(machine_path, user_path);
            }
        }
        Err(error) => log::warn!("cannot read the Windows system environment: {error}"),
    }

    let values: BTreeMap<String, String> = environment
        .iter()
        .map(|(name, value)| (name.to_ascii_lowercase(), value.clone()))
        .collect();
    for name in ["PATH", "PSModulePath"] {
        if let Some((_, value)) = environment
            .iter_mut()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
        {
            *value = expand(value, &values, MAX_EXPANSION_DEPTH);
            let Ok(inherited) = std::env::var(name) else {
                continue;
            };
            let inherited = expand(&inherited, &values, MAX_EXPANSION_DEPTH);
            // Refreshed commands take precedence; PowerShell keeps the module
            // order established by the launching shell.
            *value = if name == "PSModulePath" {
                append_missing_entries(&inherited, value)
            } else {
                append_missing_entries(value, &inherited)
            };
        }
    }
    environment
}

fn read_environment(token: HANDLE, inherit: BOOL) -> std::io::Result<Vec<(String, String)>> {
    let mut block = std::ptr::null_mut();
    // SAFETY: `token` is an open process token or null for the system environment;
    // `block` is a valid out-parameter.
    if unsafe { CreateEnvironmentBlock(&mut block, token, inherit) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut environment = Vec::new();
    // SAFETY: a successful call returns UTF-16 strings terminated by NUL, followed
    // by a second NUL. The block stays allocated until all strings are copied.
    unsafe {
        let mut entry = block.cast::<u16>();
        while *entry != 0 {
            let mut len = 0;
            while *entry.add(len) != 0 {
                len += 1;
            }
            let units = std::slice::from_raw_parts(entry, len);
            // Windows also includes drive-directory entries such as `=C:=C:\`.
            if let Some(separator) = units
                .iter()
                .enumerate()
                .skip(1)
                .find_map(|(i, unit)| (*unit == u16::from(b'=')).then_some(i))
            {
                if let (Ok(name), Ok(value)) = (
                    String::from_utf16(&units[..separator]),
                    String::from_utf16(&units[separator + 1..]),
                ) {
                    environment.push((name, value));
                }
            }
            entry = entry.add(len + 1);
        }
        DestroyEnvironmentBlock(block);
    }
    Ok(environment)
}

fn append_missing_entries(base: &str, extra: &str) -> String {
    let mut out: Vec<&str> = base.split(';').filter(|e| !e.is_empty()).collect();
    for entry in extra.split(';').filter(|e| !e.is_empty()) {
        if !out
            .iter()
            .any(|kept| same_local_path(Path::new(kept), Path::new(entry)))
        {
            out.push(entry);
        }
    }
    out.join(";")
}

/// Expand references in path lists against the refreshed environment.
///
/// A reference whose name is not defined is left in the output verbatim —
/// Windows does the same, and a `PATH` entry silently collapsing to nothing
/// would be far harder to diagnose than a visible `%NOPE%\bin`. `depth` bounds
/// the chain so a value that refers to itself terminates instead of hanging
/// the spawn path.
fn expand(value: &str, env: &BTreeMap<String, String>, depth: u8) -> String {
    if depth == 0 || !value.contains('%') {
        return value.to_string();
    }
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(open) = rest.find('%') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        match after.find('%') {
            Some(close) => {
                let name = &after[..close];
                match env.get(&name.to_ascii_lowercase()) {
                    Some(value) if !name.is_empty() => {
                        out.push_str(&expand(value, env, depth - 1));
                    }
                    // Undefined (or the empty name of a literal `%%`): keep the
                    // reference as written.
                    _ => {
                        out.push('%');
                        out.push_str(name);
                        out.push('%');
                    }
                }
                rest = &after[close + 1..];
            }
            // An unpaired `%` is ordinary text.
            None => {
                out.push('%');
                out.push_str(after);
                return out;
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tty7_common::winstr::wide_z;
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_SZ, RegCloseKey, RegDeleteValueW,
        RegOpenKeyExW, RegSetValueExW,
    };

    const USER_ENVIRONMENT_KEY: &str = "Environment";

    const PROBE_VALUE: &str = "refreshed-at-spawn";

    /// Writes one scratch value into `HKCU\Environment` and removes it on
    /// drop, so a failing assertion cannot leave the user's environment
    /// dirty. Nothing else in the hive is touched — in particular the real
    /// `PATH` is only ever read.
    struct ScratchUserVar {
        key: HKEY,
        name: String,
    }

    impl ScratchUserVar {
        fn set() -> std::io::Result<Self> {
            let name = format!("TTY7_TEST_{}", uuid::Uuid::new_v4().simple()).to_ascii_uppercase();
            let mut key: HKEY = std::ptr::null_mut();
            let subkey = wide_z(USER_ENVIRONMENT_KEY);
            // SAFETY: NUL-terminated subkey buffer, valid out-parameter.
            let opened = unsafe {
                RegOpenKeyExW(
                    HKEY_CURRENT_USER,
                    subkey.as_ptr(),
                    0,
                    KEY_SET_VALUE,
                    &mut key as *mut HKEY,
                )
            };
            if opened != ERROR_SUCCESS {
                return Err(std::io::Error::from_raw_os_error(opened as i32));
            }
            let name_wide = wide_z(&name);
            let value = wide_z(PROBE_VALUE);
            // SAFETY: `value` is a NUL-terminated UTF-16 buffer and the byte
            // count covers exactly it, which is what `REG_SZ` expects.
            let set = unsafe {
                RegSetValueExW(
                    key,
                    name_wide.as_ptr(),
                    0,
                    REG_SZ,
                    value.as_ptr().cast::<u8>(),
                    (value.len() * 2) as u32,
                )
            };
            if set != ERROR_SUCCESS {
                // SAFETY: `key` was opened above and is dropped here.
                unsafe { RegCloseKey(key) };
                return Err(std::io::Error::from_raw_os_error(set as i32));
            }
            Ok(Self { key, name })
        }
    }

    impl Drop for ScratchUserVar {
        fn drop(&mut self) {
            let name = wide_z(&self.name);
            // SAFETY: `self.key` is the key opened in `set` and is closed
            // immediately afterwards.
            unsafe {
                RegDeleteValueW(self.key, name.as_ptr());
                RegCloseKey(self.key);
            }
        }
    }

    #[test]
    fn the_refresh_keeps_the_essentials_a_shell_needs() {
        let env = refreshed_pane_environment();
        for required in ["PATH", "SystemRoot", "USERPROFILE", "ComSpec"] {
            assert!(
                lookup(&env, required).is_some_and(|v| !v.is_empty()),
                "{required} missing from the refreshed environment"
            );
        }
        // Fully expanded: nothing may reach a pane still spelled `%Name%`
        // for a name the merge could resolve.
        let path = lookup(&env, "PATH").expect("PATH");
        assert!(
            !path.to_ascii_lowercase().contains("%systemroot%"),
            "PATH still carries an unexpanded reference: {path}"
        );
        // And the daemon's own directories are not thrown away.
        let values: BTreeMap<String, String> = env
            .iter()
            .map(|(name, value)| (name.to_ascii_lowercase(), value.clone()))
            .collect();
        for entry in std::env::var("PATH").unwrap_or_default().split(';') {
            if entry.is_empty() {
                continue;
            }
            assert!(
                path.split(';').any(|kept| {
                    same_local_path(
                        Path::new(kept),
                        Path::new(&expand(entry, &values, MAX_EXPANSION_DEPTH)),
                    )
                }),
                "refresh dropped {entry:?} from PATH"
            );
        }
    }

    /// Exercises registry refresh and inheritance by a real ConPTY child.
    #[test]
    fn a_real_child_process_resolves_a_variable_added_after_startup() {
        use portable_pty::{CommandBuilder, PtySize, native_pty_system};
        use std::io::Read;

        let scratch = ScratchUserVar::set().expect("write a unique HKCU\\Environment probe");
        assert!(
            std::env::var_os(&scratch.name).is_none(),
            "the probe must not be in this process's own block"
        );

        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 120,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("openpty");
        let mut cmd = CommandBuilder::new("cmd.exe");
        cmd.args(["/d", "/c"]);
        cmd.arg(format!("echo probe=%{}%", scratch.name));
        for (k, v) in refreshed_pane_environment() {
            cmd.env(k, v);
        }
        let mut child = pair.slave.spawn_command(cmd).expect("spawn");
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().expect("reader");
        let collector = std::thread::spawn(move || {
            let mut out = Vec::new();
            let _ = reader.read_to_end(&mut out);
            out
        });
        let status = child.wait().expect("wait for cmd.exe");
        drop(pair.master);
        let out = collector.join().expect("collector");
        let text = String::from_utf8_lossy(&out);
        assert!(status.success(), "the child exited with {status}: {text:?}");
        assert!(
            text.contains(&format!("probe={PROBE_VALUE}")),
            "the child did not resolve the new variable; it printed {text:?}"
        );
    }

    fn lookup(env: &[(String, String)], name: &str) -> Option<String> {
        env.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    }

    #[test]
    fn process_only_path_entries_are_kept_after_the_registry_ones() {
        let env = BTreeMap::from([("systemroot".to_string(), r"C:\Windows".to_string())]);
        let inherited = expand(
            r"C:\Program Files\Git\usr\bin;%SystemRoot%;C:\Users\me\bin",
            &env,
            MAX_EXPANSION_DEPTH,
        );
        assert_eq!(
            append_missing_entries(r"C:\Windows;C:\Users\me\bin", &inherited),
            r"C:\Windows;C:\Users\me\bin;C:\Program Files\Git\usr\bin"
        );
    }

    #[test]
    fn a_trailing_separator_does_not_duplicate_a_path_entry() {
        assert_eq!(
            append_missing_entries(r"C:\Program Files\nodejs\", r"c:\program files\nodejs"),
            r"C:\Program Files\nodejs\"
        );
    }

    #[test]
    fn inherited_path_references_can_chain() {
        let env = BTreeMap::from([
            ("systemroot".to_string(), r"C:\Windows".to_string()),
            ("tools".to_string(), r"%SystemRoot%\Tools".to_string()),
        ]);
        assert_eq!(
            expand(r"%TOOLS%\kit", &env, MAX_EXPANSION_DEPTH),
            r"C:\Windows\Tools\kit"
        );
    }

    #[test]
    fn a_self_referential_value_terminates() {
        let env = BTreeMap::from([("loop".to_string(), "%LOOP%".to_string())]);
        assert_eq!(expand("%LOOP%", &env, MAX_EXPANSION_DEPTH), "%LOOP%");
    }

    #[test]
    fn unresolved_references_survive_verbatim() {
        assert_eq!(
            expand(r"%NOPE%\bin", &BTreeMap::new(), MAX_EXPANSION_DEPTH),
            r"%NOPE%\bin"
        );
    }
}
