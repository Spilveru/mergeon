//! Tailscale Remote Watch settings panel (`Settings → Remote Watch`).
//!
//! Lets the user:
//! 1. Inspect detected Tailscale identity and toggle/configure the local
//!    read-only watch host (machine label, port, repository exposure mode).
//! 2. Generate one-time pairing links (`mergeon://pair?...`) and revoke
//!    authorized device sessions while the local host is running.
//! 3. Pair, refresh, or forget remote Tailscale machines.

use gpui_kit::base::{ObservedElement, TestSupportExt as _};
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, ClipboardItem, Context, Div, Entity, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, Role, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, px, relative, rems,
};
use mergeon_app::model_types::dialogs::PromptOptions;
use mergeon_app::remote_watch::DEFAULT_PAIRING_TTL_SECS;
use mergeon_app::{
    AppModel, PairedRemoteHost, RemoteCatalogState, RemoteExposureMode, RemoteWatchHostSettings,
};
use mergeon_remote_host::TailscaleIdentity;
use mergeon_remote_protocol::PairedSessionSummary;
use mergeon_ui::theme::with_alpha;
use mergeon_ui::{
    ActivePaletteExt as _, AlertVariant, BadgeSize, BadgeVariant, InputEvent, InputState, Lucide,
    MergeonStyled as _, RadioOption, Radius,
};

const MAX_DEPTH_OPTIONS: [usize; 3] = [2, 4, 6];

fn format_roots(roots: &[String]) -> String {
    roots.join(", ")
}

fn parse_roots(raw: &str) -> Vec<String> {
    let mut roots = Vec::new();
    for entry in raw.split(',') {
        let trimmed = entry.trim();
        if !trimmed.is_empty() && !roots.iter().any(|existing| existing == trimmed) {
            roots.push(trimmed.to_string());
        }
    }
    roots
}

fn session_id_prefix(session_id: &str) -> String {
    let prefix: String = session_id.chars().take(8).collect();
    if session_id.chars().count() > 8 {
        format!("{prefix}…")
    } else {
        prefix
    }
}

fn format_tailscale_identity(identity: &TailscaleIdentity) -> String {
    let mut parts = Vec::new();
    if let Some(ipv4) = identity.ipv4.as_deref().filter(|s| !s.is_empty()) {
        parts.push(ipv4.to_string());
    }
    if let Some(dns) = identity.dns_name.as_deref().filter(|s| !s.is_empty()) {
        parts.push(dns.to_string());
    }
    if parts.is_empty()
        && let Some(host) = identity.host_name.as_deref().filter(|s| !s.is_empty())
    {
        parts.push(host.to_string());
    }
    if parts.is_empty() {
        "Tailscale connected".to_string()
    } else {
        parts.join(" · ")
    }
}

/// Settings panel for Tailscale Remote Watch.
pub struct RemoteWatchPanel {
    model: Entity<AppModel>,
    synced_settings: RemoteWatchHostSettings,
    exposure_mode: RemoteExposureMode,
    max_depth: usize,
    pub(crate) label_input: Entity<InputState>,
    pub(crate) port_input: Entity<InputState>,
    pub(crate) roots_input: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
}

impl RemoteWatchPanel {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let model = AppModel::global(cx);
        let initial_settings = model.read(cx).remote_watch_settings().clone();
        let label_placeholder = model
            .read(cx)
            .tailscale_identity()
            .and_then(|id| id.host_name.clone())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "Auto (hostname)".to_string());

        let label_input = cx.new(|cx| InputState::new(window, cx).placeholder(label_placeholder));
        let port_input = cx.new(|cx| InputState::new(window, cx).placeholder("7420"));
        let roots_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("~/proyectos, ~/work"));

        let subscriptions = vec![
            cx.observe_in(&model, window, |this, model, window, cx| {
                let latest = model.read(cx).remote_watch_settings().clone();
                if latest != this.synced_settings {
                    this.synced_settings = latest;
                    this.apply_synced_settings(window, cx);
                }
                cx.notify();
            }),
            cx.subscribe(&label_input, |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }),
            cx.subscribe(&port_input, |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }),
            cx.subscribe(&roots_input, |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }),
        ];

        let mut this = Self {
            model,
            exposure_mode: initial_settings.exposure_mode,
            max_depth: initial_settings.max_depth,
            synced_settings: initial_settings,
            label_input,
            port_input,
            roots_input,
            _subscriptions: subscriptions,
        };
        this.apply_synced_settings(window, cx);
        this
    }

    fn apply_synced_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let settings = self.synced_settings.clone();
        self.exposure_mode = settings.exposure_mode;
        self.max_depth = settings.max_depth;
        self.label_input.update(cx, |state, cx| {
            state.set_value(settings.label.clone(), window, cx);
        });
        self.port_input.update(cx, |state, cx| {
            state.set_value(settings.port.to_string(), window, cx);
        });
        self.roots_input.update(cx, |state, cx| {
            state.set_value(format_roots(&settings.root_directories), window, cx);
        });
    }

    fn parse_port(&self, cx: &App) -> Option<u16> {
        let raw = self.port_input.read(cx).value();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Some(RemoteWatchHostSettings::default().port);
        }
        trimmed.parse::<u16>().ok().filter(|port| *port > 0)
    }

    fn draft_settings(&self, enabled: bool, port: u16, cx: &App) -> RemoteWatchHostSettings {
        RemoteWatchHostSettings {
            enabled,
            port,
            label: self.label_input.read(cx).value().trim().to_string(),
            exposure_mode: self.exposure_mode,
            root_directories: parse_roots(self.roots_input.read(cx).value().as_ref()),
            max_depth: self.max_depth,
        }
        .normalized()
    }

    fn toggle_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let port = self.parse_port(cx).unwrap_or(self.synced_settings.port);
        let settings = self.draft_settings(enabled, port, cx);
        self.synced_settings = settings.clone();
        self.model
            .update(cx, |model, cx| {
                model.update_remote_watch_settings(settings, cx)
            })
            .detach();
        cx.notify();
    }

    fn save_settings(&mut self, cx: &mut Context<Self>) {
        let Some(port) = self.parse_port(cx) else {
            self.model.update(cx, |model, cx| {
                model.notify_error("Port must be a number between 1 and 65535.", cx);
            });
            return;
        };
        let enabled = self.model.read(cx).remote_watch_settings().enabled;
        let settings = self.draft_settings(enabled, port, cx);
        self.synced_settings = settings.clone();
        self.model
            .update(cx, |model, cx| {
                model.update_remote_watch_settings(settings, cx)
            })
            .detach();
        self.model.update(cx, |model, cx| {
            model.notify_success("Remote Watch settings saved", cx);
        });
        cx.notify();
    }

    fn generate_pairing_link(&mut self, cx: &mut Context<Self>) {
        let result = self.model.update(cx, |model, cx| {
            model.create_remote_pairing_uri(DEFAULT_PAIRING_TTL_SECS, cx)
        });
        if let Err(err) = result {
            self.model.update(cx, |model, cx| {
                model.notify_error(&format!("Failed to generate pairing link: {err}"), cx);
            });
        }
        cx.notify();
    }

    fn prompt_pair_machine(&mut self, cx: &mut Context<Self>) {
        let model = self.model.clone();
        let prompt = model.update(cx, |model, cx| {
            model.prompt(
                PromptOptions {
                    title: Some("Pair remote machine (Tailscale)".to_string()),
                    description: Some(
                        "Paste a mergeon://pair?... link generated on the remote host.".to_string(),
                    ),
                    confirm_text: Some("Pair".to_string()),
                    cancel_text: Some("Cancel".to_string()),
                    placeholder: Some("mergeon://pair?host=...".to_string()),
                    ..Default::default()
                },
                cx,
            )
        });
        cx.spawn(async move |_, cx| {
            let answer = prompt.await;
            if !answer.confirmed {
                return;
            }
            let Some(uri) = answer.value.filter(|value| !value.trim().is_empty()) else {
                return;
            };
            model
                .update(cx, |model, cx| model.pair_remote_host(uri, cx))
                .detach();
        })
        .detach();
    }

    // ------------------------------------------------------------------
    // Presentation helpers
    // ------------------------------------------------------------------

    fn section_card(
        id: &'static str,
        title: &'static str,
        cx: &App,
    ) -> ObservedElement<Stateful<Div>> {
        let palette = *cx.palette();
        div()
            .id(id)
            .test_support()
            .flex()
            .flex_col()
            .gap(rems(0.75))
            .p_4()
            .radius(Radius::Xl, cx)
            .border_1()
            .border_color(palette.border)
            .bg(with_alpha(palette.card, 0.7))
            .child(
                div()
                    .text_size(rems(0.875))
                    .line_height(relative(1.4))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(palette.foreground)
                    .child(title),
            )
    }

    fn hint(text: impl Into<SharedString>, cx: &App) -> Div {
        div()
            .text_size(rems(0.75))
            .line_height(relative(1.5))
            .text_color(cx.palette().muted_foreground)
            .child(text.into())
    }

    fn field(label: &'static str, control: impl IntoElement, cx: &App) -> Div {
        div()
            .flex()
            .items_center()
            .gap(rems(0.6))
            .child(
                div()
                    .w(px(110.))
                    .flex_shrink_0()
                    .text_size(rems(0.8125))
                    .line_height(relative(1.5))
                    .text_color(cx.palette().foreground)
                    .child(label),
            )
            .child(div().flex_1().min_w_0().child(control))
    }

    fn render_host_section(&self, cx: &mut Context<Self>) -> ObservedElement<Stateful<Div>> {
        let palette = *cx.palette();
        let mono = cx.theme().mono_font_family.clone();
        let model = self.model.read(cx);
        let enabled = model.remote_watch_settings().enabled;
        let running = model.remote_host_running();
        let bound_addr = model.remote_host_bound_addr();
        let host_error = model.remote_host_error().map(str::to_string);
        let tailscale = model.tailscale_identity().cloned();

        let status_label = if running {
            match bound_addr {
                Some(addr) => format!("Running on {addr}"),
                None => "Running".to_string(),
            }
        } else {
            "Stopped".to_string()
        };

        let tailscale_row = match tailscale {
            Some(identity) => div()
                .id("remote-watch-tailscale-status")
                .test_support()
                .flex()
                .items_center()
                .gap_2()
                .px_3()
                .py_2()
                .radius(Radius::Md, cx)
                .border_1()
                .border_color(with_alpha(palette.border, 0.8))
                .bg(palette.bg_inset)
                .child(
                    div()
                        .size(px(8.))
                        .flex_shrink_0()
                        .rounded_full()
                        .bg(palette.success),
                )
                .child(
                    div()
                        .text_size(rems(0.75))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(palette.foreground)
                        .child("Tailscale"),
                )
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_family(mono.clone())
                        .text_size(rems(0.75))
                        .text_color(palette.muted_foreground)
                        .child(SharedString::from(format_tailscale_identity(&identity))),
                ),
            None => div()
                .id("remote-watch-tailscale-status")
                .test_support()
                .flex()
                .items_center()
                .gap_2()
                .px_3()
                .py_2()
                .radius(Radius::Md, cx)
                .border_1()
                .border_color(with_alpha(palette.border, 0.8))
                .bg(palette.bg_inset)
                .child(
                    div()
                        .size(px(8.))
                        .flex_shrink_0()
                        .rounded_full()
                        .bg(palette.muted_foreground),
                )
                .child(
                    div()
                        .text_size(rems(0.75))
                        .text_color(palette.muted_foreground)
                        .child("Tailscale not detected — host falls back to 127.0.0.1."),
                ),
        };

        let exposure_mode = self.exposure_mode;
        let max_depth = self.max_depth;

        Self::section_card("remote-watch-host-section", "Local Watch Host (Tailscale)", cx)
            .child(Self::hint(
                "Share read-only live repository status, commits, and diffs with your paired Tailscale devices.",
                cx,
            ))
            .child(tailscale_row)
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        mergeon_ui::checkbox("remote-watch-enabled")
                            .label("Enable local read-only watch host")
                            .checked(enabled)
                            .on_change(cx.listener(|this, checked: &bool, _, cx| {
                                this.toggle_enabled(*checked, cx);
                            })),
                    )
                    .child(
                        div()
                            .id("remote-watch-host-status")
                            .role(Role::Status)
                            .aria_label(status_label.clone())
                            .test_support()
                            .flex()
                            .items_center()
                            .gap_2()
                            .px(px(8.))
                            .py(px(3.))
                            .radius(Radius::Md, cx)
                            .border_1()
                            .border_color(palette.border)
                            .bg(palette.bg_inset)
                            .child(
                                div()
                                    .size(px(7.))
                                    .flex_shrink_0()
                                    .rounded_full()
                                    .bg(if running {
                                        palette.success
                                    } else {
                                        palette.muted_foreground
                                    }),
                            )
                            .child(
                                div()
                                    .font_family(mono)
                                    .text_size(rems(0.75))
                                    .text_color(if running {
                                        palette.foreground
                                    } else {
                                        palette.muted_foreground
                                    })
                                    .child(SharedString::from(status_label)),
                            ),
                    ),
            )
            .when_some(host_error, |this, err| {
                this.child(
                    mergeon_ui::alert(AlertVariant::Error)
                        .title("Watch host error")
                        .description(err),
                )
            })
            .child(Self::field(
                "Machine label",
                mergeon_ui::input(&self.label_input),
                cx,
            ))
            .child(Self::field(
                "Port",
                mergeon_ui::input(&self.port_input),
                cx,
            ))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(rems(0.4))
                    .child(
                        div()
                            .text_size(rems(0.8125))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(palette.foreground)
                            .child("Repository exposure"),
                    )
                    .child(
                        mergeon_ui::radio_group("remote-watch-exposure-mode")
                            .option(
                                RadioOption::new(
                                    RemoteExposureMode::MergeonList.as_str(),
                                    "Mergeon repos",
                                )
                                .description(
                                    "Exposes open and recent repositories from Mergeon.",
                                ),
                            )
                            .option(
                                RadioOption::new(
                                    RemoteExposureMode::RootDirectories.as_str(),
                                    "Root folders",
                                )
                                .description(
                                    "Discovers Git repositories inside the specified folders.",
                                ),
                            )
                            .option(
                                RadioOption::new(
                                    RemoteExposureMode::BrowseAll.as_str(),
                                    "Browse all",
                                )
                                .description(
                                    "Allows paired clients to browse and observe any Git repository on this machine (strictly read-only).",
                                ),
                            )
                            .selected(exposure_mode.as_str())
                            .on_change(cx.listener(|this, value: &SharedString, _, cx| {
                                if let Some(mode) = RemoteExposureMode::parse(value.as_ref()) {
                                    this.exposure_mode = mode;
                                    cx.notify();
                                }
                            })),
                    ),
            )
            .when(exposure_mode == RemoteExposureMode::RootDirectories, |this| {
                this.child(
                    div()
                        .id("remote-watch-root-options")
                        .test_support()
                        .flex()
                        .flex_col()
                        .gap(rems(0.5))
                        .pl_3()
                        .border_l_2()
                        .border_color(palette.border)
                        .child(Self::field(
                            "Root folders",
                            mergeon_ui::input(&self.roots_input),
                            cx,
                        ))
                        .child(Self::hint(
                            "Comma-separated paths, e.g. ~/proyectos, ~/work.",
                            cx,
                        ))
                        .child(Self::field(
                            "Max depth",
                            div().flex().items_center().gap_2().children(
                                MAX_DEPTH_OPTIONS.into_iter().map(|depth| {
                                    let active = max_depth == depth;
                                    mergeon_ui::button(SharedString::from(format!(
                                        "remote-watch-depth-{depth}"
                                    )))
                                    .outline()
                                    .xs()
                                    .selected(active)
                                    .label(depth.to_string())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.max_depth = depth;
                                        cx.notify();
                                    }))
                                }),
                            ),
                            cx,
                        )),
                )
            })
            .child(
                div().flex().justify_end().child(
                    mergeon_ui::button("remote-watch-save")
                        .sm()
                        .label("Save settings")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.save_settings(cx);
                        })),
                ),
            )
    }

    fn render_pairing_section(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<ObservedElement<Stateful<Div>>> {
        let model = self.model.read(cx);
        if !model.remote_host_running() {
            return None;
        }
        let palette = *cx.palette();
        let mono = cx.theme().mono_font_family.clone();
        let pairing_uri = model.latest_remote_pairing_uri().map(str::to_string);
        let sessions = model.remote_host_sessions();

        Some(
            Self::section_card("remote-watch-pairing-section", "Pair New Device", cx)
                .child(Self::hint(
                    "Generate a short-lived one-time pairing link and paste it on another machine running Mergeon.",
                    cx,
                ))
                .child(
                    div().flex().items_center().gap_2().child(
                        mergeon_ui::button("remote-watch-generate-link")
                            .outline()
                            .sm()
                            .icon(Lucide::Link2)
                            .label("Generate pairing link")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.generate_pairing_link(cx);
                            })),
                    ),
                )
                .when_some(pairing_uri, |this, uri| {
                    let copy_uri = uri.clone();
                    this.child(
                        div()
                            .id("remote-watch-pairing-uri-box")
                            .test_support()
                            .flex()
                            .items_center()
                            .gap_2()
                            .p_2()
                            .radius(Radius::Md, cx)
                            .border_1()
                            .border_color(palette.border)
                            .bg(palette.bg_inset)
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .font_family(mono.clone())
                                    .text_size(rems(0.75))
                                    .text_color(palette.foreground)
                                    .child(SharedString::from(uri)),
                            )
                            .child(
                                mergeon_ui::button("remote-watch-copy-link")
                                    .outline()
                                    .xs()
                                    .icon(Lucide::Copy)
                                    .label("Copy")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            copy_uri.clone(),
                                        ));
                                        this.model.update(cx, |model, cx| {
                                            model.notify_success("Pairing link copied", cx);
                                        });
                                    })),
                            ),
                    )
                })
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .pt_2()
                        .border_t_1()
                        .border_color(palette.border)
                        .child(
                            div()
                                .text_size(rems(0.8125))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(palette.foreground)
                                .child("Authorized Devices"),
                        )
                        .child(self.render_sessions_list(&sessions, cx)),
                ),
        )
    }

    fn render_sessions_list(
        &self,
        sessions: &[PairedSessionSummary],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if sessions.is_empty() {
            return Self::hint("No devices paired with this host yet.", cx).into_any_element();
        }
        let palette = *cx.palette();
        let mono = cx.theme().mono_font_family.clone();

        div()
            .flex()
            .flex_col()
            .gap_2()
            .children(sessions.iter().map(|session| {
                let session_id = session.session_id.clone();
                let label = if session.client_label.trim().is_empty() {
                    "Unnamed device".to_string()
                } else {
                    session.client_label.clone()
                };
                div()
                    .id(SharedString::from(format!(
                        "remote-watch-session:{}",
                        session.session_id
                    )))
                    .test_support()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .radius(Radius::Md, cx)
                    .border_1()
                    .border_color(palette.border)
                    .bg(palette.bg_inset)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .min_w_0()
                            .child(
                                div()
                                    .truncate()
                                    .text_size(rems(0.8125))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(palette.foreground)
                                    .child(SharedString::from(label)),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .font_family(mono.clone())
                                    .text_size(rems(0.75))
                                    .text_color(palette.muted_foreground)
                                    .child(SharedString::from(session_id_prefix(
                                        &session.session_id,
                                    ))),
                            ),
                    )
                    .child(
                        mergeon_ui::button(SharedString::from(format!(
                            "remote-watch-revoke:{}",
                            session.session_id
                        )))
                        .destructive_outline()
                        .xs()
                        .label("Revoke")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.model.update(cx, |model, cx| {
                                model.revoke_remote_session(&session_id, cx);
                            });
                        })),
                    )
            }))
            .into_any_element()
    }

    fn render_paired_machines_section(
        &self,
        cx: &mut Context<Self>,
    ) -> ObservedElement<Stateful<Div>> {
        let palette = *cx.palette();
        let mono = cx.theme().mono_font_family.clone();
        let hosts: Vec<(PairedRemoteHost, RemoteCatalogState)> = {
            let model = self.model.read(cx);
            model
                .paired_remote_hosts()
                .iter()
                .map(|host| (host.clone(), model.remote_catalog(&host.host_id)))
                .collect()
        };

        let list: AnyElement = if hosts.is_empty() {
            Self::hint("No remote machines paired yet.", cx).into_any_element()
        } else {
            div()
                .flex()
                .flex_col()
                .gap_2()
                .children(hosts.into_iter().map(|(host, catalog)| {
                    let refresh_id = host.host_id.clone();
                    let forget_id = host.host_id.clone();
                    let host_label = if host.label.trim().is_empty() {
                        host.host_id.clone()
                    } else {
                        host.label.clone()
                    };
                    let status_badge = match catalog {
                        RemoteCatalogState::Ready(list) => Some(
                            mergeon_ui::badge(format!("{} repos", list.repos.len()))
                                .variant(BadgeVariant::Secondary)
                                .size(BadgeSize::Sm),
                        ),
                        RemoteCatalogState::Loading => Some(
                            mergeon_ui::badge("Refreshing…")
                                .variant(BadgeVariant::Outline)
                                .size(BadgeSize::Sm),
                        ),
                        RemoteCatalogState::Error(_) => Some(
                            mergeon_ui::badge("Offline")
                                .variant(BadgeVariant::Warning)
                                .size(BadgeSize::Sm),
                        ),
                        RemoteCatalogState::Idle => None,
                    };

                    div()
                        .id(SharedString::from(format!(
                            "remote-watch-paired:{}",
                            host.host_id
                        )))
                        .test_support()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .px_3()
                        .py_2()
                        .radius(Radius::Md, cx)
                        .border_1()
                        .border_color(palette.border)
                        .bg(palette.bg_inset)
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .min_w_0()
                                .flex_1()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .min_w_0()
                                        .child(
                                            div()
                                                .truncate()
                                                .text_size(rems(0.8125))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(palette.foreground)
                                                .child(SharedString::from(host_label)),
                                        )
                                        .children(status_badge),
                                )
                                .child(
                                    div()
                                        .truncate()
                                        .font_family(mono.clone())
                                        .text_size(rems(0.75))
                                        .text_color(palette.muted_foreground)
                                        .child(SharedString::from(host.base_url)),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .flex_shrink_0()
                                .child(
                                    mergeon_ui::button(SharedString::from(format!(
                                        "remote-watch-refresh:{}",
                                        host.host_id
                                    )))
                                    .outline()
                                    .xs()
                                    .icon(Lucide::RefreshCw)
                                    .label("Refresh")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.model
                                            .update(cx, |model, cx| {
                                                model.refresh_remote_host_repos(&refresh_id, cx)
                                            })
                                            .detach();
                                    })),
                                )
                                .child(
                                    mergeon_ui::button(SharedString::from(format!(
                                        "remote-watch-forget:{}",
                                        host.host_id
                                    )))
                                    .destructive_outline()
                                    .xs()
                                    .label("Forget")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.model
                                            .update(cx, |model, cx| {
                                                model.remove_paired_remote_host(&forget_id, cx)
                                            })
                                            .detach();
                                    })),
                                ),
                        )
                }))
                .into_any_element()
        };

        Self::section_card(
            "remote-watch-paired-section",
            "Paired Remote Machines",
            cx,
        )
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .child(Self::hint(
                    "Connect to other machines running Mergeon or mergeon-watch over Tailscale.",
                    cx,
                ))
                .child(
                    mergeon_ui::button("remote-watch-pair-machine")
                        .outline()
                        .sm()
                        .icon(Lucide::Plus)
                        .label("Pair machine…")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.prompt_pair_machine(cx);
                        })),
                ),
        )
        .child(list)
    }
}

impl Render for RemoteWatchPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("remote-watch-panel")
            .test_support()
            .flex()
            .flex_col()
            .w_full()
            .gap(rems(1.1))
            .child(self.render_host_section(cx))
            .children(self.render_pairing_section(cx))
            .child(self.render_paired_machines_section(cx))
    }
}
