#[cfg(windows)]
use std::ffi::OsStr;
use std::path::Path;
#[cfg(windows)]
use std::path::PathBuf;

use tty7_proto::v1::{CustomShell, ServerSettings, ShellInfo};

fn bare(label: impl Into<String>, program: impl Into<String>) -> ShellInfo {
    ShellInfo {
        label: Some(label.into()),
        program: Some(program.into()),
        args: Vec::new(),
        is_default: false,
    }
}

pub(crate) fn default_launch(config: &ServerSettings) -> ShellInfo {
    match &config.shell {
        Some(shell) => ShellInfo {
            program: shell.program.clone(),
            args: shell.args.clone(),
            ..Default::default()
        },
        None => ShellInfo {
            program: Some(login_shell()),
            ..Default::default()
        },
    }
}

pub fn inventory(config: &ServerSettings) -> Vec<ShellInfo> {
    inventory_from(
        detect_shells(),
        default_launch(config),
        &config.custom_shells,
    )
}

fn append_custom(shells: &mut Vec<ShellInfo>, custom: &[CustomShell]) {
    for entry in custom {
        let program = entry.program.as_deref().unwrap();
        let mut label = entry.label.as_deref().unwrap().trim().to_string();
        if label.is_empty() {
            label = basename(program);
        }
        while shells
            .iter()
            .any(|shell| shell.label.as_deref() == Some(&label))
        {
            label.push_str(" (Custom)");
        }
        shells.push(ShellInfo {
            label: Some(label),
            program: Some(program.to_string()),
            args: entry.args.clone(),
            is_default: false,
        });
    }
}

pub fn detect_shells() -> Vec<ShellInfo> {
    #[cfg(unix)]
    {
        detect_unix()
    }
    #[cfg(windows)]
    {
        detect_windows()
    }
}

fn inventory_from(
    mut shells: Vec<ShellInfo>,
    launch: ShellInfo,
    custom: &[CustomShell],
) -> Vec<ShellInfo> {
    let detected = shells.len();
    append_custom(&mut shells, custom);
    let program = launch.program.as_deref().unwrap();
    let same_program =
        |entry: &ShellInfo| same_shell_program(entry.program.as_deref().unwrap(), program);
    let selected = shells
        .iter()
        .position(|entry| entry.program == launch.program && entry.args == launch.args)
        .or_else(|| {
            shells
                .iter()
                .position(|entry| entry.args == launch.args && same_program(entry))
        })
        .or_else(|| {
            shells[..detected]
                .iter()
                .position(|entry| entry.args.is_empty() && same_program(entry))
        });
    if let Some(index) = selected {
        shells[index].program = launch.program;
        shells[index].args = launch.args;
        shells[index].is_default = true;
    } else {
        let mut label = basename(program);
        while shells
            .iter()
            .any(|entry| entry.label.as_deref() == Some(&label))
        {
            label.push_str(" (Configured)");
        }
        shells.insert(
            0,
            ShellInfo {
                label: Some(label),
                program: launch.program,
                args: launch.args,
                is_default: true,
            },
        );
    }
    shells
}

/// Compares executable identities without collapsing two explicit installs.
fn same_shell_program(detected: &str, configured: &str) -> bool {
    let detected = detected.trim();
    let configured = configured.trim();
    if detected.is_empty() || configured.is_empty() {
        return false;
    }

    let detected_path = Path::new(detected);
    let configured_path = Path::new(configured);
    if is_bare_program(configured_path) {
        return basename(detected) == basename(configured);
    }
    if is_bare_program(detected_path) {
        return false;
    }

    comparable_program_path(detected_path) == comparable_program_path(configured_path)
}

fn is_bare_program(program: &Path) -> bool {
    program.components().count() <= 1
}

/// Canonicalization folds harmless `.` and `..` differences when the target
/// exists. The textual fallback still gives stable behavior for configured
/// paths that have not been installed yet.
fn comparable_program_path(program: &Path) -> String {
    let resolved = std::fs::canonicalize(program).unwrap_or_else(|_| program.to_path_buf());
    let mut value = resolved.to_string_lossy().into_owned();
    if cfg!(windows) {
        value = value.replace('/', "\\").to_ascii_lowercase();
    }
    value
}

/// The user's login shell, straight from the passwd database.
///
/// `$SHELL` is a snapshot taken when the session logged in, so `chsh` does not
/// move it — a GUI launch inherits whatever was current at login and keeps
/// reporting it until the user logs out. passwd is the live value; `$SHELL` is
/// only the fallback for the rare setup where the lookup fails (a directory
/// service that is down, a uid with no passwd entry).
#[cfg(unix)]
pub use tty7_common::shell::login_shell;

#[cfg(windows)]
pub fn login_shell() -> String {
    windows_default_shell().to_string()
}

fn basename(program: &str) -> String {
    let base = Path::new(program)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| program.to_string());
    if cfg!(windows) {
        let lower = base.to_ascii_lowercase();
        lower.strip_suffix(".exe").unwrap_or(&lower).to_string()
    } else {
        base
    }
}

/// Keeps conventional executable names for POSIX shells while giving Nushell
/// the same product name in the menu on every supported desktop platform.
fn shell_label(name: &str) -> String {
    if name.eq_ignore_ascii_case("nu") {
        "Nushell".to_string()
    } else {
        name.to_string()
    }
}

#[cfg_attr(windows, allow(dead_code))]
fn parse_etc_shells(content: &str) -> Vec<String> {
    content
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(str::to_string)
        .collect()
}

#[cfg_attr(windows, allow(dead_code))]
fn unix_shells_from(
    candidates: impl IntoIterator<Item = String>,
    exists: impl Fn(&str) -> bool,
) -> Vec<ShellInfo> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for path in candidates {
        if !exists(&path) {
            continue;
        }
        let name = basename(&path);
        if seen.insert(name.clone()) {
            out.push(bare(shell_label(&name), path));
        }
    }
    out
}

/// Shell names worth probing along `$PATH`.
///
/// The POSIX-y ones are here as well as the newer shells: `/etc/shells` lists
/// only what the system ships, so on a box with a Homebrew `bash` the entry
/// that wins the name is `/bin/bash` — macOS's 3.2 from 2007, which is old
/// enough that bash-completion 2.x refuses to load. Probing `$PATH` first makes
/// the menu's "bash" the same binary typing `bash` would reach.
#[cfg_attr(windows, allow(dead_code))]
const PATH_PROBED_SHELLS: [&str; 12] = [
    "bash", "zsh", "fish", "nu", "pwsh", "elvish", "xonsh", "sh", "ksh", "dash", "tcsh", "csh",
];

#[cfg_attr(windows, allow(dead_code))]
fn path_shell_candidates(path_var: &str) -> Vec<String> {
    let dirs: Vec<&str> = path_var.split(':').filter(|d| d.starts_with('/')).collect();
    PATH_PROBED_SHELLS
        .iter()
        .flat_map(|name| {
            dirs.iter()
                .map(move |dir| format!("{}/{name}", dir.trim_end_matches('/')))
        })
        .collect()
}

#[cfg(unix)]
fn detect_unix() -> Vec<ShellInfo> {
    let etc = std::fs::read_to_string("/etc/shells").unwrap_or_default();
    let path_var = std::env::var("PATH").unwrap_or_default();
    // Order decides who wins a name, since dedupe keeps the first: the login
    // shell must be reachable, then whatever `$PATH` resolves each name to,
    // and `/etc/shells` last to catch shells installed outside `$PATH`.
    let candidates = std::iter::once(login_shell())
        .chain(path_shell_candidates(&path_var))
        .chain(parse_etc_shells(&etc));
    unix_shells_from(candidates, |p| Path::new(p).is_file())
}

#[cfg(windows)]
pub fn windows_default_shell() -> &'static str {
    use std::sync::OnceLock;
    static DEFAULT: OnceLock<String> = OnceLock::new();
    DEFAULT.get_or_init(|| {
        find_pwsh7()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "powershell.exe".to_string())
    })
}

#[cfg(windows)]
fn find_pwsh7() -> Option<PathBuf> {
    let mut roots = Vec::new();
    for var in ["ProgramFiles", "ProgramFiles(x86)", "ProgramFiles(Arm)"] {
        if let Some(pf) = std::env::var_os(var).filter(|v| !v.is_empty()) {
            let pf = PathBuf::from(pf);
            roots.push(pf.join("PowerShell").join("7"));
            roots.push(pf.join("PowerShell").join("7-preview"));
        }
    }
    if let Some(home) = std::env::home_dir() {
        roots.push(home.join(".dotnet").join("tools"));
        roots.push(home.join("scoop").join("shims"));
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
        roots.push(PathBuf::from(local).join("Microsoft").join("WindowsApps"));
    }
    pick_first_existing(roots.iter().map(|r| r.join("pwsh.exe")))
        .or_else(|| find_in_path("pwsh.exe"))
}

#[cfg(windows)]
fn pick_first_existing(candidates: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
    candidates.into_iter().find(|p| p.is_file())
}

#[cfg(windows)]
fn find_in_path(exe: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    find_in_path_var(exe, &path)
}

/// Finds an exact executable name using Windows' ordered `PATH` directories.
///
/// The caller supplies the `.exe` suffix explicitly so a directory with the
/// same name is never mistaken for a launchable shell. Keeping the path value
/// separate also makes the lookup testable without mutating process-global
/// environment variables while other tests are running.
#[cfg(windows)]
fn find_in_path_var(exe: &str, path: &OsStr) -> Option<PathBuf> {
    std::env::split_paths(path)
        .map(|dir| dir.join(exe))
        .find(|p| p.is_file())
}

#[cfg(windows)]
fn detect_windows() -> Vec<ShellInfo> {
    let mut out = Vec::new();
    let system_root =
        PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into()));

    if let Some(pwsh) = find_pwsh7() {
        out.push(bare("PowerShell 7", pwsh.to_string_lossy().into_owned()));
    }

    // Nushell has no stable Windows installation directory across package
    // managers, so mirror command resolution and offer the first `nu.exe`
    // reachable through the current system PATH.
    if let Some(nu) = find_in_path("nu.exe") {
        out.push(bare("Nushell", nu.to_string_lossy().into_owned()));
    }

    let ps5 = system_root
        .join("System32")
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe");
    if ps5.is_file() {
        out.push(bare(
            "Windows PowerShell",
            ps5.to_string_lossy().into_owned(),
        ));
    }

    let cmd = std::env::var_os("ComSpec")
        .map(PathBuf::from)
        .filter(|p| p.is_file())
        .unwrap_or_else(|| system_root.join("System32").join("cmd.exe"));
    if cmd.is_file() {
        out.push(bare("Command Prompt", cmd.to_string_lossy().into_owned()));
    }

    if let Some(bash) = find_git_bash() {
        out.push(ShellInfo {
            label: Some("Git Bash".into()),
            program: Some(bash.to_string_lossy().into_owned()),
            args: vec!["-i".into(), "-l".into()],
            is_default: false,
        });
    }

    out
}

#[cfg(all(windows, test))]
pub fn git_bash_path() -> Option<PathBuf> {
    find_git_bash()
}

#[cfg(all(windows, test))]
pub fn nushell_path() -> Option<PathBuf> {
    find_in_path("nu.exe")
}

#[cfg(windows)]
fn find_git_bash() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    for var in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(pf) = std::env::var_os(var).filter(|v| !v.is_empty()) {
            candidates.push(PathBuf::from(pf).join("Git").join("bin").join("bash.exe"));
        }
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
        candidates.push(
            PathBuf::from(local)
                .join("Programs")
                .join("Git")
                .join("bin")
                .join("bash.exe"),
        );
    }
    pick_first_existing(candidates)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_etc_shells_skips_comments_and_blanks() {
        let content = "# /etc/shells\n\n/bin/sh\n/bin/bash\n  /bin/zsh  \n# trailing\n";
        assert_eq!(
            parse_etc_shells(content),
            vec!["/bin/sh", "/bin/bash", "/bin/zsh"]
        );
    }

    #[test]
    fn unix_shells_dedupe_by_basename_keeping_first() {
        let candidates = [
            "/opt/homebrew/bin/zsh",
            "/bin/zsh",
            "/bin/bash",
            "/usr/local/bin/fish",
        ]
        .map(String::from);
        let exists = |p: &str| p != "/usr/local/bin/fish";
        let got = unix_shells_from(candidates, exists);
        assert_eq!(
            got,
            vec![
                bare("zsh", "/opt/homebrew/bin/zsh"),
                bare("bash", "/bin/bash"),
            ]
        );
    }

    #[test]
    fn path_shell_candidates_expand_dirs_in_order_skipping_relative() {
        let cands = path_shell_candidates("/opt/homebrew/bin:relative:.:/usr/bin/:");
        // Each name walks $PATH in order, so the earlier dir gets first refusal.
        let first = PATH_PROBED_SHELLS[0];
        assert_eq!(cands[0], format!("/opt/homebrew/bin/{first}"));
        assert_eq!(cands[1], format!("/usr/bin/{first}"));
        assert!(cands.contains(&"/opt/homebrew/bin/nu".to_string()));
        assert!(cands.iter().all(|c| c.starts_with('/')));
        assert_eq!(cands.len(), PATH_PROBED_SHELLS.len() * 2);
    }

    #[test]
    fn nushell_is_probed_from_every_unix_path_directory() {
        let candidates = path_shell_candidates("/opt/homebrew/bin:/home/user/.local/bin");
        let nushell: Vec<_> = candidates
            .iter()
            .filter(|candidate| candidate.ends_with("/nu"))
            .map(String::as_str)
            .collect();

        assert_eq!(
            nushell,
            ["/opt/homebrew/bin/nu", "/home/user/.local/bin/nu"]
        );

        let detected = unix_shells_from(candidates, |candidate| {
            candidate == "/home/user/.local/bin/nu"
        });
        assert_eq!(detected, [bare("Nushell", "/home/user/.local/bin/nu")]);
    }

    #[test]
    fn etc_shells_still_contributes_what_path_does_not_reach() {
        let etc = ["/bin/zsh".to_string(), "/opt/weird/ksh".to_string()];
        let candidates = path_shell_candidates("/opt/homebrew/bin:/usr/bin")
            .into_iter()
            .chain(etc);
        let exists = |p: &str| {
            matches!(
                p,
                "/bin/zsh" | "/usr/bin/zsh" | "/opt/homebrew/bin/fish" | "/opt/weird/ksh"
            )
        };
        let got = unix_shells_from(candidates, exists);
        assert_eq!(
            got,
            vec![
                // $PATH resolves zsh to /usr/bin/zsh, so /bin/zsh loses the name
                bare("zsh", "/usr/bin/zsh"),
                bare("fish", "/opt/homebrew/bin/fish"),
                // never on $PATH, so only /etc/shells knows about it
                bare("ksh", "/opt/weird/ksh"),
            ]
        );
    }

    /// The bug: `/etc/shells` lists `/bin/bash` (macOS 3.2) before a Homebrew
    /// `bash`, so dedupe-by-name handed the menu entry to the 2007 build.
    #[test]
    fn a_path_shell_beats_the_same_name_in_etc_shells() {
        let etc = [
            "/bin/bash".to_string(),
            "/opt/homebrew/bin/bash".to_string(),
        ];
        let candidates = path_shell_candidates("/opt/homebrew/bin:/usr/bin")
            .into_iter()
            .chain(etc.iter().cloned());
        let exists = |p: &str| matches!(p, "/bin/bash" | "/opt/homebrew/bin/bash");
        let got = unix_shells_from(candidates, exists);
        assert_eq!(got, vec![bare("bash", "/opt/homebrew/bin/bash")]);

        // …and with the old ordering the stale one would have won.
        let old_order = etc
            .into_iter()
            .chain(path_shell_candidates("/opt/homebrew/bin"));
        assert_eq!(
            unix_shells_from(old_order, exists),
            vec![bare("bash", "/bin/bash")]
        );
    }

    #[test]
    fn the_login_shell_outranks_path_for_its_own_name() {
        // A login shell that $PATH would otherwise resolve elsewhere still has
        // to be the entry the menu offers.
        let candidates =
            std::iter::once("/opt/custom/bin/zsh".to_string()).chain(path_shell_candidates("/bin"));
        let exists = |p: &str| matches!(p, "/opt/custom/bin/zsh" | "/bin/zsh" | "/bin/bash");
        let got = unix_shells_from(candidates, exists);
        assert_eq!(got[0], bare("zsh", "/opt/custom/bin/zsh"));
        assert!(
            !got.iter()
                .any(|s| s.program.as_deref().unwrap() == "/bin/zsh")
        );
    }

    #[test]
    fn basename_reduces_paths_to_shell_names() {
        assert_eq!(basename("/usr/local/bin/fish"), "fish");
        assert_eq!(basename("zsh"), "zsh");
        #[cfg(windows)]
        {
            assert_eq!(basename(r"C:\Program Files\PowerShell\7\pwsh.exe"), "pwsh");
            assert_eq!(basename("CMD.EXE"), "cmd");
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_path_probe_finds_the_first_nushell_file() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let directory_named_like_nu = first.path().join("nu.exe");
        std::fs::create_dir(&directory_named_like_nu).unwrap();
        let expected = second.path().join("nu.exe");
        std::fs::write(&expected, b"test executable placeholder").unwrap();

        let path = std::env::join_paths([first.path(), second.path()]).unwrap();
        assert_eq!(find_in_path_var("nu.exe", &path), Some(expected));
    }

    fn launch(program: &str, args: &[&str]) -> ShellInfo {
        ShellInfo {
            program: Some(program.to_owned()),
            args: args.iter().map(|arg| arg.to_string()).collect(),
            ..Default::default()
        }
    }

    fn selected(shells: &[ShellInfo]) -> &ShellInfo {
        let mut defaults = shells.iter().filter(|shell| shell.is_default);
        let entry = defaults.next().expect("default shell");
        assert!(defaults.next().is_none(), "more than one default shell");
        entry
    }

    #[test]
    fn a_unique_configured_shell_is_added_first_with_its_args() {
        let detected = vec![bare("System Shell", "system-shell")];
        let inventory = inventory_from(
            detected,
            launch("custom-shell", &["--login", "--verbose"]),
            &[],
        );

        assert_eq!(selected(&inventory).label.as_deref(), Some("custom-shell"));
        assert_eq!(inventory.len(), 2);
        assert_eq!(inventory[0].label.as_deref().unwrap(), "custom-shell");
        assert_eq!(inventory[0].program.as_deref().unwrap(), "custom-shell");
        assert_eq!(inventory[0].args, ["--login", "--verbose"]);
    }

    #[test]
    fn a_bare_configured_name_reuses_the_detected_friendly_entry() {
        let detected_program = if cfg!(windows) {
            r"C:\Tools\Nushell\nu.exe"
        } else {
            "/opt/nushell/bin/nu"
        };
        let inventory = inventory_from(
            vec![bare("Nushell", detected_program)],
            launch("nu", &["--login"]),
            &[],
        );

        assert_eq!(inventory.len(), 1, "the same shell was duplicated");
        assert_eq!(selected(&inventory).label.as_deref(), Some("Nushell"));
        assert_eq!(inventory[0].program.as_deref().unwrap(), "nu");
        assert_eq!(inventory[0].args, ["--login"]);
    }

    #[test]
    fn a_bare_configured_command_keeps_path_resolution_after_deduplication() {
        let inventory = inventory_from(vec![bare("bash", "/bin/bash")], launch("bash", &[]), &[]);

        assert_eq!(inventory.len(), 1);
        assert_eq!(inventory[0].program.as_deref().unwrap(), "bash");
        assert_eq!(selected(&inventory).label.as_deref(), Some("bash"));
    }

    #[test]
    fn explicit_same_named_shells_at_different_paths_stay_distinct() {
        let first = if cfg!(windows) {
            r"C:\Shells\first\custom.exe"
        } else {
            "/opt/shells/first/custom"
        };
        let second = if cfg!(windows) {
            r"D:\Shells\second\custom.exe"
        } else {
            "/opt/shells/second/custom"
        };
        let inventory = inventory_from(vec![bare("custom", first)], launch(second, &[]), &[]);

        assert_eq!(inventory.len(), 2);
        assert_eq!(inventory[0].program.as_deref().unwrap(), second);
        assert_eq!(
            inventory[0].label.as_deref().unwrap(),
            "custom (Configured)"
        );
        assert_eq!(inventory[1].label.as_deref().unwrap(), "custom");
        assert_eq!(
            selected(&inventory).label.as_deref().unwrap(),
            "custom (Configured)"
        );
    }

    #[test]
    fn an_explicit_configured_path_does_not_collapse_a_bare_detected_name() {
        let configured = if cfg!(windows) {
            r"C:\Shells\custom.exe"
        } else {
            "/opt/shells/custom"
        };
        let detected = if cfg!(windows) {
            "custom.exe"
        } else {
            "custom"
        };
        let inventory =
            inventory_from(vec![bare("custom", detected)], launch(configured, &[]), &[]);

        assert_eq!(inventory.len(), 2);
        assert_eq!(inventory[0].program.as_deref().unwrap(), configured);
    }

    #[test]
    fn detected_label_names_the_unconfigured_platform_default() {
        let program = if cfg!(windows) {
            r"C:\Program Files\PowerShell\7\pwsh.exe"
        } else {
            "/opt/homebrew/bin/zsh"
        };
        let label = if cfg!(windows) { "PowerShell 7" } else { "zsh" };
        let inventory = inventory_from(vec![bare(label, program)], launch(program, &[]), &[]);
        assert_eq!(selected(&inventory).label.as_deref(), Some(label));
        assert_eq!(inventory.len(), 1);
    }

    fn custom(label: &str, program: &str, args: &[&str]) -> CustomShell {
        CustomShell {
            label: Some(label.to_string()),
            program: Some(program.to_string()),
            args: args.iter().map(|a| a.to_string()).collect(),
        }
    }

    fn menu(shells: &[&str]) -> Vec<ShellInfo> {
        inventory_from(
            shells.iter().map(|s| bare(*s, *s)).collect(),
            launch(shells[0], &[]),
            &[],
        )
    }

    #[test]
    fn a_custom_entry_joins_the_menu_with_its_arguments_intact() {
        let mut inventory = menu(&["zsh"]);
        append_custom(&mut inventory, &[custom("Bash (login)", "bash", &["-l"])]);

        let added = inventory.last().expect("the entry");
        assert_eq!(added.label.as_deref().unwrap(), "Bash (login)");
        assert_eq!(added.program.as_deref().unwrap(), "bash");
        assert_eq!(added.args, vec!["-l".to_string()]);
        assert_eq!(
            selected(&inventory).label.as_deref().unwrap(),
            "zsh",
            "an extra entry does not change what a new tab opens with"
        );
    }

    #[test]
    fn a_custom_entry_with_no_label_is_named_after_what_it_runs() {
        let mut inventory = menu(&["zsh"]);
        append_custom(&mut inventory, &[custom("  ", "/opt/homebrew/bin/nu", &[])]);

        assert_eq!(
            inventory
                .last()
                .expect("the entry")
                .label
                .as_deref()
                .unwrap(),
            "nu"
        );
    }

    #[test]
    fn a_custom_entry_cannot_take_another_rows_name() {
        let mut inventory = menu(&["zsh", "bash"]);
        append_custom(&mut inventory, &[custom("zsh", "/usr/local/bin/zsh", &[])]);

        assert_eq!(
            inventory
                .last()
                .expect("the entry")
                .label
                .as_deref()
                .unwrap(),
            "zsh (Custom)"
        );
        assert_eq!(selected(&inventory).label.as_deref(), Some("zsh"));
    }

    #[test]
    fn custom_entries_that_all_want_the_same_name_still_get_one_each() {
        let mut inventory = menu(&["zsh"]);
        append_custom(
            &mut inventory,
            &[
                custom("zsh", "/a", &[]),
                custom("zsh", "/b", &[]),
                custom("zsh (Custom)", "/c", &[]),
            ],
        );

        // Two rows with the same name launching different programs is the one
        // outcome the menu cannot present: `conformance` fails a host whose
        // inventory names a label twice, and the user cannot tell the rows
        // apart to pick between them.
        let labels: Vec<_> = inventory.iter().map(|s| &s.label).collect();
        let unique: std::collections::HashSet<_> = labels.iter().collect();
        assert_eq!(labels.len(), unique.len(), "{labels:?}");
    }

    #[test]
    fn an_undetected_default_has_its_own_launch_entry() {
        let inventory = inventory_from(Vec::new(), launch("/bin/ksh", &[]), &[]);
        let selected = selected(&inventory);
        assert_eq!(selected.program.as_deref(), Some("/bin/ksh"));
        assert!(selected.args.is_empty());
    }

    #[test]
    fn the_default_preset_matches_its_arguments() {
        let inventory = inventory_from(
            vec![bare("bash", "bash")],
            launch("bash", &["-l"]),
            &[
                custom("Bash (interactive)", "bash", &["-i"]),
                custom("Bash (login)", "bash", &["-l"]),
            ],
        );
        assert_eq!(inventory.len(), 3);
        assert_eq!(selected(&inventory).label.as_deref(), Some("Bash (login)"));
    }

    #[test]
    fn no_custom_entries_leaves_the_menu_exactly_as_it_was() {
        let before = menu(&["zsh", "bash"]);
        let mut after = before.clone();
        append_custom(&mut after, &[]);

        assert_eq!(before, after);
    }
}
