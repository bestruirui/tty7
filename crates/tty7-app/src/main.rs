#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

extern crate gpui_kit as gpui;

mod core;
mod terminal;
mod ui;

use crate::core::config::Config;
use crate::ui::assets::Assets;
use crate::ui::keymap;
use gpui::*;

fn register_bundled_fonts(cx: &mut App) {
    use std::borrow::Cow;
    let fonts = vec![
        Cow::Borrowed(include_bytes!("../../../assets/fonts/hack/Hack-Regular.ttf").as_slice()),
        Cow::Borrowed(include_bytes!("../../../assets/fonts/hack/Hack-Bold.ttf").as_slice()),
        Cow::Borrowed(include_bytes!("../../../assets/fonts/hack/Hack-Italic.ttf").as_slice()),
        Cow::Borrowed(include_bytes!("../../../assets/fonts/hack/Hack-BoldItalic.ttf").as_slice()),
    ];
    if let Err(e) = cx.text_system().add_fonts(fonts) {
        log::warn!("failed to register bundled Hack fonts: {e}");
    }
}

fn install_config(config: Config, cx: &mut App) {
    use crate::core::session::{SavedWindow, WorkspaceStore};

    let initial = serde_json::to_value(&config).unwrap();
    cx.set_global(config);
    cx.on_app_quit(move |cx| {
        let views = WorkspaceStore::all(cx);
        let mut config = cx.global::<Config>().clone();
        let mut windows: Vec<_> = views.open_views().collect();
        windows.sort_by_key(|view| Some(view.id) == views.active);
        config.windows = windows
            .into_iter()
            .map(|view| SavedWindow {
                workspace: view.host.as_ref().map_or(view.id, |host| host.workspace),
                connection: view.host.as_ref().map(|host| host.target.clone()),
                bounds: view.window.filter(|_| config.remember_window_size),
            })
            .collect();
        if !config.remember_window_size {
            config.default_window = None;
        }
        if serde_json::to_value(&config).unwrap() != initial {
            config.save();
        }
        async {}
    })
    .detach();
}

fn notify_config_load_failed(cx: &mut App, outcome: crate::core::config::LoadOutcome) {
    use crate::core::config::LoadOutcome;
    use crate::ui::i18n::L10nKey;
    use gpui::component::WindowExt as _;

    // Only an unparseable file leaves a copy behind; an unreadable one had
    // nothing to copy, so it must not send the user after a `.corrupt` file
    // that was never written.
    let key = match outcome {
        LoadOutcome::Unreadable => L10nKey::ConfigUnreadableStartup,
        _ => L10nKey::ConfigQuarantinedStartup,
    };
    let Some(workspace) = crate::ui::windows::WindowRegistry::most_recent(cx) else {
        return;
    };
    let Some(handle) = crate::ui::windows::WindowRegistry::window_for(cx, workspace) else {
        return;
    };
    let _ = handle.update(cx, |_, window, cx| {
        window.push_notification(crate::ui::i18n::t(key), cx);
    });
}

fn strip_os_arg_prefix(arg: &std::ffi::OsStr, prefix: &str) -> Option<std::ffi::OsString> {
    let suffix = arg.as_encoded_bytes().strip_prefix(prefix.as_bytes())?;
    // SAFETY: `prefix` is ASCII and is removed only from the beginning of an
    // existing platform-encoded OsStr. ASCII bytes are self-synchronizing in
    // Windows WTF-8 and Unix byte strings, so the suffix keeps valid encoding.
    Some(unsafe { std::ffi::OsString::from_encoded_bytes_unchecked(suffix.to_vec()) })
}

fn open_path_from(
    mut args: impl Iterator<Item = std::ffi::OsString>,
) -> Option<std::path::PathBuf> {
    while let Some(arg) = args.next() {
        if let Some(path) = strip_os_arg_prefix(&arg, "--open-path=") {
            return Some(path.into());
        }
        if arg == std::ffi::OsStr::new("--open-path") {
            return args.next().map(Into::into);
        }
    }
    None
}

#[cfg(unix)]
fn merge_paths(primary: &str, secondary: &str) -> String {
    let mut seen = std::collections::HashSet::new();
    primary
        .split(':')
        .chain(secondary.split(':'))
        .filter(|p| !p.is_empty() && seen.insert(*p))
        .collect::<Vec<_>>()
        .join(":")
}

/// Brackets the PATH in the probe's output. An interactive rc prints what it
/// likes — a greeting above, an exit hook below — so neither the whole output
/// nor any one line of it can be trusted to be the PATH.
#[cfg(unix)]
const PATH_MARKER: &str = "__TTY7_PATH__";

/// How long startup waits on the user's rc files before giving up on them.
#[cfg(unix)]
const PATH_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// The PATH between the first pair of markers, or `None` until both are in.
#[cfg(unix)]
fn path_from_shell_output(out: &[u8]) -> Option<String> {
    let out = String::from_utf8_lossy(out);
    let (_, rest) = out.split_once(PATH_MARKER)?;
    let (path, _) = rest.split_once(PATH_MARKER)?;
    Some(path.trim().to_string())
}

/// Runs the probe and returns the PATH as soon as the closing marker arrives,
/// without waiting for EOF: an rc that backgrounds a daemon hands it our
/// stdout, and the pipe then never closes. Past the timeout the shell is
/// killed and startup goes on with the PATH it has.
#[cfg(unix)]
fn read_path_from_shell(shell: &str, args: &[&str]) -> Option<String> {
    use std::io::Read;
    use std::process::{Command, Stdio};

    let mut child = match Command::new(shell)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(e) => {
            log::warn!("failed to spawn login shell {shell} for PATH: {e}");
            return None;
        }
    };
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match stdout.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
            }
            if let Some(path) = path_from_shell_output(&out) {
                let _ = tx.send(Some(path));
                return;
            }
        }
        let _ = tx.send(None);
    });
    let path = match rx.recv_timeout(PATH_PROBE_TIMEOUT) {
        Ok(path) => path,
        Err(_) => {
            log::warn!(
                "login shell {shell} did not report PATH within {PATH_PROBE_TIMEOUT:?}; \
                 continuing without it"
            );
            let _ = child.kill();
            None
        }
    };
    if path.is_none() {
        let _ = child.kill();
    }
    // Reap off the startup path: after the marker the shell may still be
    // running exit hooks, and none of them is worth a delay here.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    path
}

#[cfg(unix)]
fn enrich_path_from_login_shell() {
    let shell = tty7_common::shell::login_shell();
    let fish = std::path::Path::new(&shell).file_name() == Some("fish".as_ref());
    let cmd = if fish {
        format!("printf '{PATH_MARKER}%s{PATH_MARKER}' (string join ':' $PATH)")
    } else {
        format!("printf '{PATH_MARKER}%s{PATH_MARKER}' \"$PATH\"")
    };
    // A pane gets an interactive shell, and for zsh/bash that is the only one
    // that reads `.zshrc` / `.bashrc` — where most people put their PATH. A
    // login shell alone reads `.zprofile` / `.bash_profile` and quietly hands
    // back the GUI's own bare PATH, so half the tools on `PATH` in a terminal
    // do not exist as far as this app is concerned. fish reads its config in
    // every mode; `-i` without a tty only makes it complain on stderr.
    let args: Vec<&str> = if fish {
        vec!["-l", "-c", &cmd]
    } else {
        vec!["-i", "-l", "-c", &cmd]
    };
    let Some(login_path) = read_path_from_shell(&shell, &args) else {
        return;
    };
    if login_path.is_empty() {
        return;
    }
    let merged = merge_paths(&login_path, &std::env::var("PATH").unwrap_or_default());
    unsafe { std::env::set_var("PATH", merged) };
}

#[cfg(target_os = "macos")]
fn set_dock_icon_for_bare_binary() {
    use objc2::{AnyThread, MainThreadMarker};
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::NSData;

    let bundled = std::env::current_exe().is_ok_and(|p| {
        p.components()
            .any(|c| c.as_os_str().to_string_lossy().ends_with(".app"))
    });
    if bundled {
        return;
    }
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    static ICON_PNG: &[u8] = include_bytes!("../../../assets/app-icon.png");
    let data = NSData::with_bytes(ICON_PNG);
    if let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) {
        unsafe {
            NSApplication::sharedApplication(mtm).setApplicationIconImage(Some(&image));
        }
    }
}

/// Delivers Finder document opens and LaunchServices URL opens after gpui has
/// created the application. The native callback queues requests; UI state is
/// then changed on gpui's application loop.
fn handle_external_opens(urls: Vec<String>, cx: &mut App) {
    use crate::core::default_terminal::{ExternalOpen, parse_open_url};

    for raw in urls {
        let request = match parse_open_url(&raw) {
            Ok(request) => request,
            Err(error) => {
                log::warn!("ignored external open request {raw:?}: {error}");
                continue;
            }
        };
        match request {
            ExternalOpen::Folder(path) => crate::ui::windows::open_external(cx, Some(path)),
            ExternalOpen::Runnable(path) => {
                let Some(parent) = path.parent().map(std::path::Path::to_path_buf) else {
                    log::warn!(
                        "ignored runnable without a parent directory: {}",
                        path.display()
                    );
                    continue;
                };
                let command =
                    tty7_common::shell_quote::quote_for_shell(&path.to_string_lossy(), None);
                crate::ui::windows::run_local_command(cx, parent, command);
            }
            ExternalOpen::ManPage { section, page } => {
                let mut command = String::from("man");
                for argument in section.iter().chain(std::iter::once(&page)) {
                    command.push(' ');
                    command.push_str(&tty7_common::shell_quote::quote_for_shell(argument, None));
                }
                crate::ui::windows::run_local_command(cx, std::env::temp_dir(), command);
            }
        }
    }
}

fn main() {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let directory = tty7_common::paths::prepare_config_dir().unwrap_or_else(|error| {
        eprintln!("tty7: could not prepare configuration directory: {error}");
        std::process::exit(1);
    });
    tty7_common::crash::install("gui");
    tty7_common::logfile::install("gui");

    let toast_activated = cfg!(target_os = "windows")
        && args
            .iter()
            .any(|arg| arg == std::ffi::OsStr::new("--toast-activated"));
    let relaunch_after_update = args.iter().any(|arg| arg == "--relaunch-after-update");
    let open_path = open_path_from(
        args.into_iter()
            .filter(|arg| arg != "--relaunch-after-update"),
    );
    let requests = match crate::core::launch::gui_instance(
        &directory,
        open_path.as_deref(),
        relaunch_after_update,
    ) {
        Ok(Some(requests)) => requests,
        Ok(None) => return,
        Err(error) => {
            log::error!("failed to register GUI instance: {error}");
            std::process::exit(1);
        }
    };

    // After the forward: a launch that only hands a path to the running
    // window has no use for the PATH, and running the user's rc costs time.
    #[cfg(unix)]
    enrich_path_from_login_shell();

    // A package the user asked to have applied at the next launch. Deliberately
    // here: after the forward above, so a second launch that is really a
    // request to an existing window never replaces the bundle out from under
    // it, and before everything below, so there is no daemon to strand and no
    // window to flash. On success the replacement is launched and this process
    // exits; on failure startup continues with the error recorded.
    if !toast_activated && crate::core::update::apply_pending_at_launch() {
        return;
    }
    let (config, config_outcome) = crate::core::config::Config::load_with_outcome();
    let gui_language = config.gui_language.clone();

    // After the PATH enrichment above, which is what makes the candidate scan
    // see the user's real PATH rather than the stub a Finder launch inherits —
    // and before the daemon below, which forks every pane and so must already
    // carry the CLI's directory in its environment.
    crate::core::cli_install::install(config.install_cli_on_path);

    // Register notification delivery and click activation for this executable.
    #[cfg(target_os = "windows")]
    crate::core::notifications::init();

    let local_host = crate::core::server::runtime()
        .block_on(async {
            let Some((client, info)) = crate::core::launch::ensure_running().await? else {
                return Ok(None);
            };
            let host = crate::core::server::Host::subscribe(
                crate::core::server::HostId::LOCAL,
                client,
                info,
            )
            .await?;
            Ok::<_, anyhow::Error>(Some(host))
        })
        .unwrap_or_else(|error| {
            log::error!("failed to connect to local server: {error}");
            None
        });

    // `Application`, not the in-loop `App`, owns the native delegate. Register
    // before `run` so macOS can deliver Finder and URL events from launch.
    let (external_open_tx, external_open_rx) = smol::channel::unbounded();
    let application = gpui::platform::application()
        .with_assets(Assets)
        // The window-close path decides whether this process survives: with
        // the tray icon on, closing the last window retires to the tray, and
        // without it the close handler quits explicitly. The platform default
        // would quit on the last window unconditionally, which is exactly the
        // orphaned-daemon trap the tray is meant to prevent.
        .with_quit_mode(QuitMode::Explicit);
    application.on_open_urls(move |urls| {
        let _ = external_open_tx.try_send(urls);
    });
    // macOS relaunching an app that is already running — the Dock icon, a
    // double-click on the bundle, `open -a tty7` — only reaches this process
    // as `applicationShouldHandleReopen:`, and gpui's delegate does nothing
    // with it unless a handler is registered. That is the one entrance a
    // tray-resident tty7 has: with `show_tray_icon` on, closing the last
    // window keeps the process and its Dock icon alive with nothing on
    // screen, and without this the icon's click was a no-op (the only ways
    // back in were ⌘N, the tray's "Show tty7", or quitting and relaunching).
    // Like `on_open_urls`, the hook lives on `Application`, so it cannot go
    // beside the other app-level handlers in `keymap::init`; and like that
    // path it defers to the loop rather than opening windows on AppKit's
    // delegate stack, which is also how Zed's own reopen handler runs.
    application.on_reopen(|cx| {
        cx.spawn(async move |cx| {
            let _ = cx.update(crate::ui::windows::reopen);
        })
        .detach();
    });
    crate::core::remote::route::close_all();
    application.run(move |cx| {
        // gpui invokes this callback without an `App` context. Bridge it
        // back onto the application loop instead of touching UI state on
        // AppKit's delegate call stack.
        cx.spawn(async move |cx| {
            while let Ok(urls) = external_open_rx.recv().await {
                let _ = cx.update(|cx| handle_external_opens(urls, cx));
            }
        })
        .detach();
        gpui::init(cx);
        register_bundled_fonts(cx);
        cx.set_prompt_builder(crate::ui::prompt::build);
        cx.activate(true);
        #[cfg(target_os = "macos")]
        set_dock_icon_for_bare_binary();
        #[cfg(target_os = "macos")]
        crate::core::notifications::init();
        crate::ui::i18n::set_locale(&gui_language);
        #[cfg(windows)]
        if !config_outcome.failed() {
            let result = if config.explorer_context_menu {
                crate::core::explorer_context_menu::register()
            } else {
                crate::core::explorer_context_menu::unregister()
            };
            if let Err(error) = result {
                log::warn!("could not update the Explorer context menu: {error}");
            }
        }
        // The load above is reused rather than re-read: reading the same
        // file twice at launch would report the same failure twice.
        install_config(config, cx);
        crate::ui::theme::refresh_system_appearance(cx);
        crate::core::session::WorkspaceStore::init(cx);
        crate::ui::windows::WindowRegistry::init(cx);
        crate::ui::presets::load_registry(cx);
        crate::ui::theme::apply_theme(None, cx);
        crate::ui::theme::apply_cursor_hide_mode(cx);
        crate::core::update::spawn_check(cx);
        keymap::init(cx);
        if let Some(host) = local_host {
            crate::ui::host_registry::HostRegistry::insert(cx, host);
        }
        crate::ui::local_link::LocalLink::install(cx);
        crate::ui::tray::init(cx);
        cx.spawn(async move |cx| {
            while let Ok(path) = requests.recv().await {
                cx.update(|cx| crate::ui::windows::open_external(cx, path));
            }
        })
        .detach();

        let views = crate::core::session::WorkspaceStore::all(cx);
        let local = crate::ui::machine_mirror::MachineMirrors::machine(
            cx,
            crate::core::server::HostId::LOCAL,
        );
        let mut windows: Vec<_> = views
            .open_views()
            .filter(|view| {
                view.is_remote()
                    || local.as_ref().is_none_or(|state| {
                        state
                            .workspaces
                            .iter()
                            .any(|ws| ws.id.as_deref() == Some(&view.id.to_string()))
                    })
            })
            .map(|view| (view.id, view.is_remote()))
            .collect();
        let target = windows
            .iter()
            .rposition(|(_, remote)| open_path.is_none() || !remote)
            .map(|index| windows.remove(index).0);
        for (id, _) in windows {
            crate::ui::windows::open_at(cx, Some(id), None);
        }
        crate::ui::windows::open_at_ready(cx, target, open_path, move |_, cx| {
            if config_outcome.failed() {
                notify_config_load_failed(cx, config_outcome);
            }
        });
    });
    crate::core::remote::route::close_all();
}

#[cfg(all(test, unix))]
mod tests {
    use super::{merge_paths, path_from_shell_output};

    #[test]
    fn path_from_shell_output_reads_between_the_markers() {
        // The shape `zsh -i` actually prints: an rc that greets the user, the
        // `can't change option: zle` chatter `-i` earns without a tty, and an
        // exit hook that prints after the PATH.
        assert_eq!(
            path_from_shell_output(
                b"hello\n(eval):1: can't change option: zle\n\
                  __TTY7_PATH__/opt/bin:/usr/bin__TTY7_PATH__bye\n"
            )
            .as_deref(),
            Some("/opt/bin:/usr/bin")
        );
        assert_eq!(
            path_from_shell_output(b"hello\n__TTY7_PATH__/opt/bin"),
            None
        );
        assert_eq!(path_from_shell_output(b"/opt/bin:/usr/bin\n"), None);
    }

    #[test]
    fn merge_paths_prefers_primary_dedupes_and_drops_empties() {
        assert_eq!(
            merge_paths("/opt/homebrew/bin:/usr/bin", "/usr/bin:/bin:"),
            "/opt/homebrew/bin:/usr/bin:/bin"
        );
        assert_eq!(
            merge_paths(
                "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin",
                "/usr/bin:/bin"
            ),
            "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin"
        );
        assert_eq!(merge_paths("", "/usr/bin"), "/usr/bin");
    }
}

#[cfg(test)]
mod argument_tests {
    use super::open_path_from;
    use std::ffi::OsString;
    use std::path::PathBuf;

    #[test]
    fn open_path_accepts_separate_and_equals_forms() {
        let separate = open_path_from(["--open-path", "/work"].into_iter().map(OsString::from));
        assert_eq!(separate, Some(PathBuf::from("/work")));

        let equals = open_path_from([OsString::from("--open-path=C:\\work")].into_iter());
        assert_eq!(equals, Some(PathBuf::from("C:\\work")));
    }

    #[cfg(windows)]
    #[test]
    fn open_path_preserves_unpaired_utf16_from_windows_arguments() {
        use std::os::windows::ffi::OsStringExt as _;

        let native_path =
            OsString::from_wide(&[b'C' as u16, b':' as u16, b'\\' as u16, 0xD800, b'x' as u16]);
        let parsed =
            open_path_from([OsString::from("--open-path"), native_path.clone()].into_iter());
        assert_eq!(parsed, Some(PathBuf::from(native_path.clone())));

        let mut equals_arg = OsString::from("--open-path=");
        equals_arg.push(&native_path);
        assert_eq!(
            open_path_from([equals_arg].into_iter()),
            Some(PathBuf::from(native_path))
        );
    }
}
