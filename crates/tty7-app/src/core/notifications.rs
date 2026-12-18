use crate::core::server::HostId;
use tty7_client::notifications::Templates;
use tty7_client::v1::PaneNotification;
use uuid::Uuid;

#[cfg(target_os = "windows")]
const AUMID: &str = "com.github.tty7";

#[cfg(any(target_os = "windows", target_os = "macos"))]
pub(crate) fn init() {
    #[cfg(target_os = "windows")]
    {
        if let Err(error) = register_windows_notifications() {
            log::warn!("Windows notification registration failed: {error}");
        }
        crate::core::toast_activator::start();
    }
    #[cfg(target_os = "macos")]
    macos_notify::install_delegate();
}

#[cfg(target_os = "windows")]
fn register_windows_notifications() -> std::io::Result<()> {
    use std::ffi::OsStr;

    use crate::core::toast_activator::TOAST_ACTIVATOR_CLSID;

    let clsid = format!(
        "{{{}}}",
        uuid::Uuid::from_u128(TOAST_ACTIVATOR_CLSID.to_u128())
    );
    let exe = std::env::current_exe()?;
    let mut command = std::ffi::OsString::from("\"");
    command.push(exe);
    command.push("\" --toast-activated");
    write_string(
        &format!(r"Software\Classes\CLSID\{clsid}\LocalServer32"),
        None,
        &command,
    )?;
    // Direct registration also supports portable executables without a shortcut.
    // https://github.com/CommunityToolkit/WindowsCommunityToolkit/blob/main/Microsoft.Toolkit.Uwp.Notifications/Toasts/Compat/ToastNotificationManagerCompat.cs
    let key = format!(r"Software\Classes\AppUserModelId\{AUMID}");
    write_string(&key, Some("DisplayName"), OsStr::new("tty7"))?;
    if let Some(path) = icon_path(None) {
        write_string(&key, Some("IconUri"), path.as_os_str())?;
    }
    write_string(&key, Some("CustomActivator"), OsStr::new(&clsid))
}

#[cfg(target_os = "windows")]
fn write_string(subkey: &str, name: Option<&str>, value: &std::ffi::OsStr) -> std::io::Result<()> {
    use tty7_common::winstr::wide_z;
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, REG_SZ, RegSetKeyValueW};

    let subkey = wide_z(subkey);
    let name = name.map(wide_z);
    let value = wide_z(value);
    let bytes = u32::try_from(value.len() * 2)
        .map_err(|_| std::io::Error::other("notification registration value is too long"))?;
    // SAFETY: the buffers are NUL-terminated UTF-16 and remain live for the call.
    let code = unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            name.as_ref().map_or(std::ptr::null(), |name| name.as_ptr()),
            REG_SZ,
            value.as_ptr().cast(),
            bytes,
        )
    };
    if code == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(std::io::Error::from_raw_os_error(code as i32))
    }
}

fn icon_path(app: Option<&str>) -> Option<std::path::PathBuf> {
    use crate::ui::assets::{program_icon_path, rasterize_program_svg};
    let dir = tty7_common::paths::config_path("notification-icons")?;
    let icon = app.map(program_icon_path);
    let name = match icon.as_ref() {
        Some(path) => std::path::Path::new(path.as_ref()).file_stem()?.to_str()?,
        None => "tty7",
    };
    let path = dir.join(format!("{name}.png"));
    if !path.is_file() {
        std::fs::create_dir_all(&dir).ok()?;
        if let Some(icon_path) = icon {
            let icon = rasterize_program_svg(&icon_path, 128, 0x787880)?;
            std::fs::write(&path, icon.encode_png().ok()?).ok()?;
        } else {
            std::fs::write(&path, include_bytes!("../../../../assets/logo@256.png")).ok()?;
        }
    }
    Some(path)
}

pub(crate) fn deliver(host: HostId, event: PaneNotification, cx: &mut gpui::App) {
    use crate::core::config::{Config, NotifyMode};
    use crate::ui::i18n::{L10nKey, t};
    use crate::ui::windows::WindowRegistry;
    use tty7_client::v1::pane_notification::Content;

    let cfg = cx.global::<Config>();
    let mode = match &event.content {
        Some(Content::Command(_)) => cfg.notify_on_command_finish,
        Some(Content::Program(_) | Content::Terminal(_)) => cfg.notify_on_program,
        None => return,
    };
    let Ok(pane_id) = event.pane_id.parse::<Uuid>() else {
        return;
    };
    if mode == NotifyMode::Never
        || (mode == NotifyMode::Unfocused
            && WindowRegistry::focused_terminal(cx) == Some((host, pane_id)))
    {
        return;
    }

    let templates = Templates {
        waiting: t(L10nKey::NotifyProgramWaiting),
        task_finished: t(L10nKey::NotifyTaskFinished),
        program_finished: t(L10nKey::NotifyProgramFinished),
        command_finished: t(L10nKey::NotifyCommandFinished),
        named_command_finished: t(L10nKey::NotifyCommandFinishedWithCommand),
    };
    let Some(note) = templates.render(event) else {
        return;
    };
    let icon = icon_path(note.app.as_deref());
    let summary = note.title;
    let body = note.body;

    #[cfg(target_os = "macos")]
    macos_notify::deliver(summary, body, notification_identifier(host, pane_id), icon);

    #[cfg(target_os = "windows")]
    if let Some(tx) = toast_thread()
        && tx
            .send((summary, body, notification_identifier(host, pane_id), icon))
            .is_err()
    {
        log::warn!("Windows notification thread stopped");
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let action_label = crate::ui::i18n::t(crate::ui::i18n::L10nKey::TrayShowTty7);
        crate::core::server::runtime().spawn(async move {
            match notify_rust::Notification::new()
                .summary(&summary)
                .body(&body)
                .icon(
                    icon.as_deref()
                        .and_then(|path| path.to_str())
                        .unwrap_or("tty7"),
                )
                .action("default", action_label)
                .show_async()
                .await
            {
                Ok(notification) => {
                    notification
                        .wait_for_action_async(|response| {
                            if matches!(response, notify_rust::NotificationResponse::Default) {
                                crate::ui::tray::send_or_queue(
                                    crate::ui::tray::TrayAction::RevealSession { host, pane_id },
                                );
                            }
                        })
                        .await;
                }
                Err(error) => log::warn!("failed to show notification: {error}"),
            }
        });
    }
}

/// The pane UUID survives view rebuilding and application restarts. The suffix
/// keeps separate notifications for the same pane from replacing each other.
#[cfg(any(target_os = "macos", target_os = "windows", test))]
fn notification_identifier(host: HostId, pane_id: Uuid) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    format!(
        "tty7-pane:{pane_id}:{}:{}:{seq}",
        host.0,
        std::process::id()
    )
}

#[cfg(any(target_os = "macos", target_os = "windows", test))]
fn target_in_identifier(identifier: &str) -> Option<(HostId, Uuid)> {
    let mut parts = identifier.strip_prefix("tty7-pane:")?.split(':');
    let pane = parts.next()?.parse().ok()?;
    let host = HostId(parts.next()?.parse().ok()?);
    Some((host, pane))
}

/// macOS notifications, straight to `NSUserNotificationCenter`.
///
/// This used to go through `mac-notification-sys` with `wait_for_click`, so a
/// click could reveal the pane. The way that crate notices a click is to park
/// the sending thread and, for every notification outstanding, add a repeating
/// 0.5 s timer to the *main* run loop that calls `deliveredNotifications` — a
/// synchronous XPC round trip — to see whether the banner is still there. A
/// banner nobody clicks stays in Notification Center, so its timer never goes
/// away. Sampled with nine outstanding: a fifth of the UI thread inside that
/// XPC, every window juddering, and each agent turn adding one more timer.
///
/// Here the click arrives through the center's delegate, which is what the
/// API is for: no parked thread, no timer, nothing on the main thread until
/// the user actually clicks. The pane rides in the notification's identifier.
///
/// Nothing else may touch the center on this platform. `mac-notification-sys`
/// installs a delegate of its own the first time it sends, the last
/// `setDelegate:` wins, and `notify-rust` is that crate on macOS — so its
/// `show` is never called here, only its `set_application`, which does not
/// install one (that is what names a bare `cargo run` binary to the center).
#[cfg(target_os = "macos")]
#[allow(
    deprecated,
    reason = "UNUserNotificationCenter needs a signed, entitled bundle; NSUserNotification is what a bare binary can use"
)]
mod macos_notify {
    use objc2::rc::{Retained, autoreleasepool};
    use objc2::runtime::ProtocolObject;
    use objc2::{AnyThread, define_class, msg_send};
    use objc2_foundation::{
        NSObject, NSObjectProtocol, NSString, NSUserNotification, NSUserNotificationCenter,
        NSUserNotificationCenterDelegate,
    };

    define_class!(
        // SAFETY: NSObject has no subclassing requirements; `Delegate` has no
        // ivars and no `Drop`.
        #[unsafe(super = NSObject)]
        #[name = "Tty7NotificationDelegate"]
        struct Delegate;

        // SAFETY: `NSObjectProtocol` has no safety requirements.
        unsafe impl NSObjectProtocol for Delegate {}

        // SAFETY: `NSUserNotificationCenterDelegate` has no safety requirements.
        unsafe impl NSUserNotificationCenterDelegate for Delegate {
            #[unsafe(method(userNotificationCenter:shouldPresentNotification:))]
            fn should_present(
                &self,
                _center: &NSUserNotificationCenter,
                _notification: &NSUserNotification,
            ) -> bool {
                true
            }

            /// Runs on the main thread, when the user clicks the banner or the
            /// entry in Notification Center. A channel push, then the clicked
            /// entry is dropped from the center — a one-way message, unlike the
            /// `deliveredNotifications` round trip this module exists to avoid.
            #[unsafe(method(userNotificationCenter:didActivateNotification:))]
            fn did_activate(
                &self,
                center: &NSUserNotificationCenter,
                notification: &NSUserNotification,
            ) {
                if let Some((host, pane_id)) = notification
                    .identifier()
                    .and_then(|id| super::target_in_identifier(&id.to_string()))
                {
                    crate::ui::tray::send_or_queue(crate::ui::tray::TrayAction::RevealSession {
                        host,
                        pane_id,
                    });
                }
                center.removeDeliveredNotification(notification);
            }
        }
    );

    pub(super) fn install_delegate() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            // Name the delivering application to the center before it is first
            // touched: the center drops requests from a process with no bundle
            // identity, which is what a bare `cargo run` binary is. This
            // swizzles `-[NSBundle bundleIdentifier]` for the main bundle to
            // `com.github.tty7` when LaunchServices knows that id (a bundled
            // tty7.app, or a machine that has one installed); when it does not,
            // the swizzle's own default, `com.apple.Terminal`, is what the
            // center sees. It can only be called once per process, so there is
            // no second chance to pass a different name.
            let _ = notify_rust::set_application("com.github.tty7");
            // SAFETY: `NSObject`'s `init` takes nothing and returns the object.
            let delegate: Retained<Delegate> = unsafe { msg_send![Delegate::alloc(), init] };
            let center = NSUserNotificationCenter::defaultUserNotificationCenter();
            // SAFETY: `delegate` is a `Delegate`, which conforms to the protocol.
            unsafe { center.setDelegate(Some(ProtocolObject::from_ref(&*delegate))) };
            // The center holds its delegate unretained. Ours lives as long as
            // the process, so it is simply never released.
            std::mem::forget(delegate);
        });
    }

    /// Hands the notification to the center and returns. `deliverNotification:`
    /// is an XPC message, so it goes out on a short-lived thread rather than
    /// from wherever the OSC sequence was parsed — never the UI thread.
    pub(super) fn deliver(
        title: String,
        body: String,
        id: String,
        icon: Option<std::path::PathBuf>,
    ) {
        use objc2_app_kit::NSImage;
        std::thread::spawn(move || {
            autoreleasepool(|_| {
                let notification = NSUserNotification::new();
                notification.setTitle(Some(&NSString::from_str(&title)));
                if let Some(path) = icon.as_deref().and_then(|path| path.to_str())
                    && let Some(image) =
                        NSImage::initWithContentsOfFile(NSImage::alloc(), &NSString::from_str(path))
                {
                    // SAFETY: NSUserNotification retains the NSImage passed to setContentImage:.
                    let _: () = unsafe { msg_send![&*notification, setContentImage: &*image] };
                }
                notification.setInformativeText(Some(&NSString::from_str(&body)));
                notification.setIdentifier(Some(&NSString::from_str(&id)));
                NSUserNotificationCenter::defaultUserNotificationCenter()
                    .deliverNotification(&notification);
            });
        });
    }
}

#[cfg(target_os = "windows")]
type ToastRequest = (String, String, String, Option<std::path::PathBuf>);

#[cfg(target_os = "windows")]
fn toast_thread() -> Option<&'static std::sync::mpsc::Sender<ToastRequest>> {
    use std::sync::{OnceLock, mpsc};
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};

    static TX: OnceLock<Option<mpsc::Sender<ToastRequest>>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<ToastRequest>();
        std::thread::Builder::new()
            .name("tty7-toasts".into())
            .spawn(move || {
                if let Err(error) = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok() {
                    log::warn!("failed to initialize notification thread: {error}");
                    return;
                }
                while let Ok((title, body, launch, icon)) = rx.recv() {
                    let url = icon.and_then(|path| url::Url::from_file_path(path).ok());
                    if let Err(error) = show_windows_toast(&title, &body, launch, url.as_ref()) {
                        log::warn!("failed to show notification: {error}");
                    }
                }
            })
            .map_err(|error| log::warn!("failed to start notification thread: {error}"))
            .ok()
            .map(|_| tx)
    })
    .as_ref()
}

/// Windows returns `launch` through the COM notification activation callback.
#[cfg(any(target_os = "windows", test))]
fn toast_xml(title: &str, body: &str, launch: &str, icon: Option<&url::Url>) -> String {
    let image = icon.map_or_else(String::new, |url| {
        format!(
            r#"<image placement="appLogoOverride" src="{}"/>"#,
            xml_escape(url.as_str())
        )
    });
    format!(
        r#"<toast launch="{}" activationType="foreground">
  <visual>
    <binding template="ToastGeneric">
      {image}
      <text id="1">{}</text>
      <text id="2">{}</text>
    </binding>
  </visual>
</toast>"#,
        xml_escape(launch),
        xml_escape(title),
        xml_escape(body)
    )
}

#[cfg(target_os = "windows")]
fn show_windows_toast(
    title: &str,
    body: &str,
    launch: String,
    icon: Option<&url::Url>,
) -> windows::core::Result<()> {
    use windows::Data::Xml::Dom::XmlDocument;
    use windows::Foundation::TypedEventHandler;
    use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};
    use windows::core::IInspectable;

    let doc = XmlDocument::new()?;
    doc.LoadXml(&toast_xml(title, body, &launch, icon).into())?;
    let toast = ToastNotification::CreateToastNotification(&doc)?;
    toast.Activated(&TypedEventHandler::<ToastNotification, IInspectable>::new(
        move |_, _| {
            toast_activated(&launch);
            Ok(())
        },
    ))?;
    let notifier = ToastNotificationManager::CreateToastNotifierWithId(&AUMID.into())?;
    notifier.Show(&toast)
}

#[cfg(target_os = "windows")]
pub(crate) fn toast_activated(launch: &str) {
    // A banner click can reach both Activated and the COM activator, in either order.
    static LAST: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
    let Some((host, pane_id)) = target_in_identifier(launch) else {
        return;
    };
    let mut last = LAST.lock().unwrap();
    if *last == launch {
        return;
    }
    launch.clone_into(&mut last);
    crate::ui::tray::send_or_queue(crate::ui::tray::TrayAction::RevealSession { host, pane_id });
}

#[cfg(any(target_os = "windows", test))]
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(test)]
mod notification_tests {
    use super::*;

    #[test]
    fn a_notification_identifier_carries_its_pane_back_out() {
        let id = notification_identifier(HostId(9), Uuid::from_u128(42));
        assert_eq!(
            target_in_identifier(&id),
            Some((HostId(9), Uuid::from_u128(42)))
        );
    }

    #[test]
    fn two_notifications_for_one_pane_do_not_replace_each_other() {
        // The center replaces a delivered notification whose identifier repeats.
        assert_ne!(
            notification_identifier(HostId(9), Uuid::from_u128(7)),
            notification_identifier(HostId(9), Uuid::from_u128(7))
        );
    }

    #[test]
    fn a_foreign_identifier_reveals_nothing() {
        for id in ["", "tty7-pane:", "tty7-pane:invalid:0:0", "other:42:0:0"] {
            assert_eq!(target_in_identifier(id), None, "{id:?}");
        }
    }

    #[test]
    fn a_notification_from_another_process_keeps_its_pane() {
        let pane_id = Uuid::from_u128(42);
        let other_pid = std::process::id().wrapping_add(1);
        let identifier = format!("tty7-pane:{pane_id}:9:{other_pid}:0");
        assert_eq!(
            target_in_identifier(&identifier),
            Some((HostId(9), pane_id))
        );
    }

    /// Pulls the `launch` attribute back out the way the shell would see it.
    fn launch_attribute(xml: &str) -> String {
        let start = xml
            .find(r#"launch=""#)
            .expect("toast has a launch attribute")
            + 8;
        let len = xml[start..].find('"').expect("closed attribute");
        xml[start..start + len].to_string()
    }

    /// #1179: a toast clicked from notification history is only reported over
    /// COM, as the toast's `launch` string. Without one the pane is lost.
    #[test]
    fn a_toast_carries_its_pane_in_the_launch_attribute() {
        let xml = toast_xml(
            "title",
            "body",
            &notification_identifier(HostId(9), Uuid::from_u128(42)),
            None,
        );
        assert_eq!(
            target_in_identifier(&launch_attribute(&xml)),
            Some((HostId(9), Uuid::from_u128(42)))
        );
    }

    /// The real WinRT XML parser must accept the document and hand the launch
    /// string back verbatim. Parses only; shows nothing.
    #[cfg(target_os = "windows")]
    #[test]
    fn windows_parses_the_toast_and_keeps_its_launch_string() {
        use windows::Data::Xml::Dom::XmlDocument;
        let id = notification_identifier(HostId(9), Uuid::from_u128(7));
        let doc = XmlDocument::new().expect("XmlDocument");
        doc.LoadXml(&toast_xml("a & <b>", "\"c\" 'd'", &id, None).into())
            .expect("toast xml parses");
        let launch = doc
            .DocumentElement()
            .and_then(|root| root.GetAttribute(&"launch".into()))
            .expect("launch attribute");
        assert_eq!(launch.to_string(), id);
    }

    #[test]
    fn xml_escaping_covers_every_entity_once() {
        assert_eq!(
            xml_escape(r#"a & b < c > "d" 'e'"#),
            "a &amp; b &lt; c &gt; &quot;d&quot; &apos;e&apos;"
        );
    }
}
