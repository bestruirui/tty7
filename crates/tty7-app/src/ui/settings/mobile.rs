//! Settings → Mobile: switching phone access on, pairing a phone, and the
//! phones already paired.
//!
//! Everything this page shows or changes about phone access goes through the
//! selected server's control interface, for both local and remote machines.

use std::io::Cursor;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tty7_client::v1::remote_access_status::Status;
use tty7_client::v1::*;

use super::kit::{self, BtnKind, Tk, fs};
use super::shell::MenuEntry;
use super::*;
use crate::ui::host_ops::HostId;

/// How long a pairing code on screen stays good.
const PAIR_TTL: Duration = Duration::from_secs(600);
const QR_SIZE: f32 = 208.;

/// A pairing code on screen.
pub(crate) struct Pairing {
    code: String,
    /// The offer's secret, to ask the server whether it is still open.
    secret: String,
    qr: Option<Arc<gpui::Image>>,
    /// The phones paired before this code was made, to tell the new one by.
    before: Vec<String>,
    until: Instant,
    /// The code no longer pairs. It stays on screen, marked so, until it is
    /// replaced or dismissed: a code that vanishes by itself leaves whoever
    /// was about to scan it wondering where it went.
    spent: Option<Spent>,
}

#[derive(Clone, Copy)]
enum Spent {
    Expired,
    /// A phone tried it and it did not pair — mistyped, or the connection
    /// dropped. Any attempt closes an offer.
    Tried,
    /// Something else opened a newer offer, which replaces this one.
    Replaced,
}

/// Minutes and seconds, for the time a code has left.
fn countdown(left: Duration) -> String {
    let secs = left.as_secs();
    format!("{}:{:02}", secs / 60, secs % 60)
}

/// What the switch shows: whether phones can actually reach this machine,
/// not merely whether they were asked to be allowed.
enum Access {
    Off,
    Starting,
    On,
    /// Asked for, and the daemon could not start it: shown off, with why.
    Failed(String),
}

fn access(status: Option<&(bool, Status)>, starting: bool) -> Access {
    if starting {
        return Access::Starting;
    }
    match status {
        Some((_, Status::Running(_))) => Access::On,
        Some((_, Status::Failed(failed))) => Access::Failed(failed.error.clone().unwrap()),
        Some((false, _)) => Access::Off,
        // The server has not started it yet, or its status reply is still pending.
        _ => Access::Starting,
    }
}

/// The code as a QR image: dark modules on white with a quiet zone, whatever
/// the theme, since that is what a phone's camera reads.
fn qr_image(code: &str) -> Option<Arc<gpui::Image>> {
    let qr =
        qrcode::QrCode::with_error_correction_level(code.as_bytes(), qrcode::EcLevel::L).ok()?;
    let width = qr.width();
    let (quiet, scale) = (2, 8);
    let side = ((width + 2 * quiet) * scale) as u32;
    let mut img = image::GrayImage::from_pixel(side, side, image::Luma([255]));
    for (i, color) in qr.to_colors().iter().enumerate() {
        if *color != qrcode::Color::Dark {
            continue;
        }
        let (x0, y0) = ((i % width + quiet) * scale, (i / width + quiet) * scale);
        for y in y0..y0 + scale {
            for x in x0..x0 + scale {
                img.put_pixel(x as u32, y as u32, image::Luma([0]));
            }
        }
    }
    let mut png = Vec::new();
    image::DynamicImage::ImageLuma8(img)
        .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
        .ok()?;
    Some(Arc::new(gpui::Image::from_bytes(
        gpui::ImageFormat::Png,
        png,
    )))
}

impl Tty7App {
    pub(crate) fn mobile_state_changed(
        &mut self,
        host: HostId,
        state: &RemoteAccessState,
        cx: &mut Context<Self>,
    ) {
        let Some(settings) = self
            .settings
            .as_mut()
            .filter(|settings| settings.mobile_host == host)
        else {
            return;
        };
        settings.mobile_status = Some((
            state.enabled,
            state.status.as_ref().unwrap().status.clone().unwrap(),
        ));
        settings.mobile_devices = state.devices.clone();
        if let Some(pairing) = &mut settings.mobile_pairing {
            if let Some(device) = state
                .devices
                .iter()
                .find(|device| !pairing.before.contains(device.id.as_ref().unwrap()))
            {
                settings.mobile_paired = device.name.clone();
                settings.mobile_pairing = None;
            } else if state.pairing.as_deref() != Some(&pairing.secret) {
                pairing.spent = Some(if Instant::now() >= pairing.until {
                    Spent::Expired
                } else if state.pairing.is_some() {
                    Spent::Replaced
                } else {
                    Spent::Tried
                });
            }
        }
        cx.notify();
    }
    pub(crate) fn ensure_mobile_loaded(&mut self, cx: &mut Context<Self>) {
        let Some(settings) = self
            .settings
            .as_ref()
            .filter(|settings| settings.mobile_status.is_none())
        else {
            return;
        };
        let host = settings.mobile_host;
        let Some(connection) = crate::ui::host_registry::HostRegistry::lookup(cx, host) else {
            return;
        };
        let state = connection.state.read().unwrap().access.clone().unwrap();
        self.mobile_state_changed(host, &state, cx);
    }
    fn select_mobile_host(&mut self, host: HostId, cx: &mut Context<Self>) {
        self.close_mobile_pairing(cx);
        if let Some(settings) = self.settings.as_mut() {
            settings.mobile_host = host;
            settings.mobile_status = None;
            settings.mobile_devices.clear();
            settings.mobile_error = None;
            settings.mobile_starting = false;
            settings.mobile_pair_pending = false;
        }
        self.ensure_mobile_loaded(cx);
        cx.notify();
    }
    pub(crate) fn set_mobile_access(&mut self, on: bool, cx: &mut Context<Self>) {
        let Some(host) = self.settings.as_ref().map(|settings| settings.mobile_host) else {
            return;
        };
        let Some(client) = crate::ui::tree_sync::control_for(cx, host) else {
            return;
        };
        self.settings.as_mut().unwrap().mobile_starting = true;
        let request = crate::core::server::runtime().spawn(async move {
            client
                .rpc
                .clone()
                .set_remote_access_enabled(SetRemoteAccessEnabledRequest { enabled: Some(on) })
                .await
                .map(|response| response.into_inner())
        });
        cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| {
                let Some(settings) = this
                    .settings
                    .as_mut()
                    .filter(|settings| settings.mobile_host == host)
                else {
                    return;
                };
                settings.mobile_starting = false;
                match result {
                    Ok(Ok(state)) => this.mobile_state_changed(host, &state, cx),
                    result => {
                        if let Some(settings) = this.settings.as_mut() {
                            settings.mobile_error = Some(format!("{result:?}"));
                        }
                        cx.notify();
                    }
                }
            });
        })
        .detach();
        cx.notify();
    }
    fn start_mobile_pairing(&mut self, cx: &mut Context<Self>) {
        let Some(settings) = self.settings.as_mut() else {
            return;
        };
        if settings.mobile_pair_pending {
            return;
        }
        let host = settings.mobile_host;
        let before = settings
            .mobile_devices
            .iter()
            .map(|device| device.id.clone().unwrap())
            .collect();
        let Some(client) = crate::ui::tree_sync::control_for(cx, host) else {
            return;
        };
        self.settings.as_mut().unwrap().mobile_pair_pending = true;
        let request = crate::core::server::runtime().spawn(async move {
            client
                .rpc
                .clone()
                .create_pairing(CreatePairingRequest {})
                .await
                .map(|response| response.into_inner())
        });
        cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| {
                let Some(settings) = this
                    .settings
                    .as_mut()
                    .filter(|settings| settings.mobile_host == host)
                else {
                    return;
                };
                settings.mobile_pair_pending = false;
                match result {
                    Ok(Ok(info)) => {
                        let code = tty7_client::pairing::encode(&info);
                        settings.mobile_pairing = Some(Pairing {
                            qr: qr_image(&code),
                            code,
                            secret: info.secret.unwrap(),
                            before,
                            until: Instant::now() + PAIR_TTL,
                            spent: None,
                        });
                        settings.mobile_paired = None;
                        settings.mobile_copied = false;
                    }
                    result => settings.mobile_error = Some(format!("{result:?}")),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
    fn close_mobile_pairing(&mut self, cx: &mut Context<Self>) {
        let Some(settings) = self.settings.as_mut() else {
            return;
        };
        let host = settings.mobile_host;
        let Some(pairing) = settings.mobile_pairing.take() else {
            return;
        };
        if let Some(client) = crate::ui::tree_sync::control_for(cx, host) {
            crate::core::server::runtime().spawn(async move {
                if let Err(error) = client
                    .rpc
                    .clone()
                    .cancel_pairing(CancelPairingRequest {
                        secret: Some(pairing.secret),
                    })
                    .await
                {
                    log::warn!("pairing cancellation failed: {error}");
                }
            });
        }
        cx.notify();
    }
    fn unpair_mobile_device(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(host) = self.settings.as_ref().map(|settings| settings.mobile_host) else {
            return;
        };
        let Some(client) = crate::ui::tree_sync::control_for(cx, host) else {
            return;
        };
        let request = crate::core::server::runtime().spawn(async move {
            client
                .rpc
                .clone()
                .revoke_device(RevokeDeviceRequest {
                    device_id: Some(id),
                })
                .await
                .map(|response| response.into_inner())
        });
        cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(Ok(state)) => this.mobile_state_changed(host, &state, cx),
                result => {
                    if let Some(settings) = this
                        .settings
                        .as_mut()
                        .filter(|settings| settings.mobile_host == host)
                    {
                        settings.mobile_error = Some(format!("{result:?}"));
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn render_settings_mobile(&self, cx: &mut Context<Self>) -> AnyElement {
        let tk = Tk::of(cx);
        let host = self
            .settings
            .as_ref()
            .map_or(HostId::LOCAL, |s| s.mobile_host);
        let starting = self.settings.as_ref().is_some_and(|s| s.mobile_starting);
        let access = access(
            self.settings
                .as_ref()
                .and_then(|s| s.mobile_status.as_ref()),
            starting,
        );
        let serving = matches!(access, Access::On);
        let pending = self
            .settings
            .as_ref()
            .is_some_and(|s| s.mobile_pair_pending);
        let devices = self
            .settings
            .as_ref()
            .map(|s| s.mobile_devices.clone())
            .unwrap_or_default();
        let mut machines = vec![(HostId::LOCAL, t(L10nKey::SwitcherThisComputer).to_string())];
        let configured = crate::ui::remote_connect::available_hosts(cx);
        for id in crate::ui::host_registry::HostRegistry::ids(cx) {
            if id.is_local() {
                continue;
            }
            let label = configured
                .iter()
                .find(|host| host.target.host_id() == id)
                .map(|host| host.label.clone())
                .unwrap_or_else(|| t(L10nKey::RemoteProfileGone).to_string());
            machines.push((id, label));
        }
        let current = machines
            .iter()
            .find(|(machine, _)| *machine == host)
            .map(|(_, label)| label.clone())
            .unwrap_or_default();
        let entries = machines
            .into_iter()
            .map(|(selected, label)| {
                MenuEntry::item(label, selected == host, move |this, _, cx| {
                    this.select_mobile_host(selected, cx);
                })
            })
            .collect();
        let selector = self.settings_dropdown("mobile-machine", current, None, entries, cx);
        let machine_group = self.settings_group(
            None,
            None,
            [self
                .settings_row(t(L10nKey::SettingsMobileMachine), "", selector, cx)
                .into_any_element()],
            cx,
        );

        let switch = kit::switch("mobile-access")
            .checked(matches!(access, Access::On | Access::Starting))
            .disabled(matches!(access, Access::Starting))
            .on_click(cx.listener(|this, on: &bool, _, cx| this.set_mobile_access(*on, cx)))
            .into_any_element();
        let access_desc = match &access {
            Access::Off | Access::On => t(L10nKey::SettingsMobileAccessDesc).to_string(),
            Access::Starting => t(L10nKey::SettingsMobileStatusStarting).to_string(),
            Access::Failed(error) => {
                t_fmt(L10nKey::SettingsMobileStatusFailed, &[("error", error)])
            }
        };

        let pairing = self
            .settings
            .as_ref()
            .and_then(|s| s.mobile_pairing.as_ref());
        // Only while that phone is still on the list: unpairing it left
        // "Paired with probe." above an empty "No phones paired yet."
        let paired = self
            .settings
            .as_ref()
            .and_then(|s| s.mobile_paired.clone())
            .filter(|name| devices.iter().any(|d| d.name.as_ref() == Some(name)));
        // A spent code carries its own "New code" beside the reason it is
        // spent; a second one up here would be the same button twice.
        let pair_button = if pairing.is_some_and(|p| p.spent.is_some()) {
            div().into_any_element()
        } else {
            self.settings_button(
                "mobile-pair",
                if pairing.is_some() {
                    t(L10nKey::SettingsMobileNewCode)
                } else {
                    t(L10nKey::SettingsMobileShowCode)
                },
                cx,
                |this, _, cx| this.start_mobile_pairing(cx),
            )
            .disabled(!serving || pending)
            .into_any_element()
        };
        let pair_desc = match (serving, &paired) {
            (_, Some(name)) => t_fmt(L10nKey::SettingsMobilePaired, &[("name", name)]),
            (true, None) => t(L10nKey::SettingsMobilePairDesc).to_string(),
            (false, None) => t(L10nKey::SettingsMobilePairNeedsAccess).to_string(),
        };

        let access_group = self.settings_group(
            None,
            None,
            [self
                .settings_row(t(L10nKey::SettingsMobileAccess), access_desc, switch, cx)
                .into_any_element()],
            cx,
        );

        let mut pair_rows = vec![
            self.settings_row(t(L10nKey::SettingsMobilePair), pair_desc, pair_button, cx)
                .into_any_element(),
        ];
        if let Some(pairing) = pairing {
            pair_rows.push(self.render_mobile_pairing(pairing, &tk, cx));
        }
        let pair_group = self.settings_group(None, None, pair_rows, cx);

        let phone_rows: Vec<AnyElement> = if devices.is_empty() {
            vec![
                div()
                    .py(px(10.))
                    .text_size(fs(13.))
                    .text_color(tk.k5)
                    .child(t(L10nKey::SettingsMobileNoPhones))
                    .into_any_element(),
            ]
        } else {
            devices
                .into_iter()
                .map(|device| {
                    let id = device.id.clone().unwrap();
                    let unpair =
                        kit::button(
                            SharedString::from(format!(
                                "mobile-unpair-{}",
                                device.id.as_ref().unwrap()
                            )),
                            t(L10nKey::SettingsMobileUnpair),
                            BtnKind::Danger,
                        )
                        .on_click(cx.listener(move |this, _, _w, cx| {
                            this.unpair_mobile_device(id.clone(), cx)
                        }))
                        .into_any_element();
                    self.settings_row(
                        device.name.unwrap(),
                        device
                            .id
                            .as_ref()
                            .unwrap()
                            .chars()
                            .take(12)
                            .collect::<String>(),
                        unpair,
                        cx,
                    )
                    .into_any_element()
                })
                .collect()
        };
        let phones_group =
            self.settings_group(Some(t(L10nKey::SettingsMobilePhones)), None, phone_rows, cx);

        let mut groups = vec![machine_group, access_group, pair_group, phones_group];
        if let Some(error) = self.settings.as_ref().and_then(|s| s.mobile_error.as_ref()) {
            groups.push(
                div()
                    .text_size(fs(13.))
                    .text_color(tk.k5)
                    .child(error.clone())
                    .into_any_element(),
            );
        }
        Self::settings_page(groups)
    }

    fn render_mobile_pairing(
        &self,
        pairing: &Pairing,
        tk: &Tk,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let copied = self.settings.as_ref().is_some_and(|s| s.mobile_copied);
        let code = pairing.code.clone();
        let close = kit::button(
            "mobile-pair-cancel",
            t(if pairing.spent.is_some() {
                L10nKey::Close
            } else {
                L10nKey::Cancel
            }),
            BtnKind::Link,
        )
        .on_click(cx.listener(|this, _, _w, cx| this.close_mobile_pairing(cx)))
        .into_any_element();

        let qr = match &pairing.qr {
            Some(image) => gpui::img(image.clone())
                .size(px(QR_SIZE))
                .into_any_element(),
            None => div().size(px(QR_SIZE)).into_any_element(),
        };
        let side = v_flex().flex_1().min_w_0().gap(px(12.));
        let side = match pairing.spent {
            // What happened, and the one way on from it.
            Some(spent) => {
                let renew = kit::button(
                    "mobile-pair-renew",
                    t(L10nKey::SettingsMobileNewCode),
                    BtnKind::Primary,
                )
                .disabled(
                    self.settings
                        .as_ref()
                        .is_some_and(|s| s.mobile_pair_pending),
                )
                .on_click(cx.listener(|this, _, _w, cx| this.start_mobile_pairing(cx)))
                .into_any_element();
                side.child(
                    div()
                        .text_size(fs(13.))
                        .text_color(tk.fg)
                        .child(t(match spent {
                            Spent::Expired => L10nKey::SettingsMobilePairExpired,
                            Spent::Tried => L10nKey::SettingsMobilePairTried,
                            Spent::Replaced => L10nKey::SettingsMobilePairReplaced,
                        })),
                )
                .child(
                    h_flex()
                        .gap(px(12.))
                        .items_center()
                        .child(renew)
                        .child(close),
                )
            }
            None => {
                let copy = kit::button(
                    "mobile-copy-code",
                    if copied {
                        t(L10nKey::SettingsCopied)
                    } else {
                        t(L10nKey::SettingsMobileCopyCode)
                    },
                    BtnKind::Secondary,
                )
                .on_click(cx.listener(move |this, _, _w, cx| {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(code.clone()));
                    if let Some(s) = this.settings.as_mut() {
                        s.mobile_copied = true;
                    }
                    cx.notify();
                    cx.spawn(async move |this, cx| {
                        smol::Timer::after(Duration::from_millis(1500)).await;
                        let _ = this.update(cx, |this, cx| {
                            if let Some(s) = this.settings.as_mut() {
                                s.mobile_copied = false;
                                cx.notify();
                            }
                        });
                    })
                    .detach();
                }))
                .into_any_element();
                let left = pairing.until.saturating_duration_since(Instant::now());
                side.child(
                    div()
                        .text_size(fs(13.))
                        .text_color(tk.fg)
                        .child(t(L10nKey::SettingsMobilePairScan)),
                )
                .child(
                    div()
                        .p(px(8.))
                        .rounded(px(6.))
                        .bg(tk.k04)
                        .text_size(fs(11.))
                        .font_family(cx.theme().mono_font_family.clone())
                        .text_color(tk.k6)
                        .line_clamp(3)
                        .text_ellipsis()
                        .child(pairing.code.clone()),
                )
                .child(
                    h_flex()
                        .gap(px(12.))
                        .items_center()
                        .child(copy)
                        .child(close),
                )
                .child(div().text_size(fs(12.)).text_color(tk.k5).child(t_fmt(
                    L10nKey::SettingsMobilePairValid,
                    &[("time", &countdown(left))],
                )))
            }
        };

        h_flex()
            .id("mobile-pairing")
            .mt(px(12.))
            .gap(px(24.))
            .items_start()
            // White whatever the theme: a camera reads dark on light. Faded
            // once spent, so nobody scans a code that will be refused.
            .child(
                div()
                    .flex_none()
                    .p(px(8.))
                    .rounded(px(12.))
                    .bg(gpui::white())
                    .border_1()
                    .border_color(tk.k08)
                    .when(pairing.spent.is_some(), |d| d.opacity(0.15))
                    .child(qr),
            )
            .child(side)
            .into_any_element()
    }
}
