use std::time::Duration;

use gpui::App;

use crate::ui::pane::PaneSlot;

const PROMPT_WAIT: Duration = Duration::from_secs(3);
const PROMPT_POLL: Duration = Duration::from_millis(50);

pub(crate) fn run_when_ready(slot: &PaneSlot, command: String, cx: &mut App) {
    match slot {
        PaneSlot::Ready(view) => {
            let view = view.downgrade();
            cx.spawn(async move |cx| {
                let deadline = std::time::Instant::now() + PROMPT_WAIT;
                loop {
                    let ready = view
                        .read_with(cx, |view, _| view.terminal.at_prompt())
                        .unwrap_or(true);
                    if ready || std::time::Instant::now() >= deadline {
                        break;
                    }
                    cx.background_executor().timer(PROMPT_POLL).await;
                }
                let _ = view.read_with(cx, |view, _| {
                    view.terminal.write(format!("{command}\r").into_bytes());
                });
            })
            .detach();
        }
        PaneSlot::Connecting(pending) => {
            pending.update(cx, |pending, _| pending.run_on_land = Some(command));
        }
    }
}
