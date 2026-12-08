//! Integrations: the agent hooks that put each agent's live status in the
//! sidebar, per machine, and the `tty7` command on PATH.

use crate::ui::agent_display;
use tty7_client::v1::{AgentKind as HookAgent, HookStatus as HooksState};

use super::kit::{self, BtnKind, Tk, fs};
use super::shell::MenuEntry;
use super::*;

impl Tty7App {
    pub(crate) fn render_settings_agents(&self, cx: &mut Context<Self>) -> AnyElement {
        Self::settings_page([
            self.render_agent_hooks_group(cx),
            self.render_command_line_rows(cx),
        ])
    }

    pub(crate) fn render_command_line_rows(&self, cx: &mut Context<Self>) -> AnyElement {
        let on = cx.global::<Config>().install_cli_on_path;
        let control = self.settings_switch("install-cli-on-path", on, cx, |this, on, _, cx| {
            this.update_config(cx, |cfg| cfg.install_cli_on_path = on)
        });
        self.settings_group(
            Some(t(L10nKey::SettingsCommandLine)),
            None,
            [self
                .settings_row(
                    t(L10nKey::SettingsInstallCliOnPath),
                    t(L10nKey::SettingsCommandLineDesc),
                    control,
                    cx,
                )
                .into_any_element()],
            cx,
        )
    }

    fn render_agent_hooks_group(&self, cx: &mut Context<Self>) -> AnyElement {
        let tk = Tk::of(cx);
        let Some(s) = self.settings.as_ref() else {
            return div().into_any_element();
        };
        let view = s.agent_hooks_states.clone();
        let note = s.agent_hooks_note.clone();
        let selected = s.agent_hooks_host;
        let query_input = s.agent_query.clone();
        let query = query_input.read(cx).value().trim().to_lowercase();
        let show_all = s.agent_show_all;
        let touched = s.agent_touched.clone();
        let busy = s.agent_busy.clone();
        let focused = s.focused_setting;
        let menu_open = s.menu.clone();

        // The machine the hooks below belong to.
        let machines = Self::settings_machines(cx);
        let offline = self.agent_hooks_offline_count(cx);
        let current = machines
            .iter()
            .find(|m| m.host == selected)
            .map(|m| m.label.clone())
            .unwrap_or_default();
        let rows: Vec<AgentHookRow> = match &view {
            AgentHooksView::Ready(rows) => rows.clone(),
            _ => Vec::new(),
        };
        let installed = rows
            .iter()
            .filter(|r| r.status() != HooksState::NotInstalled)
            .count();
        let mut entries = vec![MenuEntry::Heading(
            t(L10nKey::SettingsConnectedMachines).into(),
        )];
        for m in &machines {
            let host = m.host;
            entries.push(MenuEntry::Item {
                label: m.label.clone().into(),
                checked: host == selected,
                font: None,
                danger: false,
                trailing: (host == selected && matches!(view, AgentHooksView::Ready(_))).then(
                    || {
                        t_fmt(
                            L10nKey::SettingsInstalledCount,
                            &[("count", &installed.to_string())],
                        )
                        .into()
                    },
                ),
                on_pick: std::rc::Rc::new(move |this, _w, cx| {
                    if let Some(s) = this.settings.as_mut() {
                        s.agent_touched.clear();
                    }
                    this.select_agent_hooks_host(host, cx)
                }),
            });
        }
        if offline > 0 {
            entries.push(MenuEntry::Separator);
            entries.push(MenuEntry::Note(
                t_plural(L10nKey::SettingsOfflineMachines, offline, &[]).into(),
            ));
        }
        let machine_icon = Icon::new(if selected.is_local() {
            gpui::assets::IconName::Monitor
        } else {
            gpui::assets::IconName::Server
        })
        .size(px(12.))
        .text_color(tk.k5)
        .into_any_element();
        let machine = self.settings_dropdown(
            "agent-hooks-machine",
            current.clone(),
            Some(machine_icon),
            entries,
            cx,
        );
        let machine_desc = if selected.is_local() {
            t(L10nKey::SettingsMachineLocalDesc).to_string()
        } else {
            t_fmt(L10nKey::SettingsMachineRemoteDesc, &[("name", &current)])
        };
        let machine_row = h_flex()
            .min_h(px(52.))
            .py(px(12.))
            .gap(px(32.))
            .items_center()
            .justify_between()
            .child(
                v_flex()
                    .min_w_0()
                    .gap(px(2.))
                    .child(div().text_size(fs(13.)).child(t(L10nKey::SettingsMachine)))
                    .child(
                        div()
                            .text_size(fs(12.))
                            .line_height(px(17.))
                            .text_color(tk.k5)
                            .child(machine_desc),
                    ),
            )
            .child(machine)
            .into_any_element();

        let total = HookAgent::ALL.len();
        let toolbar = h_flex()
            .gap(px(12.))
            .items_center()
            .pt(px(10.))
            .pb(px(8.))
            .child(
                kit::search_field(&query_input, &tk)
                    .w(px(240.))
                    .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                        if ev.keystroke.key.as_str() == "escape" {
                            let input = this.settings.as_ref().map(|s| s.agent_query.clone());
                            if let Some(input) = input
                                && !input.read(cx).value().is_empty()
                            {
                                input.update(cx, |i, cx| i.set_value("", window, cx));
                                cx.stop_propagation();
                            }
                        }
                    })),
            )
            .child(div().flex_1())
            .when(matches!(view, AgentHooksView::Ready(_)), |r| {
                r.child(div().text_size(fs(12.)).text_color(tk.k45).child(t_fmt(
                    L10nKey::SettingsAgentsInstalledSummary,
                    &[
                        ("count", &installed.to_string()),
                        ("total", &total.to_string()),
                    ],
                )))
            })
            .into_any_element();

        let mut body: Vec<AnyElement> = vec![machine_row, toolbar];
        match &view {
            AgentHooksView::Loading => body.push(
                div()
                    .h(px(44.))
                    .flex()
                    .items_center()
                    .text_color(tk.k35)
                    .child(t(L10nKey::SettingsReadingAgentConfig))
                    .into_any_element(),
            ),
            AgentHooksView::Unavailable(reason) => body.push(
                div()
                    .py(px(12.))
                    .text_size(fs(12.5))
                    .text_color(tk.warn_text)
                    .child(reason.clone())
                    .into_any_element(),
            ),
            AgentHooksView::Ready(rows) => {
                let has = |r: &AgentHookRow| r.status() != HooksState::NotInstalled;
                let is_focused =
                    |r: &AgentHookRow| focused.is_some_and(|k| t(k) == r.agent().display_name());
                let mut list: Vec<&AgentHookRow> = rows
                    .iter()
                    .filter(|r| {
                        if !query.is_empty() {
                            return format!(
                                "{} {}",
                                r.agent().display_name(),
                                r.target.as_deref().unwrap()
                            )
                            .to_lowercase()
                            .contains(&query);
                        }
                        show_all || has(r) || touched.contains(&r.agent()) || is_focused(r)
                    })
                    .collect();
                let rank = |r: &AgentHookRow| match r.status() {
                    HooksState::Outdated => 0,
                    HooksState::Installed => 1,
                    HooksState::NotInstalled | HooksState::Unspecified => 2,
                };
                list.sort_by_key(|r| {
                    (
                        rank(r),
                        HookAgent::ALL
                            .iter()
                            .position(|a| *a == r.agent())
                            .unwrap_or(0),
                    )
                });
                let none = list.is_empty();
                let bounded = !query.is_empty() || show_all;
                let scroll = s.agent_list_scroll.clone();
                let mut col = v_flex().id("agent-hook-list-rows").when(bounded, |c| {
                    // Match the viewport's negative margin so controls keep
                    // their alignment, with room for the raised button shadow.
                    c.px(px(4.)).on_scroll(nested_list_wheel(scroll.clone()))
                });
                for (i, row) in list.into_iter().enumerate() {
                    let row_note = note
                        .as_ref()
                        .filter(|(a, _)| *a == row.agent())
                        .map(|(_, text)| text.clone());
                    col = col.child(self.render_agent_row(
                        i,
                        row,
                        busy.contains(&row.agent()),
                        row_note,
                        menu_open.as_deref(),
                        cx,
                    ));
                }
                body.push(
                    div()
                        .id("agent-hook-list")
                        .when(bounded, |c| {
                            c.mx(px(-4.))
                                .max_h(px(416.))
                                .overflow_y_scroll()
                                .track_scroll(&scroll)
                        })
                        .child(col)
                        .into_any_element(),
                );
                if none {
                    body.push(
                        div()
                            .h(px(44.))
                            .flex()
                            .items_center()
                            .text_color(tk.k35)
                            .child(if query.is_empty() {
                                t(L10nKey::SettingsNoAgentsInstalled).to_string()
                            } else {
                                t_fmt(L10nKey::SettingsNoAgentsMatch, &[("query", &query)])
                            })
                            .into_any_element(),
                    );
                }
                let rest = total - installed;
                if query.is_empty() && rest > 0 {
                    body.push(
                        h_flex()
                            .h(px(40.))
                            .gap(px(8.))
                            .items_center()
                            .text_size(fs(12.))
                            .text_color(tk.k45)
                            .when(!show_all, |r| {
                                r.child(t_plural(L10nKey::SettingsMoreAgents, rest, &[]))
                            })
                            .child(
                                kit::button(
                                    "agent-show-all",
                                    if show_all {
                                        t(L10nKey::SettingsShowInstalledOnly)
                                    } else {
                                        t(L10nKey::SettingsShowAll)
                                    },
                                    BtnKind::Link,
                                )
                                .on_click(cx.listener(
                                    |this, _, _w, cx| {
                                        if let Some(s) = this.settings.as_mut() {
                                            s.agent_show_all = !s.agent_show_all;
                                            s.agent_touched.clear();
                                        }
                                        cx.notify();
                                    },
                                )),
                            )
                            .into_any_element(),
                    );
                }
            }
        }

        self.settings_group(
            Some(t(L10nKey::SettingsAgentsIntro)),
            Some(t(L10nKey::SettingsAgentsIntroDesc).to_string()),
            body,
            cx,
        )
    }

    fn render_agent_row(
        &self,
        i: usize,
        row: &AgentHookRow,
        busy: bool,
        note: Option<String>,
        menu_open: Option<&str>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tk = Tk::of(cx);
        let agent = row.agent();
        let mark = agent;
        let (status, dot) = if busy {
            (Some(t(L10nKey::SettingsWorking)), tk.k3)
        } else {
            match row.status() {
                HooksState::Installed => (Some(t(L10nKey::SettingsStatusInstalled)), tk.ok),
                HooksState::Outdated => (Some(t(L10nKey::SettingsUpdateAvailable)), tk.warn),
                HooksState::NotInstalled | HooksState::Unspecified => (None, tk.k3),
            }
        };
        let action = (!busy)
            .then(|| match row.status() {
                HooksState::NotInstalled | HooksState::Unspecified => {
                    Some(t(L10nKey::SettingsInstall))
                }
                HooksState::Outdated => Some(t(L10nKey::SettingsUpdate)),
                HooksState::Installed => None,
            })
            .flatten();
        let has_menu = row.status() != HooksState::NotInstalled && !busy;
        let menu_id: SharedString = format!("agent-menu-{i}").into();
        let open = menu_open == Some(menu_id.as_ref());
        let local = self
            .settings
            .as_ref()
            .is_some_and(|s| s.agent_hooks_host.is_local());
        let target = row.target.clone().unwrap();
        let menu = has_menu.then(|| {
            let mut entries = vec![MenuEntry::item(
                t(L10nKey::SettingsReinstall),
                false,
                move |this, _w, cx| this.run_agent_hooks_action(agent, true, cx),
            )];
            if local {
                entries.push(MenuEntry::item(
                    t(L10nKey::SettingsRevealHookFile),
                    false,
                    move |_this, _w, cx| {
                        let path = crate::core::ssh::profile::expand_tilde(&target);
                        cx.reveal_path(&tty7_common::path::local_spelling(std::path::Path::new(
                            &path,
                        )));
                    },
                ));
            }
            entries.push(MenuEntry::Item {
                label: t(L10nKey::SettingsUninstall).into(),
                checked: false,
                font: None,
                danger: true,
                trailing: None,
                on_pick: std::rc::Rc::new(move |this, _w, cx| {
                    this.run_agent_hooks_action(agent, false, cx)
                }),
            });
            let toggle = menu_id.clone();
            div()
                .relative()
                .child(
                    div()
                        .id(ElementId::Name(SharedString::from(format!(
                            "{menu_id}-trigger"
                        ))))
                        .size(px(26.))
                        .rounded(px(6.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .when(open, |d| d.bg(tk.k05))
                        .hover(move |s| s.bg(tk.k05))
                        .child(
                            Icon::new(IconName::Ellipsis)
                                .size(px(12.))
                                .text_color(tk.k5),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.toggle_settings_menu(toggle.clone(), 0, false, window, cx)
                        })),
                )
                .when(open, |d| {
                    // Built only while open: the entries hold callbacks, and
                    // the panel is where they are wired to the rows.
                    d.child(kit::popover_below(
                        true,
                        4.,
                        self.settings_menu_panel(&menu_id, entries, cx)
                            .min_w(px(170.)),
                    ))
                })
        });

        v_flex()
            .id(SharedString::from(format!("agent-row-{i}")))
            .anchor_scroll(self.first_hit_anchor(agent.display_name(), cx))
            .child(
                h_flex()
                    .min_h(px(52.))
                    .py(px(8.))
                    .gap(px(12.))
                    .items_center()
                    .child(
                        div()
                            .size(px(20.))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(agent_display::agent_icon(mark, 18., tk.fg)),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap(px(2.))
                            .child(agent.display_name())
                            .child(
                                div()
                                    .font_family(cx.theme().mono_font_family.clone())
                                    .text_size(fs(11.5))
                                    .text_color(tk.k45)
                                    .truncate()
                                    .child(row.target.clone().unwrap()),
                            ),
                    )
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .gap(px(10.))
                            .items_center()
                            .when_some(status, |r, text| {
                                r.child(
                                    h_flex()
                                        .gap(px(6.))
                                        .items_center()
                                        .text_size(fs(12.))
                                        .text_color(tk.k5)
                                        .whitespace_nowrap()
                                        .child(div().size(px(6.)).rounded_full().bg(dot))
                                        .child(text),
                                )
                            })
                            .when_some(action, |r, label| {
                                r.child(
                                    kit::button(
                                        ("agent-hooks-install", i),
                                        label,
                                        BtnKind::Secondary,
                                    )
                                    .on_click(cx.listener(
                                        move |this, _, _w, cx| {
                                            this.run_agent_hooks_action(agent, true, cx)
                                        },
                                    )),
                                )
                            })
                            .children(menu),
                    ),
            )
            .when_some(note, |col, text| {
                col.child(
                    div()
                        .pl(px(32.))
                        .pb(px(8.))
                        .mt(px(-4.))
                        .text_size(fs(12.))
                        .line_height(px(17.))
                        .text_color(tk.k45)
                        .child(text),
                )
            })
            .into_any_element()
    }

    pub(crate) fn ensure_agent_hooks_loaded(&mut self, cx: &mut Context<Self>) {
        if self
            .settings
            .as_ref()
            .is_some_and(|s| s.section == SettingsSection::Agents)
        {
            self.load_agent_hooks_states(cx);
        }
    }

    pub(crate) fn settings_machines(cx: &mut App) -> Vec<crate::ui::settings::AgentHooksMachine> {
        use crate::ui::settings::AgentHooksMachine;
        let mut out = vec![AgentHooksMachine {
            host: crate::ui::host_ops::HostId::LOCAL,
            label: t(L10nKey::AppAgentHooksThisComputer).to_string(),
        }];
        let configured = crate::ui::remote_connect::available_hosts(cx);
        for id in crate::ui::host_registry::HostRegistry::ids(cx) {
            if id.is_local() {
                continue;
            }
            let label = configured
                .iter()
                .find(|h| h.target.host_id() == id)
                .map(|h| h.label.clone())
                .unwrap_or_else(|| t(L10nKey::AppAgentHooksRemoteMachine).to_string());
            out.push(AgentHooksMachine { host: id, label });
        }
        out
    }

    pub(crate) fn agent_hooks_offline_count(&self, cx: &mut App) -> usize {
        let connected = crate::ui::host_registry::HostRegistry::ids(cx);
        cx.global::<Config>()
            .ssh_profiles
            .iter()
            .filter(|p| {
                !connected
                    .contains(&crate::core::session::RemoteTarget::Profile { id: p.id }.host_id())
            })
            .count()
    }

    pub(crate) fn select_agent_hooks_host(
        &mut self,
        host: crate::ui::host_ops::HostId,
        cx: &mut Context<Self>,
    ) {
        if let Some(s) = self.settings.as_mut() {
            if s.agent_hooks_host == host {
                return;
            }
            s.agent_hooks_host = host;
            s.agent_hooks_note = None;
            s.agent_busy.clear();
        }
        self.load_agent_hooks_states(cx);
        cx.notify();
    }

    fn load_agent_hooks_states(&mut self, cx: &mut Context<Self>) {
        use crate::ui::settings::AgentHooksView;
        let Some(settings) = self.settings.as_mut() else {
            return;
        };
        if !settings.agent_busy.is_empty() {
            return;
        }
        settings.agent_hooks_states = AgentHooksView::Loading;
        settings.agent_hooks_seq += 1;
        let (host, seq) = (settings.agent_hooks_host, settings.agent_hooks_seq);
        let Some(client) = crate::ui::tree_sync::control_for(cx, host) else {
            self.settings.as_mut().unwrap().agent_hooks_states =
                AgentHooksView::Unavailable(t(L10nKey::AppAgentHooksOffline).to_string());
            cx.notify();
            return;
        };
        cx.spawn(async move |this, cx| {
            let rows = crate::core::server::runtime()
                .spawn(async move {
                    client
                        .rpc
                        .clone()
                        .list_hooks(tty7_client::v1::ListHooksRequest {})
                        .await
                        .map(|response| response.into_inner().hooks)
                })
                .await
                .unwrap_or_else(|error| Err(tonic::Status::internal(error.to_string())));
            let _ = this.update(cx, |this, cx| {
                if let Some(settings) = this.settings.as_mut()
                    && settings.agent_hooks_host == host
                    && settings.agent_hooks_seq == seq
                {
                    settings.agent_hooks_states = match rows {
                        Ok(rows) => AgentHooksView::Ready(rows),
                        Err(error) => AgentHooksView::Unavailable(error.to_string()),
                    };
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn run_agent_hooks_action(
        &mut self,
        agent: tty7_client::v1::AgentKind,
        install: bool,
        cx: &mut Context<Self>,
    ) {
        use tty7_client::v1::set_hook_response::Result as HookOutcome;
        let Some((host_id, seq)) = self
            .settings
            .as_ref()
            .map(|s| (s.agent_hooks_host, s.agent_hooks_seq))
        else {
            return;
        };
        let Some(client) = crate::ui::tree_sync::control_for(cx, host_id) else {
            if let Some(s) = self.settings.as_mut() {
                s.agent_hooks_states = crate::ui::settings::AgentHooksView::Unavailable(
                    t(L10nKey::AppAgentHooksOffline).to_string(),
                );
            }
            cx.notify();
            return;
        };

        if let Some(s) = self.settings.as_mut() {
            s.agent_busy.insert(agent);
            s.agent_touched.insert(agent);
        }
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = crate::core::server::runtime()
                .spawn(async move {
                    client
                        .rpc
                        .clone()
                        .set_hook(tty7_client::v1::SetHookRequest {
                            agent: Some(agent as i32),
                            installed: Some(install),
                        })
                        .await
                        .map(|response| response.into_inner())
                })
                .await
                .unwrap_or_else(|error| Err(tonic::Status::internal(error.to_string())));
            let _ = this.update(cx, |this, cx| {
                if let Some(s) = this.settings.as_mut().filter(|settings| {
                    settings.agent_hooks_host == host_id && settings.agent_hooks_seq == seq
                }) {
                    let result = result.map(|response| {
                        if let crate::ui::settings::AgentHooksView::Ready(rows) =
                            &mut s.agent_hooks_states
                        {
                            let hook = response.hook.unwrap();
                            if let Some(current) =
                                rows.iter_mut().find(|row| row.agent == hook.agent)
                            {
                                *current = hook;
                            } else {
                                rows.push(hook);
                            }
                        }
                        response.result.unwrap()
                    });
                    s.agent_busy.remove(&agent);
                    s.agent_hooks_note = match result {
                        Ok(HookOutcome::Installed(_) | HookOutcome::Removed(_)) => None,
                        Ok(HookOutcome::EnableFailed(error)) => Some(t_fmt(
                            L10nKey::AppAgentHooksInstalledCodexEnableFailed,
                            &[("error", &error)],
                        )),
                        Ok(HookOutcome::NoConfig(_)) => {
                            Some(t(L10nKey::AppAgentHooksNothingInstalled).to_string())
                        }
                        Ok(HookOutcome::NoHooks(_)) => {
                            Some(t(L10nKey::AppAgentHooksNoTty7Hooks).to_string())
                        }
                        Err(error) => Some(t_fmt(
                            if install {
                                L10nKey::AppAgentHooksInstallFailed
                            } else {
                                L10nKey::AppAgentHooksRemoveFailed
                            },
                            &[("error", &error.to_string())],
                        )),
                    }
                    .map(|message| (agent, message));
                }
                cx.notify();
            });
        })
        .detach();
    }
}
