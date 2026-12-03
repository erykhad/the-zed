use gpui::{Entity, PromptLevel, ScrollHandle, prelude::*};
use paired_devices::{Host, ListenerState, PairDeviceModal, PairedDevice, TailscaleStatus};
use time::{OffsetDateTime, UtcOffset};
use time_format::TimestampFormat;
use ui::{Divider, Tooltip, prelude::*};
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
