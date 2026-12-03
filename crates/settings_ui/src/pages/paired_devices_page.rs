use editor::Editor;
use gpui::{Entity, PromptLevel, ScrollHandle, prelude::*};
use paired_devices::{
    ACCESS_CONTROLS_URL, Host, ListenerState, OAUTH_CLIENT_SCOPES, PAIRED_DEVICE_TAG,
    PairDeviceModal, PairedDevice, TRUST_CREDENTIALS_URL, TailscaleSetup, TailscaleStatus,
    tailnet_policy_snippet,
};
use time::{OffsetDateTime, UtcOffset};
use time_format::TimestampFormat;
use ui::{CopyButton, Divider, Tooltip, prelude::*};
use util::ResultExt as _;
use workspace::{MultiWorkspace, notifications::DetachAndPromptErr as _};

use crate::{
    SettingField, SettingItem, SettingsPageItem, SettingsWindow, USER,
    components::SettingsSectionHeader,
};

pub(crate) fn render_paired_devices_page(
    settings_window: &SettingsWindow,
    scroll_handle: &ScrollHandle,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let Some(host) = Host::global(cx) else {
        return v_flex()
            .id("paired-devices-page")
            .size_full()
            .pt_2p5()
            .px_8()
            .child(Label::new("Paired Devices aren't available in this build.").color(Color::Muted))
            .into_any_element();
    };

    let port_setting = render_port_setting(settings_window, window, cx);

    v_flex()
        .id("paired-devices-page")
        .size_full()
        .pt_2p5()
        .pb_16()
        .overflow_y_scroll()
        .track_scroll(scroll_handle)
        .child(
            v_flex()
                .w_full()
                .px_8()
                .gap_6()
                .child(
                    Label::new(
                        "Control this computer's agent Threads from your phone over your own tailnet. The phone needs the mobile app.",
                    )
                    .color(Color::Muted),
                )
                .child(render_tailscale_section(&host, cx))
                .child(Divider::horizontal())
                .child(render_setup_section(&host, cx))
                .child(Divider::horizontal())
                .child(render_devices_section(settings_window, &host, cx))
                .child(Divider::horizontal()),
        )
        .child(port_setting)
        .into_any_element()
}

fn render_tailscale_section(
    host: &Entity<Host>,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let host_state = host.read(cx);
    let checking = host_state.is_checking_tailscale();
    let (icon, icon_color, status, details): (IconName, Color, SharedString, Option<SharedString>) =
        match host_state.tailscale_status() {
            None => (
                IconName::ArrowCircle,
                Color::Muted,
                "Checking Tailscale on this computer…".into(),
                None,
            ),
            Some(Ok(TailscaleStatus::Running(identity))) => {
                let address = match &identity.magic_dns_name {
                    Some(magic_dns_name) => format!(
                        "This computer is {} ({}) on your tailnet.",
                        magic_dns_name, identity.ipv4
                    ),
                    None => format!("This computer's tailnet address is {}.", identity.ipv4),
                };
                (
                    IconName::Check,
                    Color::Success,
                    "Tailscale is running and signed in.".into(),
                    Some(address.into()),
                )
            }
            Some(_) => (
                IconName::Warning,
                Color::Warning,
                host_state
                    .pairing_blocker()
                    .unwrap_or_else(|| "Tailscale isn't ready.".into()),
                None,
            ),
        };
    let listener = match (host_state.tailscale_status(), host_state.listener_state()) {
        (Some(Ok(TailscaleStatus::Running(identity))), ListenerState::Off) => Some((
            SharedString::from(format!(
                "Zed listens on {}:{} only while a device is paired or the Pair a Device dialog is open.",
                identity.ipv4,
                host_state.port()
            )),
            Color::Muted,
        )),
        (_, ListenerState::Starting(address)) => Some((
            format!("Starting to listen on {address}…").into(),
            Color::Muted,
        )),
        (_, ListenerState::Listening(address)) => Some((
            format!("Zed is listening for Paired Devices on {address}.").into(),
            Color::Muted,
        )),
        (_, ListenerState::Failed { address, error }) => Some((
            format!("Zed couldn't listen on {address}: {error}").into(),
            Color::Error,
        )),
        _ => None,
    };

    v_flex()
        .gap_4()
        .child(SettingsSectionHeader::new("Tailscale").no_padding(true))
        .child(
            h_flex()
                .w_full()
                .gap_2()
                .justify_between()
                .child(
                    h_flex()
                        .gap_2()
                        .items_start()
                        .child(Icon::new(icon).color(icon_color).size(IconSize::Small))
                        .child(
                            v_flex()
                                .gap_0p5()
                                .child(Label::new(status))
                                .when_some(details, |this, details| {
                                    this.child(
                                        Label::new(details)
                                            .size(LabelSize::Small)
                                            .color(Color::Muted),
                                    )
                                })
                                .when_some(listener, |this, (message, color)| {
                                    this.child(
                                        Label::new(message).size(LabelSize::Small).color(color),
                                    )
                                }),
                        ),
                )
                .child(
                    Button::new("check-tailscale", "Check Again")
                        .tab_index(0isize)
                        .disabled(checking)
                        .on_click({
                            let host = host.clone();
                            move |_, _, cx| {
                                host.update(cx, |host, cx| host.refresh_tailscale_status(cx))
                            }
                        }),
                ),
        )
}

fn render_setup_section(host: &Entity<Host>, cx: &mut Context<SettingsWindow>) -> impl IntoElement {
    let host_state = host.read(cx);
    let host_ipv4 = match host_state.tailscale_status() {
        Some(Ok(TailscaleStatus::Running(identity))) => Some(identity.ipv4),
        _ => None,
    };
    let snippet = SharedString::from(tailnet_policy_snippet(host_ipv4, host_state.port()));
    let scopes = OAUTH_CLIENT_SCOPES
        .iter()
        .map(|scope| format!("`{scope}`"))
        .collect::<Vec<_>>()
        .join(" and ");
    let colors = cx.theme().colors();

    v_flex()
        .gap_4()
        .child(SettingsSectionHeader::new("Tailscale Setup").no_padding(true))
        .child(
            Label::new(
                "Pairing adds the phone to your tailnet with a single-use key, so the phone doesn't need the Tailscale app. Zed creates those keys, and removes revoked phones from your tailnet, with an OAuth client you create once.",
            )
            .size(LabelSize::Small)
            .color(Color::Muted),
        )
        .child(render_setup_step(
            "1. Allow Paired Devices in your tailnet policy",
            format!(
                "Add these entries to your tailnet policy file, merging them into any tagOwners and grants it already has. They declare the tag {PAIRED_DEVICE_TAG} and let it reach only Zed on this computer. The rule restricts nothing until you remove the default rule that allows all traffic."
            ),
            Button::new("open-tailscale-access-controls", "Open Access Controls")
                .tab_index(0isize)
                .end_icon(Icon::new(IconName::ArrowUpRight).size(IconSize::Small))
                .on_click(|_, _, cx| cx.open_url(ACCESS_CONTROLS_URL)),
        ))
        .child(
            h_flex()
                .w_full()
                .p_2()
                .gap_2()
                .items_start()
                .justify_between()
                .rounded_md()
                .border_1()
                .border_color(colors.border_variant)
                .bg(colors.editor_background)
                .child(
                    Label::new(snippet.clone())
                        .size(LabelSize::Small)
                        .buffer_font(cx),
                )
                .child(CopyButton::new("copy-tailnet-policy-snippet", snippet)),
        )
        .child(render_setup_step(
            "2. Create an OAuth client",
            format!(
                "On Tailscale's Trust credentials page, add an OAuth credential. Give it write access to the {scopes} scopes, and choose the tag {PAIRED_DEVICE_TAG}. The tag must be in your policy first."
            ),
            Button::new("open-tailscale-trust-credentials", "Open Trust Credentials")
                .tab_index(0isize)
                .end_icon(Icon::new(IconName::ArrowUpRight).size(IconSize::Small))
                .on_click(|_, _, cx| cx.open_url(TRUST_CREDENTIALS_URL)),
        ))
        .child(
            v_flex()
                .gap_2()
                .child(
                    v_flex()
                        .gap_0p5()
                        .child(Label::new("3. Enter the client's ID and secret"))
                        .child(
                            Label::new(
                                "Zed keeps them in your operating system's credential store, never in settings files, and checks them by creating a key and deleting it.",
                            )
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                        ),
                )
                .child(OAuthClientForm { host: host.clone() }),
        )
}

fn render_setup_step(title: &'static str, description: String, button: Button) -> impl IntoElement {
    h_flex()
        .w_full()
        .gap_4()
        .justify_between()
        .child(
            v_flex().min_w_0().gap_0p5().child(Label::new(title)).child(
                Label::new(description)
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            ),
        )
        .child(button)
}

/// The OAuth client's ID and secret. The fields' editors live only while
/// the form is shown, so a saved secret doesn't linger in memory.
#[derive(IntoElement)]
struct OAuthClientForm {
    host: Entity<Host>,
}

impl RenderOnce for OAuthClientForm {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let host = self.host;
        let host_state = host.read(cx);
        let setup = host_state.tailscale_setup();
        let checking = host_state.is_checking_oauth_client();
        let error = host_state.oauth_client_error().cloned();

        match setup {
            TailscaleSetup::Loading => {
                return Label::new("Reading the OAuth client from the credential store…")
                    .size(LabelSize::Small)
                    .color(Color::Muted)
                    .into_any_element();
            }
            TailscaleSetup::SetUp { client_id } => {
                return h_flex()
                    .w_full()
                    .gap_2()
                    .justify_between()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Icon::new(IconName::Check)
                                    .color(Color::Success)
                                    .size(IconSize::Small),
                            )
                            .child(Label::new(format!("Set up with OAuth client {client_id}."))),
                    )
                    .child(
                        Button::new("remove-tailscale-oauth-client", "Remove")
                            .tab_index(0isize)
                            .on_click(move |_, _, cx| {
                                host.update(cx, |host, cx| host.remove_tailscale_setup(cx))
                                    .detach_and_log_err(cx)
                            }),
                    )
                    .into_any_element();
            }
            TailscaleSetup::NotSetUp | TailscaleSetup::Unreadable(_) => {}
        }
        let unreadable = match setup {
            TailscaleSetup::Unreadable(error) => {
                Some(format!("Couldn't read the credential store: {error}"))
            }
            _ => None,
        };

        let client_id = window.use_keyed_state("tailscale-oauth-client-id", cx, |window, cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Client ID", window, cx);
            editor
        });
        let client_secret =
            window.use_keyed_state("tailscale-oauth-client-secret", cx, |window, cx| {
                let mut editor = Editor::single_line(window, cx);
                editor.set_placeholder_text("Client secret (tskey-client-…)", window, cx);
                editor.set_masked(true, cx);
                editor
            });

        v_flex()
            .w_full()
            .gap_2()
            .child(render_editor_field(&client_id, cx))
            .child(render_editor_field(&client_secret, cx))
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .justify_between()
                    .child(match (error, unreadable) {
                        (Some(error), _) => Label::new(error)
                            .size(LabelSize::Small)
                            .color(Color::Error)
                            .into_any_element(),
                        (None, Some(unreadable)) => Label::new(unreadable)
                            .size(LabelSize::Small)
                            .color(Color::Error)
                            .into_any_element(),
                        (None, None) if checking => Label::new("Checking the client…")
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .into_any_element(),
                        (None, None) => div().into_any_element(),
                    })
                    .child(
                        Button::new("save-tailscale-oauth-client", "Save and Check")
                            .style(ButtonStyle::Filled)
                            .tab_index(0isize)
                            .disabled(checking)
                            .on_click(move |_, _, cx| {
                                let client_id = client_id.read(cx).text(cx);
                                let client_secret = client_secret.read(cx).text(cx);
                                // A refused client's error is shown by the form.
                                host.update(cx, |host, cx| {
                                    host.set_up_tailscale(&client_id, &client_secret, cx)
                                })
                                .detach_and_log_err(cx);
                            }),
                    ),
            )
            .into_any_element()
    }
}

fn render_editor_field(editor: &Entity<Editor>, cx: &App) -> impl IntoElement {
    let colors = cx.theme().colors();
    h_flex()
        .w_full()
        .h_8()
        .px_2()
        .rounded_md()
        .border_1()
        .border_color(colors.border)
        .bg(colors.editor_background)
        .child(editor.clone())
}

fn render_devices_section(
    settings_window: &SettingsWindow,
    host: &Entity<Host>,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let host_state = host.read(cx);
    let blocker = host_state.pairing_blocker();
    let devices = host_state.paired_devices().cloned().collect::<Vec<_>>();
    let connected = devices
        .iter()
        .map(|device| host_state.is_connected(device.id))
        .collect::<Vec<_>>();

    let workspace_window = settings_window.original_window.or_else(|| {
        cx.windows()
            .into_iter()
            .find_map(|window| window.downcast::<MultiWorkspace>())
    });
    let pair_button_tooltip = if workspace_window.is_none() {
        Some(SharedString::from(
            "Open a project window first. The Pair a Device dialog opens there.",
        ))
    } else {
        blocker.clone()
    };
    let pair_button = Button::new("pair-device", "Pair a Device")
        .style(ButtonStyle::Filled)
        .tab_index(0isize)
        .disabled(pair_button_tooltip.is_some())
        .when_some(pair_button_tooltip, |this, tooltip| {
            this.tooltip(Tooltip::text(tooltip))
        })
        .on_click(move |_, _, cx| {
            let Some(workspace_window) = workspace_window else {
                return;
            };
            workspace_window
                .update(cx, |multi_workspace, window, cx| {
                    window.activate_window();
                    multi_workspace.workspace().update(cx, |workspace, cx| {
                        PairDeviceModal::toggle(workspace, window, cx);
                    });
                })
                .log_err();
        });

    let now = OffsetDateTime::now_utc();
    let local_offset = UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC);
    let device_rows = devices
        .into_iter()
        .zip(connected)
        .enumerate()
        .map(|(index, (device, connected))| {
            render_device_row(index, device, connected, host, now, local_offset, cx)
        })
        .collect::<Vec<_>>();

    v_flex()
        .gap_4()
        .child(SettingsSectionHeader::new("Paired Devices").no_padding(true))
        .child(
            h_flex()
                .w_full()
                .gap_4()
                .justify_between()
                .child(
                    v_flex()
                        .gap_0p5()
                        .child(Label::new("Pair a phone by scanning a QR code with the mobile app."))
                        .child(
                            Label::new(
                                blocker.unwrap_or_else(|| {
                                    "Paired Devices can reach only Zed on this computer, and each needs its own token."
                                        .into()
                                }),
                            )
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                        ),
                )
                .child(pair_button),
        )
        .child(if device_rows.is_empty() {
            h_flex()
                .p_2()
                .rounded_md()
                .border_1()
                .border_dashed()
                .border_color(cx.theme().colors().border_variant)
                .child(
                    Label::new("No devices are paired with this computer.")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .into_any_element()
        } else {
            v_flex().gap_1p5().children(device_rows).into_any_element()
        })
}

fn render_device_row(
    index: usize,
    device: PairedDevice,
    connected: bool,
    host: &Entity<Host>,
    now: OffsetDateTime,
    local_offset: UtcOffset,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let paired = time_format::format_localized_timestamp(
        device.paired_at,
        now,
        local_offset,
        TimestampFormat::MediumAbsolute,
    );
    let seen = if connected {
        "connected now".to_string()
    } else if let Some(last_seen_at) = device.last_seen_at {
        format!(
            "last seen {}",
            time_format::format_localized_timestamp(
                last_seen_at,
                now,
                local_offset,
                TimestampFormat::Relative,
            )
        )
    } else {
        "never connected".to_string()
    };

    h_flex()
        .w_full()
        .p_2()
        .gap_2()
        .justify_between()
        .rounded_md()
        .border_1()
        .border_color(cx.theme().colors().border_variant)
        .child(
            v_flex()
                .min_w_0()
                .gap_0p5()
                .child(Label::new(device.name.clone()).truncate())
                .child(
                    Label::new(format!("Paired {paired} · {seen}"))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                ),
        )
        .child(
            Button::new(("revoke-paired-device", index), "Revoke")
                .tab_index(0isize)
                .style(ButtonStyle::Tinted(ui::TintColor::Error))
                .tooltip(Tooltip::text(
                    "Cut this device off from this computer at once",
                ))
                .on_click({
                    let host = host.clone();
                    move |_, window, cx| confirm_revoke(host.clone(), device.clone(), window, cx)
                }),
        )
        .into_any_element()
}

fn confirm_revoke(host: Entity<Host>, device: PairedDevice, window: &mut Window, cx: &mut App) {
    let answer = window.prompt(
        PromptLevel::Warning,
        &format!("Revoke {}?", device.name),
        Some("It loses access to this computer at once, including open connections. To use it again, pair it again."),
        &["Revoke", "Cancel"],
        cx,
    );
    window
        .spawn(cx, async move |cx| {
            if answer.await != Ok(0) {
                return anyhow::Ok(());
            }
            host.update(cx, |host, cx| host.revoke(device.id, cx)).await
        })
        .detach_and_prompt_err("Couldn't revoke the device", window, cx, |_, _, _| None);
}

fn render_port_setting(
    settings_window: &SettingsWindow,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let item = SettingsPageItem::SettingItem(SettingItem {
        title: "Port",
        description: "The port Zed listens on, on this computer's tailnet address. Devices paired before a change need to be paired again.",
        field: Box::new(SettingField {
            json_path: Some("paired_devices.port"),
            pick: |settings_content| settings_content.paired_devices.as_ref()?.port.as_ref(),
            write: |settings_content, value, _| {
                settings_content.paired_devices.get_or_insert_default().port = value;
            },
        }),
        metadata: None,
        files: USER,
    });

    item.render(settings_window, 0, false, false, window, cx)
}
