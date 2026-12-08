//! Floating notices anchored to a terminal pane or its workspace.

use gpui::component::{ActiveTheme as _, h_flex, v_flex};
use gpui::{App, Div, Hsla, div, prelude::*, px};

/// Chrome for one floating notice. `accent` is the leading dot, and is the
/// only thing that says how bad this one is; the rest of the pill is the same
/// whatever went wrong.
///
/// The severity used to tint the pill's whole edge. A coloured outline is
/// chrome wearing a status, and at 40% it was too faint to read as one — a
/// dot is the shape the rail and the switcher already use for "this state,
/// in this colour", and it leaves the edge the same hairline every other
/// floating surface has.
pub(crate) fn pill(accent: Hsla, cx: &App) -> Div {
    let theme = cx.theme();
    h_flex()
        .occlude()
        .items_center()
        .gap(px(8.))
        .min_h(px(PILL_H))
        .pl(px(12.))
        .pr(px(14.))
        .py(px(6.))
        .map(|panel| crate::ui::theme::floating_surface(panel, cx))
        // Off the right panel's ramp on purpose: these float over the
        // terminal, not inside a panel, and are sized against the terminal's
        // own text.
        .text_xs()
        .text_color(theme.muted_foreground)
        .child(div().flex_none().size(px(DOT)).rounded_full().bg(accent))
}

/// A one-line pill's floor. A longer reason still wraps it taller; this only
/// stops a short one from shrinking to a sliver around 12px text.
const PILL_H: f32 = 32.;

/// The severity dot, the rail's status-dot size.
const DOT: f32 = 6.;

pub(crate) fn anchor() -> Div {
    v_flex()
        .absolute()
        .left_0()
        .right_0()
        .bottom_4()
        .items_center()
        .gap_2()
}

#[cfg(test)]
mod tests {
    use super::anchor;
    use gpui::{
        Context, InteractiveElement as _, IntoElement, ParentElement as _, Render, Styled as _,
        TestAppContext, div, px, size,
    };

    struct NoticeHost;

    impl Render for NoticeHost {
        fn render(&mut self, _: &mut gpui::Window, _: &mut Context<Self>) -> impl IntoElement {
            div().relative().size_full().child(
                anchor().children([
                    div()
                        .w(px(96.))
                        .h(px(32.))
                        .flex_none()
                        .debug_selector(|| "first-notice".into()),
                    div()
                        .w(px(96.))
                        .h(px(48.))
                        .flex_none()
                        .debug_selector(|| "second-notice".into()),
                ]),
            )
        }
    }

    #[gpui::test]
    fn notices_stack_without_overlap_inside_the_window(cx: &mut TestAppContext) {
        let window = cx.add_window(|_, _| NoticeHost);
        let mut vcx = gpui::VisualTestContext::from_window(window.into(), cx);
        vcx.simulate_resize(size(px(320.), px(240.)));
        vcx.run_until_parked();
        let first = vcx
            .debug_bounds("first-notice")
            .expect("first notice drawn");
        let second = vcx
            .debug_bounds("second-notice")
            .expect("second notice drawn");
        assert_eq!(first.size, size(px(96.), px(32.)));
        assert_eq!(second.size, size(px(96.), px(48.)));
        assert!(
            second.top() > first.bottom(),
            "{first:?} overlaps {second:?}"
        );
        for bounds in [first, second] {
            assert_eq!(bounds.center().x, px(160.));
            assert!(bounds.left() >= px(0.) && bounds.right() <= px(320.));
            assert!(bounds.top() >= px(0.) && bounds.bottom() < px(240.));
        }
    }
}
