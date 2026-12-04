use std::time::Duration;

use gpui::component::button::{Button, ButtonVariants as _};
use gpui::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui::{
    Animation, AnimationExt as _, Context, EventEmitter, FocusHandle, Focusable, SharedString,
    Window, div, prelude::*, px,
};

use crate::terminal::PaneWorkspace;
use crate::ui::i18n::{L10nKey, t_fmt};

#[derive(Clone)]
pub struct PendingAttach {
    pub workspace: Option<PaneWorkspace>,
    pub pane: tty7_client::v1::Pane,
    pub owner: crate::core::session::WorkspaceId,
    pub font_size: f32,
}

pub enum PendingState {
    Connecting,
    Failed(SharedString),
}

pub struct RetryRequested;

pub struct PendingPane {
    pub focus_handle: FocusHandle,
    pub machine: SharedString,
    pub state: PendingState,
    pub attach: PendingAttach,
    pub run_on_land: Option<String>,
    /// Retries made without anyone pressing Try Again. See
    /// [`PendingPane::next_auto_retry`].
    auto_retries: u32,
}

/// How many times a pane standing in for one that may still be running asks
/// again on its own before it leaves the question to Try Again.
const AUTO_RETRY_LIMIT: u32 = 5;

/// 2s, 4s, 8s, 16s, 16s — about three quarters of a minute in all, which
/// covers a reconnect without keeping a machine that is really gone busy.
fn auto_retry_delay(made: u32) -> Option<Duration> {
    (made < AUTO_RETRY_LIMIT).then(|| Duration::from_secs(1 << (made + 1).min(4)))
}

impl EventEmitter<RetryRequested> for PendingPane {}

impl PendingPane {
    pub fn new(
        machine: impl Into<SharedString>,
        attach: PendingAttach,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            machine: machine.into(),
            state: PendingState::Connecting,
            attach,
            run_on_land: None,
            auto_retries: 0,
        }
    }

    pub fn pane_id(&self) -> uuid::Uuid {
        self.attach.pane.id.as_ref().unwrap().parse().unwrap()
    }

    pub fn next_auto_retry(&mut self) -> Option<Duration> {
        let delay = auto_retry_delay(self.auto_retries)?;
        self.auto_retries += 1;
        Some(delay)
    }

    pub fn is_failed(&self) -> bool {
        matches!(self.state, PendingState::Failed(_))
    }

    pub fn fail(&mut self, reason: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.state = PendingState::Failed(reason.into());
        cx.notify();
    }

    pub fn retrying(&mut self, cx: &mut Context<Self>) {
        self.state = PendingState::Connecting;
        cx.notify();
    }
}

impl Focusable for PendingPane {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for PendingPane {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (muted, dim) = (theme.muted_foreground, theme.muted_foreground.opacity(0.75));

        let body = match &self.state {
            PendingState::Connecting => v_flex()
                .items_center()
                .gap(px(10.))
                .child(
                    Icon::new(IconName::LoaderCircle)
                        .size(px(18.))
                        .text_color(dim)
                        .with_animation(
                            "pending-pane-spin",
                            Animation::new(Duration::from_millis(900)).repeat(),
                            |icon, delta| {
                                icon.transform(gpui::Transformation::rotate(gpui::percentage(
                                    delta,
                                )))
                            },
                        ),
                )
                .child(div().text_sm().text_color(muted).child(t_fmt(
                    L10nKey::PendingConnecting,
                    &[("machine", &self.machine)],
                )))
                .into_any_element(),
            PendingState::Failed(reason) => v_flex()
                .items_center()
                .gap(px(10.))
                .max_w(px(420.))
                .child(div().text_sm().text_color(theme.foreground).child(t_fmt(
                    L10nKey::PendingUnreachable,
                    &[("machine", &self.machine)],
                )))
                .child(
                    div()
                        .text_xs()
                        .text_center()
                        .text_color(muted)
                        .child(reason.clone()),
                )
                .child(
                    Button::new("pending-pane-retry")
                        .label(crate::ui::i18n::t(crate::ui::i18n::L10nKey::TryAgain))
                        .ghost()
                        .small()
                        .on_click(cx.listener(|this, _, _window, cx| {
                            this.retrying(cx);
                            cx.emit(RetryRequested);
                        })),
                )
                .into_any_element(),
        };

        h_flex()
            .track_focus(&self.focus_handle)
            .size_full()
            .items_center()
            .justify_center()
            .child(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconnect_retries_are_bounded() {
        let delays: Vec<u64> = (0..)
            .map_while(auto_retry_delay)
            .map(|d| d.as_secs())
            .collect();
        assert_eq!(
            delays,
            vec![2, 4, 8, 16, 16],
            "then Try Again is the user's"
        );
    }
}
