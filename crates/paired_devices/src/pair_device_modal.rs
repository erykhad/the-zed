use anyhow::Result;
use gpui::{
    Bounds, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, Pixels, Subscription,
    WeakEntity, canvas, fill, point, size,
};
use qrcode::{EcLevel, QrCode};
use std::sync::Arc;
use ui::{Modal, ModalHeader, Section, prelude::*};
use util::ResultExt as _;
use workspace::{ModalView, Toast, Workspace, notifications::NotificationId};

use crate::{
    host::{Host, TailscaleSetup},
    pairing::{AuthKeyState, PAIRING_CODE_LIFETIME, PairingEvent, PairingSession, PairingState},
};

/// QR readers need a light border at least four modules wide.
const QUIET_ZONE_MODULES: usize = 4;

/// The Pair a Device dialog. It shows a QR code for the mobile app to scan,
/// and its pairing code works only while it's open.
pub struct PairDeviceModal {
    host: Entity<Host>,
    session: Result<Entity<PairingSession>, SharedString>,
    workspace: WeakEntity<Workspace>,
    focus_handle: FocusHandle,
    qr_code: Option<(String, Arc<QrModules>)>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<DismissEvent> for PairDeviceModal {}

impl ModalView for PairDeviceModal {}

impl Focusable for PairDeviceModal {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl PairDeviceModal {
    pub fn toggle(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
        let Some(host) = Host::global(cx) else {
            return;
        };
        let workspace_handle = cx.entity().downgrade();
        workspace.toggle_modal(window, cx, |window, cx| {
            Self::new(host, workspace_handle, window, cx)
        });
    }

    fn new(
        host: Entity<Host>,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let session = host
            .update(cx, |host, cx| host.start_pairing(cx))
            .map_err(|error| SharedString::from(format!("Couldn't start Pairing: {error:#}")));

        let mut subscriptions = vec![cx.observe(&host, |_, _, cx| cx.notify())];
        if let Ok(session) = &session {
            subscriptions.push(cx.observe(session, |_, _, cx| cx.notify()));
            subscriptions.push(cx.subscribe(session, |this, _, event, cx| match event {
                PairingEvent::Paired(device) => {
                    let message =
                        format!("Paired {}. It can now reach this computer.", device.name);
                    this.workspace
                        .update(cx, |workspace, cx| {
                            workspace.show_toast(
                                Toast::new(NotificationId::unique::<PairDeviceModal>(), message)
                                    .autohide(),
                                cx,
                            )
                        })
                        .log_err();
                    cx.emit(DismissEvent);
                }
            }));
        }

        let focus_handle = cx.focus_handle();
        focus_handle.focus(window, cx);
        Self {
            host,
            session,
            workspace,
            focus_handle,
            qr_code: None,
            _subscriptions: subscriptions,
        }
    }

    fn cancel(&mut self, _: &menu::Cancel, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn renew_code(&mut self, cx: &mut Context<Self>) {
        let Ok(session) = &self.session else {
            return;
        };
        let session = session.clone();
        if let Err(error) = self
            .host
            .update(cx, |host, cx| host.renew_pairing(&session, cx))
        {
            self.session = Err(format!("Couldn't create a new code: {error:#}").into());
            cx.notify();
        }
    }

    fn qr_modules(&mut self, payload_json: String) -> Result<Arc<QrModules>> {
        if let Some((cached_json, modules)) = &self.qr_code
            && *cached_json == payload_json
        {
            return Ok(modules.clone());
        }
        let code = QrCode::with_error_correction_level(payload_json.as_bytes(), EcLevel::M)?;
        let modules = Arc::new(QrModules {
            width: code.width(),
            dark: code
                .to_colors()
                .into_iter()
                .map(|color| color == qrcode::Color::Dark)
                .collect(),
        });
        self.qr_code = Some((payload_json, modules.clone()));
        Ok(modules)
    }

    fn render_body(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let session = match &self.session {
            Ok(session) => session.clone(),
            Err(error) => return render_message(error.clone(), Color::Error).into_any_element(),
        };

        match session.read(cx).state().clone() {
            PairingState::Waiting => {}
            PairingState::Pairing => {
                return render_message("Pairing…", Color::Muted).into_any_element();
            }
            PairingState::Paired(device) => {
                return render_message(format!("Paired {}.", device.name), Color::Success)
                    .into_any_element();
            }
            PairingState::Expired => {
                return v_flex()
                    .gap_2()
                    .child(render_message(
                        "This code has expired. Show a new one to pair a device.",
                        Color::Muted,
                    ))
                    .child(
                        Button::new("renew-pairing-code", "Show New Code")
                            .style(ButtonStyle::Filled)
                            .on_click(cx.listener(|this, _, _, cx| this.renew_code(cx))),
                    )
                    .into_any_element();
            }
            PairingState::Failed(error) => {
                return v_flex()
                    .gap_2()
                    .child(render_message(
                        format!("Pairing failed: {error}"),
                        Color::Error,
                    ))
                    .child(
                        Button::new("retry-pairing", "Try Again")
                            .style(ButtonStyle::Filled)
                            .on_click(cx.listener(|this, _, _, cx| this.renew_code(cx))),
                    )
                    .into_any_element();
            }
        }

        let payload = match self.host.read(cx).pairing_payload(&session, cx) {
            Ok(payload) => payload,
            Err(reason) => {
                let host = self.host.read(cx);
                let checking = host.is_checking_tailscale();
                let needs_setup = host.tailscale_setup() == TailscaleSetup::NotSetUp
                    || *session.read(cx).auth_key() == AuthKeyState::NotSetUp;
                return v_flex()
                    .gap_2()
                    .child(render_message(reason, Color::Muted))
                    .child(
                        h_flex()
                            .gap_2()
                            .when(needs_setup, |this| {
                                this.child(
                                    Button::new("open-paired-devices-settings", "Open Settings")
                                        .style(ButtonStyle::Filled)
                                        .on_click(|_, window, cx| {
                                            window.dispatch_action(
                                                Box::new(zed_actions::OpenSettingsAt {
                                                    path: zed_actions::PAIRED_DEVICES_SETTINGS_PATH
                                                        .to_string(),
                                                    target: None,
                                                }),
                                                cx,
                                            )
                                        }),
                                )
                            })
                            .child(
                                Button::new("check-tailscale-again", "Check Again")
                                    .disabled(checking)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.host.update(cx, |host, cx| {
                                            host.refresh_tailscale_status(cx);
                                            host.retry_auth_key(&session, cx);
                                        })
                                    })),
                            ),
                    )
                    .into_any_element();
            }
        };

        let address = format!(
            "{} · {}:{}",
            payload.host_name, payload.tailnet_ipv4, payload.port
        );
        let qr_code = serde_json::to_string(&payload)
            .map_err(anyhow::Error::from)
            .and_then(|payload_json| self.qr_modules(payload_json));
        let qr_code = match qr_code {
            Ok(modules) => render_qr_code(modules).into_any_element(),
            Err(error) => render_message(
                format!("Couldn't draw the QR code: {error:#}"),
                Color::Error,
            )
            .into_any_element(),
        };

        v_flex()
            .gap_3()
            .items_center()
            .child(qr_code)
            .child(
                v_flex()
                    .gap_1()
                    .items_center()
                    .child(Label::new("Scan this code with the mobile app."))
                    .child(
                        Label::new(format!(
                            "The code works once, for {} minutes, while this dialog is open.",
                            PAIRING_CODE_LIFETIME.as_secs() / 60
                        ))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                    )
                    .child(
                        Label::new(address)
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
            )
            .into_any_element()
    }
}

impl Render for PairDeviceModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = self.render_body(cx);
        v_flex()
            .key_context("PairDeviceModal")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::cancel))
            .elevation_3(cx)
            .w(rems(26.))
            .child(
                Modal::new("pair-device", None)
                    .header(
                        ModalHeader::new()
                            .headline("Pair a Device")
                            .show_dismiss_button(true),
                    )
                    .section(Section::new().child(body)),
            )
    }
}

fn render_message(message: impl Into<SharedString>, color: Color) -> impl IntoElement {
    div()
        .w_full()
        .py_2()
        .child(Label::new(message).color(color))
}

struct QrModules {
    width: usize,
    /// Row-major, `width * width` entries.
    dark: Vec<bool>,
}

fn render_qr_code(modules: Arc<QrModules>) -> impl IntoElement {
    // Always dark on light, whatever the theme: scanners expect it.
    div().size(px(232.)).flex_none().child(
        canvas(
            |_, _, _| {},
            move |bounds, _, window, _| paint_qr_code(&modules, bounds, window),
        )
        .size_full(),
    )
}

fn paint_qr_code(modules: &QrModules, bounds: Bounds<Pixels>, window: &mut Window) {
    if modules.width == 0 {
        return;
    }
    let scale_factor = window.scale_factor();
    let modules_across = modules.width + 2 * QUIET_ZONE_MODULES;
    let available = f32::from(bounds.size.width.min(bounds.size.height)) * scale_factor;
    // Whole device pixels per module keep the edges between modules sharp.
    let module_device_pixels = (available / modules_across as f32).floor().max(1.);
    let module = px(module_device_pixels / scale_factor);
    let code_size = module * modules_across as f32;
    let snap = |value: Pixels| px((f32::from(value) * scale_factor).round() / scale_factor);
    let origin = point(
        snap(bounds.origin.x + (bounds.size.width - code_size) / 2.),
        snap(bounds.origin.y + (bounds.size.height - code_size) / 2.),
    );

    window.paint_quad(fill(
        Bounds::new(origin, size(code_size, code_size)),
        gpui::white(),
    ));
    for (row, row_modules) in modules.dark.chunks(modules.width).enumerate() {
        // One quad per run of dark modules rather than one per module.
        let mut column = 0;
        while column < row_modules.len() {
            if !row_modules[column] {
                column += 1;
                continue;
            }
            let run_start = column;
            while column < row_modules.len() && row_modules[column] {
                column += 1;
            }
            let run_origin = origin
                + point(
                    module * (run_start + QUIET_ZONE_MODULES) as f32,
                    module * (row + QUIET_ZONE_MODULES) as f32,
                );
            window.paint_quad(fill(
                Bounds::new(
                    run_origin,
                    size(module * (column - run_start) as f32, module),
                ),
                gpui::black(),
            ));
        }
    }
}
