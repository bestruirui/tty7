//! Quick launch for the coding agents this machine can run (#955).
//!
//! Launching an agent never types into a pane that already exists. It opens a
//! new shell — a tab in the active tab's directory, or a split when the entry
//! point was asked for one — and types the agent's command line into *that*
//! shell once it is there. The agent then runs the way a hand-typed one does:
//! the daemon detects it from the pane's foreground, status and resume work as
//! usual, and quitting it leaves the shell behind.
//!
//! The server supplies installed agents; the app orders them by frecency.

use crate::ui::agent_display::AgentDisplay as _;
use std::collections::HashMap;
use std::sync::LazyLock;

use gpui::component::WindowExt as _;
use gpui::{App, Axis, Context, Window};

use crate::core::config::{Config, ProfileUsage, unix_now};
use crate::ui::agent_display::CLIAgent;
use crate::ui::app::{SpawnWhere, Tty7App};
use crate::ui::i18n::L10nKey;
use crate::ui::pane::PaneSlot;

/// How the keymap spells "launch this agent": `LaunchAgent:claude`.
const LAUNCH_ACTION_PREFIX: &str = "LaunchAgent:";

/// One keymap action name per agent, in [`CLIAgent::ALL`] order.
pub(crate) fn launch_action_names() -> &'static [(CLIAgent, String)] {
    static NAMES: LazyLock<Vec<(CLIAgent, String)>> = LazyLock::new(|| {
        CLIAgent::ALL
            .into_iter()
            .map(|agent| (agent, format!("{LAUNCH_ACTION_PREFIX}{}", agent.slug())))
            .collect()
    });
    &NAMES
}

pub(crate) fn agent_for_launch_action(action: &str) -> Option<CLIAgent> {
    action
        .strip_prefix(LAUNCH_ACTION_PREFIX)
        .and_then(CLIAgent::from_slug)
}

/// `agents` most-used-first by frecency score; agents with the same score
/// keep the order they came in.
pub(crate) fn by_frecency(
    agents: impl IntoIterator<Item = CLIAgent>,
    usage: &HashMap<String, ProfileUsage>,
    now: u64,
) -> Vec<CLIAgent> {
    let score = |agent: &CLIAgent| usage.get(agent.slug()).map(|u| u.score(now)).unwrap_or(0.0);
    let mut agents: Vec<CLIAgent> = agents.into_iter().collect();
    agents.sort_by(|a, b| {
        score(b)
            .partial_cmp(&score(a))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    agents
}

/// The agent "New Agent Tab" opens: of `offered`, the one launched or seen
/// most recently; the first offered when none has been used yet.
pub(crate) fn most_recent(
    offered: &[CLIAgent],
    usage: &HashMap<String, ProfileUsage>,
) -> Option<CLIAgent> {
    let last_used = |agent: &CLIAgent| usage.get(agent.slug()).map_or(0, |u| u.last_used);
    offered
        .iter()
        .copied()
        .filter(|agent| last_used(agent) > 0)
        // `max_by_key` keeps the last of equals; reversed, that is the first.
        .rev()
        .max_by_key(last_used)
        .or_else(|| offered.first().copied())
}

/// How long a new shell is given to reach its first prompt before a queued
/// command is typed anyway.
const PROMPT_WAIT: std::time::Duration = std::time::Duration::from_secs(3);
const PROMPT_POLL: std::time::Duration = std::time::Duration::from_millis(50);

/// Type `command` into the shell `slot` holds — now if it is up, or the
/// moment it lands if it is still connecting.
///
/// A shell that is up is not yet at its prompt: typed straight in, the line
/// was echoed by the tty above everything the shell prints while it starts (a
/// banner, `fastfetch`) and read only afterwards. It waits for the shell's
/// first prompt instead — up to [`PROMPT_WAIT`], for a shell with no
/// integration to say when that is.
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
                let _ = view.read_with(cx, |view, _| view.run_command_line(&command));
            })
            .detach();
        }
        PaneSlot::Connecting(pending) => {
            pending.update(cx, |pending, _| pending.run_on_land = Some(command));
        }
    }
}

impl Tty7App {
    /// The agents this window's quick launch offers, most likely first.
    pub(crate) fn offered_agents(&self, cx: &App) -> Vec<CLIAgent> {
        by_frecency(
            self.installed_agents.iter().copied(),
            &cx.global::<Config>().agent_frecency,
            unix_now(),
        )
    }

    /// Open a new shell for `agent` and start it there.
    pub(crate) fn launch_agent(
        &mut self,
        agent: CLIAgent,
        at: SpawnWhere,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(config) = &self.server_config else {
            return;
        };
        let command = agent.launch_command(&config.agent_launch);
        match at {
            SpawnWhere::NewTab => {
                let cwd = self.tabs.get(self.active).and_then(|t| {
                    t.pane
                        .focused_or_first(window, cx)
                        .and_then(|leaf| leaf.read(cx).spawnable_cwd())
                });
                let group = self
                    .sidebar_group_keys(cx)
                    .get(self.active)
                    .cloned()
                    .flatten();
                self.create_tab(cwd, None, Some(command), group, window, cx)
            }
            SpawnWhere::Split => {
                self.split_slot(Axis::Horizontal, Some(None), Some(command), window, cx)
            }
        }
        // Recency only: the run is counted when the pane reports the agent
        // actually running, so a launch and its detection are one use, not two.
        self.update_config(cx, |cfg| {
            cfg.agent_frecency
                .entry(agent.slug().to_string())
                .or_default()
                .last_used = unix_now();
        });
    }

    /// "New Agent Tab": launch the agent used most recently.
    pub(crate) fn new_agent_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let offered = self.offered_agents(cx);
        match most_recent(&offered, &cx.global::<Config>().agent_frecency) {
            Some(agent) => self.launch_agent(agent, SpawnWhere::NewTab, window, cx),
            None => {
                window.push_notification(crate::ui::i18n::t(L10nKey::AppNoAgentOnPath), cx);
            }
        }
    }

    /// A pane in this window started running `agent`.
    pub(crate) fn note_agent_detected(&mut self, agent: CLIAgent, cx: &mut Context<Self>) {
        self.update_config(cx, |cfg| {
            let entry = cfg
                .agent_frecency
                .entry(agent.slug().to_string())
                .or_default();
            entry.count = entry.count.saturating_add(1);
            entry.last_used = unix_now();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(pairs: &[(&str, u32, u64)]) -> HashMap<String, ProfileUsage> {
        pairs
            .iter()
            .map(|(slug, count, last_used)| {
                (
                    slug.to_string(),
                    ProfileUsage {
                        count: *count,
                        last_used: *last_used,
                    },
                )
            })
            .collect()
    }

    const NOW: u64 = 1_800_000_000;
    const DAY: u64 = 86_400;

    #[test]
    fn agents_are_offered_most_used_first() {
        let used = usage(&[
            ("codex", 3, NOW - DAY),
            ("claude", 12, NOW - 2 * DAY),
            // Used a lot, but so long ago that it has decayed below Codex.
            ("gemini", 20, NOW - 200 * DAY),
        ]);
        let offered = by_frecency(
            [
                CLIAgent::Aider,
                CLIAgent::Gemini,
                CLIAgent::Codex,
                CLIAgent::Claude,
                CLIAgent::Amp,
            ],
            &used,
            NOW,
        );
        assert_eq!(
            offered,
            vec![
                CLIAgent::Claude,
                CLIAgent::Codex,
                CLIAgent::Gemini,
                // Never used: they keep the order they were found in.
                CLIAgent::Aider,
                CLIAgent::Amp,
            ]
        );
    }

    #[test]
    fn new_agent_tab_opens_the_most_recently_used_agent() {
        let offered = [CLIAgent::Claude, CLIAgent::Codex, CLIAgent::Gemini];
        // Claude is used more, but Codex was the last one run or launched.
        let used = usage(&[
            ("claude", 40, NOW - DAY),
            ("codex", 1, NOW - 60),
            ("aider", 5, NOW),
        ]);
        assert_eq!(most_recent(&offered, &used), Some(CLIAgent::Codex));
        // Aider was more recent still, but it is not offered here.
        // Nothing used yet: the first one offered.
        assert_eq!(
            most_recent(&offered, &HashMap::new()),
            Some(CLIAgent::Claude)
        );
        assert_eq!(most_recent(&[], &used), None);
        // A launch that only stamped recency counts as the most recent.
        let launched = usage(&[("claude", 40, NOW - DAY), ("gemini", 0, NOW)]);
        assert_eq!(most_recent(&offered, &launched), Some(CLIAgent::Gemini));
    }

    #[test]
    fn every_agent_has_a_bindable_launch_action() {
        for (agent, name) in launch_action_names() {
            assert_eq!(agent_for_launch_action(name), Some(*agent), "{name}");
        }
        assert_eq!(agent_for_launch_action("LaunchAgent:nobody"), None);
        assert_eq!(agent_for_launch_action("NewAgentTab"), None);
    }
}
