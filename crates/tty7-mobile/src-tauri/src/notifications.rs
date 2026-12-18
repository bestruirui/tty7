use tauri::AppHandle;
use tty7_client::notifications::{Notification, Templates};
use tty7_client::v1::PaneNotification;

pub(crate) fn notify(app: &AppHandle, host: &str, event: PaneNotification) {
    let templates = Templates {
        waiting: "Waiting for your input",
        task_finished: "Task finished",
        program_finished: "Finished after {secs}s",
        command_finished: "Command finished after {secs}s",
        named_command_finished: "{command} — finished after {secs}s",
    };
    if let Some(note) = templates.render(event) {
        let target = format!("tty7pane:{host}/{}", note.pane_id);
        deliver(app, target, note);
    }
}

#[cfg(target_os = "android")]
fn deliver(app: &AppHandle, target: String, note: Notification) {
    use tauri::Manager;
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    let _ = window.with_webview(move |webview| {
        webview.jni_handle().exec(move |env, activity, _| {
            let result = (|| -> jni::errors::Result<()> {
                let target = env.new_string(target)?;
                let title = env.new_string(note.title)?;
                let body = env.new_string(note.body)?;
                env.call_method(
                    activity,
                    "notifyPane",
                    "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)V",
                    &[(&target).into(), (&title).into(), (&body).into()],
                )?;
                Ok(())
            })();
            if let Err(error) = result {
                let _ = env.exception_clear();
                eprintln!("Failed to show terminal notification: {error}");
            }
        })
    });
}

#[cfg(not(target_os = "android"))]
fn deliver(app: &AppHandle, target: String, note: Notification) {
    use tauri_plugin_notification::{NotificationExt, PermissionState};
    let notifications = app.notification();
    if matches!(
        notifications.permission_state(),
        Ok(PermissionState::Prompt)
    ) {
        let _ = notifications.request_permission();
    }
    if let Err(error) = notifications
        .builder()
        .title(note.title)
        .body(note.body)
        .action_type_id(target)
        .show()
    {
        eprintln!("Failed to show terminal notification: {error}");
    }
}
