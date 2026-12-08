use super::view::TerminalView;
use crate::ui::i18n::{L10nKey, t};
use gpui::component::button::{Button, ButtonVariants as _};
use gpui::component::input::{Input, InputEvent, InputState};
use gpui::component::{ActiveTheme as _, Disableable as _, IconName, Sizable as _, Size};
use gpui::{Context, Entity, Subscription, Window, div, prelude::*, px};
use tty7_ghostty::*;

const BAR_TOP: f32 = 8.;
const BAR_HEIGHT: f32 = 34.;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum LinkTarget {
    Url(String),
}

pub struct SearchState {
    pub input: Entity<InputState>,
    pub total: usize,
    pub current_index: Option<usize>,
    _subs: Vec<Subscription>,
}

impl TerminalView {
    pub fn open_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.search.is_none() {
            let seed = self
                .terminal
                .term
                .lock()
                .selection_text(true)
                .ok()
                .flatten()
                .map(|text| String::from_utf8_lossy(text.as_ref()).into_owned())
                .filter(|text| !text.contains(['\n', '\r']))
                .unwrap_or_else(|| self.search_last_query.clone());
            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(t(L10nKey::SearchFind))
                    .default_value(seed)
            });
            let subs = vec![cx.subscribe_in(&input, window, Self::on_search_event)];
            self.search = Some(SearchState {
                input,
                total: 0,
                current_index: None,
                _subs: subs,
            });
        }
        let input = self.search.as_ref().unwrap().input.clone();
        input.update(cx, |state, cx| state.focus(window, cx));
        crate::ui::prefill::select_all_when_drawn(&input, window, cx);
        self.recompute_matches(cx);
        cx.notify();
    }

    pub fn close_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(search) = self.search.take() {
            self.search_last_query = search.input.read(cx).value().to_string();
        }
        let _ = self
            .terminal
            .term
            .lock()
            .search()
            .and_then(|mut search| search.set_needle(""));
        self.search_focused = false;
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    fn on_search_event(
        &mut self,
        _: &Entity<InputState>,
        event: &InputEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::Change => self.recompute_matches(cx),
            InputEvent::PressEnter { shift, .. } => self.step_match(!shift, cx),
            InputEvent::Focus => self.search_focused = true,
            InputEvent::Blur => self.search_focused = false,
        }
    }

    fn recompute_matches(&mut self, cx: &mut Context<Self>) {
        let Some(state) = self.search.as_mut() else {
            return;
        };
        let mut terminal = self.terminal.term.lock();
        let result = (|| -> Result<(), Error> {
            let mut search = terminal.search()?;
            search.set_needle(&state.input.read(cx).value())?;
            search.run()?;
            unsafe {
                search.get(
                    GHOSTTY_SEARCH_DATA_TOTAL_MATCHES,
                    (&mut state.total as *mut usize).cast(),
                )?
            };
            let mut selected = 0usize;
            state.current_index = match unsafe {
                search.get(
                    GHOSTTY_SEARCH_DATA_SELECTED_INDEX,
                    (&mut selected as *mut usize).cast(),
                )
            } {
                Ok(()) => Some(selected),
                Err(Error(GHOSTTY_NO_VALUE)) => None,
                Err(error) => return Err(error),
            };
            Ok(())
        })();
        if let Err(error) = result {
            log::warn!("terminal search failed: {error}");
        }
        cx.notify();
    }

    pub(super) fn note_output_under_search(&mut self, cx: &mut Context<Self>) {
        self.recompute_matches(cx);
    }

    pub(super) fn step_match(&mut self, older: bool, cx: &mut Context<Self>) {
        let result = self.terminal.term.lock().search().and_then(|mut search| {
            if older {
                search.select_next()
            } else {
                search.select_prev()
            }
        });
        if let Err(error) = result {
            log::warn!("terminal search failed: {error}");
        }
        self.recompute_matches(cx);
    }

    pub(super) fn render_search_bar(
        &self,
        state: &SearchState,
        _window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let border = theme.border;
        let popover = theme.popover;

        let total = state.total;
        let has_query = !state.input.read(cx).value().is_empty();
        let has_matches = state.total > 0;

        let field = Input::new(&state.input)
            .appearance(false)
            .with_size(Size::Small);

        let count = has_query.then(|| {
            let current = if has_matches {
                state.current_index.map(|i| i + 1).unwrap_or(0)
            } else {
                0
            };
            div()
                .flex_none()
                .text_xs()
                .text_color(muted)
                .child(format!("{current}/{total}"))
        });

        let divider = div().flex_none().w(px(1.)).h(px(16.)).bg(border);

        let prev = Button::new("search-prev")
            .icon(IconName::ChevronUp)
            .ghost()
            .small()
            .tooltip(t(L10nKey::AppMenuFindPrevious))
            .disabled(!has_matches)
            .on_click(cx.listener(|this, _, _window, cx| {
                this.step_match(true, cx);
            }));
        let next = Button::new("search-next")
            .icon(IconName::ChevronDown)
            .ghost()
            .small()
            .tooltip(t(L10nKey::AppMenuFindNext))
            .disabled(!has_matches)
            .on_click(cx.listener(|this, _, _window, cx| {
                this.step_match(false, cx);
            }));
        let close = Button::new("search-close")
            .icon(IconName::Close)
            .ghost()
            .small()
            .tooltip(t(L10nKey::Close))
            .on_click(cx.listener(|this, _, window, cx| {
                this.close_search(window, cx);
            }));

        div()
            .absolute()
            .top(px(BAR_TOP))
            .right_4()
            .occlude()
            .flex()
            .items_center()
            .gap_1p5()
            .w(px(400.))
            .h(px(BAR_HEIGHT))
            .pl_3()
            .pr_1()
            .rounded_lg()
            .border_1()
            // Focus is shown by the caret, not by the frame: an accent border
            // over the bar's drop shadow read as a glow.
            .border_color(border)
            .bg(popover)
            .shadow_md()
            .child(div().flex_1().min_w_0().child(field))
            .children(count)
            .child(divider)
            .child(prev)
            .child(next)
            .child(close)
    }
}

pub(super) fn url_span_at(text: &str, col: usize) -> Option<(usize, usize, String)> {
    let chars: Vec<char> = text.chars().collect();
    if col >= chars.len() {
        return None;
    }
    if chars[col].is_whitespace() {
        return None;
    }
    let mut start = col;
    while start > 0 && !chars[start - 1].is_whitespace() {
        start -= 1;
    }
    let mut end = col;
    while end + 1 < chars.len() && !chars[end + 1].is_whitespace() {
        end += 1;
    }
    let mut token: String = chars[start..=end].iter().collect();
    trim_trailing_punct(&mut token);

    const SCHEMES: [&str; 4] = ["https://", "http://", "file://", "ftp://"];
    if let Some(off) = SCHEMES.iter().filter_map(|s| token.find(s)).min() {
        start += token[..off].chars().count();
        token.drain(..off);
        if let Some(bad) = token.find(|c| !is_url_char(c)) {
            token.truncate(bad);
        }
        truncate_at_unbalanced_close(&mut token);
        trim_trailing_punct(&mut token);
        let end = start + token.chars().count() - 1;
        return (start..=end).contains(&col).then_some((start, end, token));
    }

    while token
        .chars()
        .next()
        .is_some_and(|c| matches!(c, '(' | '[' | '<' | '\'' | '"' | '{'))
    {
        token.remove(0);
        start += 1;
    }
    trim_trailing_punct(&mut token);
    if token.starts_with("www.") && token.contains('.') {
        let end = start + token.chars().count() - 1;
        (start..=end)
            .contains(&col)
            .then(|| (start, end, format!("https://{token}")))
    } else {
        None
    }
}

fn trim_trailing_punct(token: &mut String) {
    loop {
        let strip = match token.chars().next_back() {
            Some(')') => count_char(token, ')') > count_char(token, '('),
            Some(']') => count_char(token, ']') > count_char(token, '['),
            Some(
                '.' | ',' | ';' | ':' | '\'' | '"' | '>' | '）' | '］' | '】' | '》' | '」' | '。'
                | '，' | '；' | '：',
            ) => true,
            _ => false,
        };
        if !strip {
            return;
        }
        token.pop();
    }
}

fn count_char(s: &str, needle: char) -> usize {
    s.chars().filter(|&c| c == needle).count()
}

fn truncate_at_unbalanced_close(token: &mut String) {
    let mut parens = 0usize;
    let mut brackets = 0usize;
    for (i, c) in token.char_indices() {
        match c {
            '(' => parens += 1,
            '[' => brackets += 1,
            ')' if parens == 0 => {
                token.truncate(i);
                return;
            }
            ']' if brackets == 0 => {
                token.truncate(i);
                return;
            }
            ')' => parens -= 1,
            ']' => brackets -= 1,
            _ => {}
        }
    }
}

pub(super) fn is_url_char(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || matches!(
            c,
            '-' | '.'
                | '_'
                | '~'
                | ':'
                | '/'
                | '?'
                | '#'
                | '['
                | ']'
                | '@'
                | '!'
                | '$'
                | '&'
                | '\''
                | '('
                | ')'
                | '*'
                | '+'
                | ','
                | ';'
                | '='
                | '%'
        )
}
