//! The shared Crossover desktop window. Display state comes from the daemon.
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use eframe::egui::{self, Align, Frame, Id, Label, Layout, Margin, RichText, ScrollArea, Ui, vec2};
use lan_mouse_ipc::{ClientConfig, ClientHandle, FrontendRequest, Status, TransferDirection};

use crate::config_hint::{self, ReleaseHint};
use crate::device_form::{DeviceDraft, DeviceEditor, EDGES, edge_name, matches_config, parse_port};
use crate::dialogs::{self, Confirmation, Dialog};
use crate::overview;
use crate::state::{DaemonLink, Peer, TransferRow, UiState};
use crate::theme::{self, Tone};

pub type Requests = async_channel::Sender<FrontendRequest>;
const WIDE: f32 = 680.0;
const WAIT_FOR_DEVICE: Duration = Duration::from_secs(6);

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Page {
    #[default]
    Overview,
    Transfers,
    Settings,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Settings {
    #[default]
    Input,
    Network,
    Trust,
    Support,
}

struct FilePicker {
    handle: ClientHandle,
    config: ClientConfig,
    result: mpsc::Receiver<Option<PathBuf>>,
}

struct PendingDevice {
    handle: Option<ClientHandle>,
    config: ClientConfig,
    active: bool,
    started: Instant,
}

/// Form drafts and other state that belong to the window.
#[derive(Default)]
pub struct PanelBuffers {
    page: Page,
    settings: Settings,
    selected: Option<ClientHandle>,
    dialog: Option<Dialog>,
    restore_focus: Option<Id>,
    focus_peer: Option<ClientHandle>,
    picker: Option<FilePicker>,
    pending_device: Option<PendingDevice>,
    approval: Option<(String, Instant)>,
    port: Option<(u16, String)>,
    hint: Option<(Instant, ReleaseHint)>,
    feedback: Option<String>,
    quit_requested: bool,
}

impl PanelBuffers {
    pub fn take_quit_request(&mut self) -> bool {
        std::mem::take(&mut self.quit_requested)
    }

    fn open(&mut self, source: Id, dialog: Dialog) {
        self.restore_focus = Some(source);
        self.dialog = Some(dialog);
    }

    fn close_dialog(&mut self, ctx: &egui::Context) {
        self.dialog = None;
        if let Some(id) = self.restore_focus.take() {
            ctx.memory_mut(|memory| memory.request_focus(id));
        }
    }

    fn select_peer(&mut self, state: &UiState) {
        if self
            .selected
            .is_some_and(|handle| state.peers.contains_key(&handle))
        {
            return;
        }
        self.selected = state
            .peers
            .values()
            .find(|peer| peer.state.active)
            .or_else(|| state.peers.values().next())
            .map(|peer| peer.handle);
    }

    fn poll_device(&mut self, ui: &Ui, state: &UiState) {
        let Some(pending) = self.pending_device.as_ref() else {
            return;
        };
        let matched = match pending.handle {
            Some(handle) => state.peers.get(&handle).filter(|peer| {
                matches_config(peer, &pending.config) && peer.state.active == pending.active
            }),
            None => {
                let mut matching = state
                    .peers
                    .values()
                    .filter(|peer| matches_config(peer, &pending.config));
                matching.next().filter(|_| matching.next().is_none())
            }
        };
        if let Some(peer) = matched {
            self.selected = Some(peer.handle);
            self.pending_device = None;
            self.close_dialog(ui.ctx());
        } else if pending.started.elapsed() >= WAIT_FOR_DEVICE {
            self.pending_device = None;
            self.feedback = Some("Crossover couldn’t confirm the device changes. Review the device list before trying again.".into());
        }
    }
}

pub fn draw(
    state: &mut UiState,
    ui: &mut Ui,
    requests: &Requests,
    stop: &async_channel::Sender<()>,
    buffers: &mut PanelBuffers,
    stopping: bool,
) {
    ui.painter().rect_filled(ui.max_rect(), 0.0, theme::BG);
    let wide = ui.available_width() >= WIDE;
    let inset = if wide { 22 } else { 16 };
    buffers.select_peer(state);
    buffers.poll_device(ui, state);
    poll_file_picker(state, requests, buffers);
    if buffers
        .approval
        .as_ref()
        .is_some_and(|(fingerprint, started)| {
            !state.pending_approvals.contains(fingerprint)
                || started.elapsed() >= WAIT_FOR_DEVICE
                || state.link != DaemonLink::Connected
        })
    {
        buffers.approval = None;
    }
    if buffers
        .hint
        .as_ref()
        .is_none_or(|(read, _)| read.elapsed() >= Duration::from_secs(1))
    {
        buffers.hint = Some((Instant::now(), config_hint::release_hint()));
    }

    egui::Panel::top("page-tabs")
        .show_separator_line(true)
        .frame(
            Frame::new()
                .fill(theme::BG)
                .inner_margin(Margin::symmetric(inset, 5)),
        )
        .show(ui, |ui| navigation(ui, &mut buffers.page));

    if buffers.page == Page::Overview {
        egui::Panel::bottom("release-keys")
            .show_separator_line(true)
            .frame(
                Frame::new()
                    .fill(theme::BG)
                    .inner_margin(Margin::symmetric(inset, 8)),
            )
            .show(ui, |ui| {
                if let Some((_, hint)) = buffers.hint.as_ref() {
                    release_keys(ui, hint);
                }
            });
    }

    ScrollArea::vertical()
        .id_salt(("page", buffers.page as u8))
        .auto_shrink([false, false])
        .show(ui, |ui| {
            Frame::new()
                .inner_margin(Margin::symmetric(inset, 15))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    feedback(ui, state, buffers);
                    match buffers.page {
                        Page::Overview => overview_page(ui, state, requests, buffers, wide),
                        Page::Transfers => transfers_page(ui, state, buffers),
                        Page::Settings => {
                            settings_page(ui, state, requests, buffers, wide, stopping)
                        }
                    }
                });
        });

    show_dialog(ui.ctx(), state, requests, stop, buffers);
}

fn navigation(ui: &mut Ui, page: &mut Page) {
    let items = [
        (Page::Overview, "Overview"),
        (Page::Transfers, "Transfers"),
        (Page::Settings, "Settings"),
    ];
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let width = ((ui.available_width() - 12.0) / 3.0).min(105.0);
        for (index, (candidate, label)) in items.into_iter().enumerate() {
            let active = *page == candidate;
            let response = ui.add(
                egui::Button::new(
                    RichText::new(format!("    {label}"))
                        .strong()
                        .color(if active { theme::TEXT } else { theme::MUTED }),
                )
                .frame(false)
                .selected(active)
                .min_size(vec2(width, 35.0)),
            );
            let color = if active { theme::ACCENT } else { theme::QUIET };
            let icon = egui::pos2(response.rect.left() + 10.0, response.rect.center().y);
            draw_tab_icon(ui.painter(), icon, candidate, color);
            if active {
                ui.painter().hline(
                    response.rect.x_range(),
                    response.rect.bottom(),
                    egui::Stroke::new(2.0, theme::ACCENT),
                );
            }
            if response.clicked() {
                *page = candidate;
            }
            if response.has_focus() {
                let next = ui.input_mut(|input| {
                    if input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowRight) {
                        Some((index + 1) % items.len())
                    } else if input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowLeft) {
                        Some((index + items.len() - 1) % items.len())
                    } else {
                        None
                    }
                });
                if let Some(next) = next {
                    *page = items[next].0;
                    ui.data_mut(|data| data.insert_temp(Id::unique("focus-page-tab"), next));
                }
            }
            if ui.data(|data| data.get_temp::<usize>(Id::unique("focus-page-tab"))) == Some(index) {
                response.request_focus();
                ui.data_mut(|data| data.remove::<usize>(Id::unique("focus-page-tab")));
            }
        }
    });
}

fn draw_tab_icon(painter: &egui::Painter, at: egui::Pos2, tab: Page, color: egui::Color32) {
    let stroke = egui::Stroke::new(1.3, color);
    match tab {
        Page::Overview => overview::monitor(painter, at, color),
        Page::Transfers => {
            for (y, direction) in [(-3.0, 1.0), (3.0, -1.0)] {
                let start = at + vec2(-6.0 * direction, y);
                let end = at + vec2(6.0 * direction, y);
                painter.line_segment([start, end], stroke);
                for dy in [-2.5, 2.5] {
                    painter.line_segment([end, end + vec2(-3.0 * direction, dy)], stroke);
                }
            }
        }
        Page::Settings => {
            painter.circle_stroke(at, 4.0, stroke);
            for direction in [
                vec2(1.0, 0.0),
                vec2(-1.0, 0.0),
                vec2(0.0, 1.0),
                vec2(0.0, -1.0),
            ] {
                painter.line_segment([at + direction * 4.0, at + direction * 7.0], stroke);
            }
        }
    }
}

fn feedback(ui: &mut Ui, state: &mut UiState, buffers: &mut PanelBuffers) {
    if let Some(message) = state.last_error.as_deref().or(buffers.feedback.as_deref()) {
        let mut dismissed = false;
        theme::notice(ui, Tone::Warning, |ui| {
            if message.starts_with("UAC prompt active") {
                ui.label(RichText::new("Windows is showing a secure screen.").strong());
                theme::caption(ui, "Use the local keyboard or mouse.");
            } else {
                ui.label(message);
            }
            dismissed = theme::button(ui, "Dismiss").clicked();
        });
        if dismissed && state.last_error.take().is_none() {
            buffers.feedback = None;
        }
    }
}

fn overview_page(
    ui: &mut Ui,
    state: &UiState,
    requests: &Requests,
    buffers: &mut PanelBuffers,
    wide: bool,
) {
    ui.horizontal_wrapped(|ui| {
        ui.heading("Screen layout");
        if wide {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                service_badge(ui, state.link)
            });
        } else if state.link != DaemonLink::Connected {
            service_badge(ui, state.link);
        }
    });
    let selected = buffers.selected.and_then(|handle| state.peers.get(&handle));
    if overview::screen_layout(ui, state, selected, wide) {
        buffers.focus_peer = buffers.selected;
    }
    if state.link == DaemonLink::Stopped {
        theme::notice(ui, Tone::Warning, |ui| {
            ui.label("Local service stopped. Reopen Crossover to start it again.");
        });
    }
    if state.link == DaemonLink::Connected && state.capture == Status::Disabled {
        recovery_notice(
            ui,
            requests,
            wide,
            "Input capture is disabled",
            if state.emulation == Status::Enabled {
                "This device can still receive input."
            } else {
                "Enable capture to share this device’s keyboard and mouse."
            },
            "Enable capture",
            FrontendRequest::EnableCapture,
        );
    }
    if state.link == DaemonLink::Connected && state.emulation == Status::Disabled {
        recovery_notice(
            ui,
            requests,
            wide,
            "Receiving input is disabled",
            "Other devices need permission to send input here.",
            "Enable receiving input",
            FrontendRequest::EnableEmulation,
        );
    }
    if !state.pending_approvals.is_empty() {
        theme::notice(ui, Tone::Warning, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Device approval required").strong());
                if theme::button(ui, "Review pairing").clicked() {
                    buffers.page = Page::Settings;
                    buffers.settings = Settings::Trust;
                }
            });
        });
    }
    if state.link == DaemonLink::Connected {
        if let Some(incoming) = state.active_screen.as_ref() {
            ui.horizontal_wrapped(|ui| {
                theme::caption(ui, format!("Incoming device · {}", incoming.addr.ip()));
                let details = theme::button(ui, "View fingerprint");
                if details.clicked() {
                    buffers.open(
                        details.id,
                        Dialog::Fingerprint(incoming.fingerprint.clone()),
                    );
                }
            });
        }
    }

    ui.add_space(if wide { 10.0 } else { 3.0 });
    ui.horizontal(|ui| {
        theme::section(ui, "Devices");
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let add = theme::action(ui, "+  Add device", Tone::Live, link_reason(state));
            if add.clicked() {
                let edge = [EDGES[1], EDGES[0], EDGES[2], EDGES[3]]
                    .into_iter()
                    .find(|position| {
                        !state
                            .peers
                            .values()
                            .any(|peer| peer.state.active && peer.config.pos == *position)
                    })
                    .unwrap_or(EDGES[1]);
                buffers.open(
                    add.id,
                    Dialog::Device(Box::new(DeviceEditor::new(None, DeviceDraft::new(edge)))),
                );
            }
        });
    });
    if state.peers.is_empty() {
        theme::caption(
            ui,
            "Add the other computer’s hostname or IP address to get started.",
        );
    }
    for peer in state.peers.values() {
        ui.push_id(peer.handle, |ui| {
            peer_row(ui, state, peer, requests, buffers, wide)
        });
    }
}

fn service_badge(ui: &mut Ui, link: DaemonLink) {
    let (label, tone) = match link {
        DaemonLink::Connected => ("Local service running", Tone::Neutral),
        DaemonLink::Starting { .. } => ("Starting local service", Tone::Neutral),
        DaemonLink::Reconnecting => ("Reconnecting to local service", Tone::Warning),
        DaemonLink::Stopped => ("Local service stopped", Tone::Warning),
    };
    theme::badge(ui, label, tone);
}

fn recovery_notice(
    ui: &mut Ui,
    requests: &Requests,
    wide: bool,
    title: &str,
    message: &str,
    action: &str,
    request: FrontendRequest,
) {
    theme::notice(ui, Tone::Warning, |ui| {
        let details = |ui: &mut Ui| {
            ui.label(RichText::new(title).strong().color(theme::WARN));
            theme::caption(ui, message);
        };
        let enable = |ui: &mut Ui| {
            if theme::action(ui, action, Tone::Warning, None).clicked() {
                send(requests, request);
            }
        };
        if wide {
            ui.horizontal(|ui| {
                ui.vertical(details);
                ui.with_layout(Layout::right_to_left(Align::Center), enable);
            });
        } else {
            details(ui);
            enable(ui);
        }
    });
}

fn peer_row(
    ui: &mut Ui,
    state: &UiState,
    peer: &Peer,
    requests: &Requests,
    buffers: &mut PanelBuffers,
    wide: bool,
) {
    let (status, tone) = overview::peer_status(peer, state.link);
    let file_reason =
        peer_action_unavailable(state, peer, peer.supports_file_transfer(), "File transfer");
    let lock_reason =
        peer_action_unavailable(state, peer, peer.supports_remote_lock(), "Remote lock");
    let row = theme::card()
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            let inline_actions = wide && ui.available_width() >= 620.0;
            let identity = |ui: &mut Ui, buffers: &mut PanelBuffers| {
                ui.horizontal(|ui| {
                    let (rect, _) = ui.allocate_exact_size(vec2(32.0, 32.0), egui::Sense::hover());
                    ui.painter().rect(
                        rect,
                        6.0,
                        theme::STAGE,
                        egui::Stroke::new(1.0, theme::BORDER),
                        egui::StrokeKind::Inside,
                    );
                    overview::monitor(ui.painter(), rect.center(), theme::MUTED);
                    ui.vertical(|ui| {
                        if inline_actions {
                            ui.set_width(150.0);
                        }
                        ui.spacing_mut().item_spacing.y = 4.0;
                        let title = peer.label();
                        let name = ui
                            .add(
                                Label::new(RichText::new(&title).size(15.0).strong())
                                    .truncate()
                                    .sense(egui::Sense::click()),
                            )
                            .on_hover_text(&title);
                        if name.clicked() {
                            buffers.selected = Some(peer.handle);
                        }
                        if buffers
                            .focus_peer
                            .take_if(|handle| *handle == peer.handle)
                            .is_some()
                        {
                            name.request_focus();
                            name.scroll_to_me(Some(Align::Center));
                        }
                        let edge = format!("{} edge", edge_name(peer.config.pos));
                        let info = peer
                            .ip_address()
                            .map(|ip| ip.to_string())
                            .filter(|ip| ip != &title)
                            .map_or(edge.clone(), |ip| format!("{ip}  ·  {edge}"));
                        ui.add(
                            Label::new(RichText::new(&info).size(12.0).color(theme::MUTED))
                                .truncate(),
                        )
                        .on_hover_text(info);
                    });
                });
            };
            let actions = |ui: &mut Ui, buffers: &mut PanelBuffers| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let file = theme::action(
                        ui,
                        "Send file",
                        Tone::Neutral,
                        if buffers.picker.is_some() {
                            Some("A file picker is already open.")
                        } else {
                            file_reason.as_deref()
                        },
                    );
                    if file.clicked() {
                        start_file_picker(peer, buffers);
                    }
                    let lock =
                        theme::action(ui, "Lock device", Tone::Neutral, lock_reason.as_deref());
                    if lock.clicked() {
                        buffers.open(
                            lock.id,
                            Dialog::Confirm(Confirmation::Lock(peer.handle, peer.label())),
                        );
                    }
                    let edit = theme::action(ui, "Edit", Tone::Neutral, link_reason(state));
                    if edit.clicked() {
                        buffers.selected = Some(peer.handle);
                        buffers.open(
                            edit.id,
                            Dialog::Device(Box::new(DeviceEditor::new(
                                Some(peer.handle),
                                DeviceDraft::from_peer(peer),
                            ))),
                        );
                    }
                    let mut remove = false;
                    let more = ui
                        .add_enabled_ui(link_reason(state).is_none(), |ui| {
                            ui.menu_button("…", |ui| {
                                if theme::action(ui, "Remove device", Tone::Error, None).clicked() {
                                    remove = true;
                                    ui.close();
                                }
                            })
                        })
                        .inner
                        .response;
                    more.widget_info(|| {
                        egui::WidgetInfo::labeled(
                            egui::Role::Button,
                            more.enabled(),
                            format!("More actions for {}", peer.label()),
                        )
                    });
                    if remove {
                        buffers.open(
                            more.id,
                            Dialog::Confirm(Confirmation::Remove(peer.handle, peer.label())),
                        );
                    }
                    more.on_hover_text("More device actions");
                });
            };
            if inline_actions {
                ui.horizontal(|ui| {
                    identity(ui, buffers);
                    peer_badge(ui, state, peer, status, tone);
                    let action_width = 273.0;
                    ui.add_space((ui.available_width() - action_width).max(0.0));
                    actions(ui, buffers);
                });
            } else {
                identity(ui, buffers);
                peer_badge(ui, state, peer, status, tone);
                actions(ui, buffers);
            }
            if peer.state.alive && state.link == DaemonLink::Connected {
                for reason in [file_reason.as_deref(), lock_reason.as_deref()]
                    .into_iter()
                    .flatten()
                {
                    theme::caption(ui, reason);
                }
            }
        })
        .response;
    let drop = ui.input(|input| {
        let pointer = input.pointer.hover_pos()?;
        if !row.rect.contains(pointer) {
            return None;
        }
        input
            .raw
            .dropped_files
            .first()
            .map(|file| file.path().to_owned())
    });
    if let Some(path) = drop {
        if let Some(reason) = file_reason {
            buffers.feedback = Some(reason);
        } else {
            send_file(requests, peer.handle, path, buffers);
        }
    } else if file_reason.is_none()
        && row.hovered()
        && ui.input(|i| !i.raw.hovered_files.is_empty())
    {
        ui.painter().rect_stroke(
            row.rect,
            8.0,
            egui::Stroke::new(2.0, theme::ACCENT),
            egui::StrokeKind::Inside,
        );
        row.on_hover_text("Drop a file here to send it");
    }
}

fn peer_badge(ui: &mut Ui, state: &UiState, peer: &Peer, text: &str, tone: Tone) {
    let response = theme::badge(ui, text, tone);
    if state.link == DaemonLink::Connected {
        response.on_hover_text(peer.status_text());
    }
}

fn transfers_page(ui: &mut Ui, state: &UiState, buffers: &mut PanelBuffers) {
    let mut eligible = state
        .peers
        .values()
        .filter(|peer| peer.state.alive && peer.supports_file_transfer())
        .peekable();
    let unavailable = link_reason(state).or(if buffers.picker.is_some() {
        Some("A file picker is already open.")
    } else if eligible.peek().is_none() {
        Some("A connected device with file transfer support is needed.")
    } else {
        None
    });
    ui.horizontal(|ui| {
        ui.heading("Transfers");
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let send = theme::action(ui, "Send file", Tone::Live, unavailable);
            if send.clicked() {
                if let Some(first) = eligible.next() {
                    if eligible.peek().is_some() {
                        buffers.open(send.id, Dialog::PickRecipient);
                    } else {
                        start_file_picker(first, buffers);
                    }
                }
            }
        });
    });
    if let Some(reason) = unavailable {
        theme::caption(ui, reason);
    }
    if state.transfers.is_empty() {
        theme::card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            theme::section(ui, "No transfers yet");
            theme::caption(
                ui,
                "Choose Send file or drop a file onto a device on Overview.",
            );
        });
    }
    for (title, finished) in [("In progress", false), ("Recent transfers", true)] {
        let mut rows = state
            .transfers
            .iter()
            .rev()
            .filter(|row| (row.path.is_some() || row.failed.is_some()) == finished)
            .peekable();
        if rows.peek().is_some() {
            ui.add_space(8.0);
            theme::section(ui, title);
            for row in rows {
                transfer_card(ui, row);
            }
        }
    }
}

fn transfer_card(ui: &mut Ui, row: &TransferRow) {
    theme::card().show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        let (direction, done) = match row.direction {
            TransferDirection::Send => ("To", "Sent"),
            TransferDirection::Receive => ("From", "Received"),
        };
        let (label, tone) = if row.failed.is_some() {
            ("Failed".to_owned(), Tone::Error)
        } else if row.path.is_some() {
            (done.to_owned(), Tone::Live)
        } else {
            (format!("{:.0}%", row.fraction() * 100.0), Tone::Live)
        };
        ui.horizontal_wrapped(|ui| {
            ui.add(Label::new(RichText::new(&row.name).strong()).truncate())
                .on_hover_text(&row.name);
            theme::badge(ui, &label, tone);
        });
        let bytes = if row.path.is_none() && row.failed.is_none() {
            format!("{} of {}", row.done_text(), row.size_text())
        } else {
            row.size_text()
        };
        theme::caption(ui, format!("{direction} {}  ·  {bytes}", row.peer));
        if let Some(reason) = &row.failed {
            ui.label(RichText::new(reason).color(theme::ERROR));
        } else if let Some(path) = &row.path {
            if row.direction == TransferDirection::Receive {
                ui.label(RichText::new(format!("Saved to {path}")).color(theme::MUTED));
            }
        } else {
            ui.add(
                egui::ProgressBar::new(row.fraction())
                    .fill(theme::ACCENT)
                    .desired_height(5.0),
            );
        }
    });
}

fn settings_page(
    ui: &mut Ui,
    state: &UiState,
    requests: &Requests,
    buffers: &mut PanelBuffers,
    wide: bool,
    stopping: bool,
) {
    ui.heading("Settings");
    ui.horizontal_wrapped(|ui| {
        for (item, name) in [
            (Settings::Input, "Input"),
            (Settings::Network, "Network"),
            (Settings::Trust, "Trusted devices"),
            (Settings::Support, "Support"),
        ] {
            if ui
                .add(egui::Button::new(name).selected(buffers.settings == item))
                .clicked()
            {
                buffers.settings = item;
            }
        }
    });
    ui.add_space(4.0);
    match buffers.settings {
        Settings::Input => input_settings(ui, state, requests, wide),
        Settings::Network => network_settings(ui, state, requests, buffers),
        Settings::Trust => trust_settings(ui, state, buffers),
        Settings::Support => support_settings(ui, state, buffers, stopping),
    }
}

fn input_settings(ui: &mut Ui, state: &UiState, requests: &Requests, wide: bool) {
    theme::card().show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        for (heading, description, action, status, request) in [
            (
                "Capture",
                "Share this device’s keyboard and mouse.",
                "Enable capture",
                state.capture,
                FrontendRequest::EnableCapture,
            ),
            (
                "Receive input",
                "Use another device’s keyboard and mouse here.",
                "Enable receiving input",
                state.emulation,
                FrontendRequest::EnableEmulation,
            ),
        ] {
            setting_row(ui, wide, heading, description, |ui| {
                if state.link != DaemonLink::Connected {
                    theme::badge(ui, "Status unavailable", Tone::Neutral);
                } else if status == Status::Enabled {
                    theme::badge(ui, "Enabled", Tone::Live);
                } else if theme::action(ui, action, Tone::Warning, None).clicked() {
                    send(requests, request);
                }
            });
            ui.separator();
        }
        let reason = link_reason(state);
        setting_row(
            ui,
            wide,
            "Reload session",
            "Release everything and rebuild sharing fresh. The manual fix when input \
             stops crossing or anything looks stuck — no restart needed.",
            |ui| {
                if theme::action(ui, "Reload", Tone::Neutral, reason).clicked() {
                    send(requests, FrontendRequest::ReloadSession);
                }
            },
        );
        setting_row(
            ui,
            wide,
            "Clipboard",
            "Resend text to connected, compatible devices.",
            |ui| {
                if theme::action(ui, "Resync clipboard", Tone::Neutral, reason).clicked() {
                    send(requests, FrontendRequest::ResyncClipboard);
                }
            },
        );
        if let Some(reason) = reason {
            theme::caption(ui, reason);
        }
    });
}

fn setting_row(
    ui: &mut Ui,
    wide: bool,
    label: &str,
    description: &str,
    control: impl FnOnce(&mut Ui),
) {
    let description = |ui: &mut Ui| {
        ui.label(RichText::new(label).strong());
        theme::caption(ui, description);
    };
    if wide {
        ui.horizontal(|ui| {
            ui.vertical(description);
            ui.with_layout(Layout::right_to_left(Align::Center), control);
        });
    } else {
        description(ui);
        control(ui);
    }
}

fn network_settings(ui: &mut Ui, state: &UiState, requests: &Requests, buffers: &mut PanelBuffers) {
    let (last, port) = buffers
        .port
        .get_or_insert_with(|| (state.port, state.port.to_string()));
    if *last != state.port {
        *last = state.port;
        *port = state.port.to_string();
    }
    theme::card().show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        let label = ui.label(RichText::new("Local listen port").strong());
        ui.horizontal_wrapped(|ui| {
            ui.add(egui::TextEdit::singleline(port).desired_width(82.0))
                .labelled_by(label.id);
            let value = parse_port(port);
            let reason = link_reason(state).or(value
                .is_none()
                .then_some("Enter a port between 1 and 65535."));
            if theme::action(ui, "Apply", Tone::Live, reason).clicked() {
                if let Some(value) = value {
                    send(requests, FrontendRequest::ChangePort(value));
                }
            }
        });
        if parse_port(port).is_none() {
            ui.colored_label(theme::ERROR, "Enter a port between 1 and 65535.");
        }
        if let Some(error) = &state.port_error {
            ui.colored_label(theme::ERROR, error);
        }
        theme::caption(ui, format!("Current port: {}", state.port));
    });
}

fn trust_settings(ui: &mut Ui, state: &UiState, buffers: &mut PanelBuffers) {
    theme::card().show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.label(RichText::new("This device’s fingerprint").strong());
        if let Some(fingerprint) = &state.own_fingerprint {
            dialogs::show_fingerprint(ui, fingerprint);
        } else {
            theme::caption(ui, "Waiting for the local service.");
        }
    });
    if !state.pending_approvals.is_empty() {
        theme::section(ui, "Pending approvals");
        for fingerprint in &state.pending_approvals {
            ui.push_id(fingerprint, |ui| {
                theme::card().show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    dialogs::fingerprint_preview(ui, fingerprint);
                    let approving = buffers
                        .approval
                        .as_ref()
                        .is_some_and(|(pending, _)| pending == fingerprint);
                    let review = theme::action(
                        ui,
                        if approving {
                            "Approving…"
                        } else {
                            "Review pairing"
                        },
                        Tone::Live,
                        link_reason(state)
                            .or(approving.then_some("Waiting for the local service.")),
                    );
                    if review.clicked() {
                        buffers.open(
                            review.id,
                            Dialog::Pair {
                                fingerprint: fingerprint.clone(),
                                name: String::new(),
                            },
                        );
                    }
                });
            });
        }
    }
    theme::section(ui, "Trusted devices");
    if state.authorized.is_empty() {
        theme::caption(ui, "No trusted devices yet.");
    }
    let mut authorized: Vec<_> = state.authorized.iter().collect();
    authorized.sort_unstable_by_key(|(fingerprint, name)| (*name, *fingerprint));
    for (fingerprint, name) in authorized {
        ui.push_id(fingerprint, |ui| {
            theme::card().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.label(RichText::new(name).strong());
                ui.horizontal_wrapped(|ui| {
                    let view = theme::button(ui, "View fingerprint");
                    if view.clicked() {
                        buffers.open(view.id, Dialog::Fingerprint(fingerprint.clone()));
                    }
                    let revoke = theme::action(ui, "Revoke", Tone::Error, link_reason(state));
                    if revoke.clicked() {
                        buffers.open(
                            revoke.id,
                            Dialog::Confirm(Confirmation::Revoke(
                                fingerprint.clone(),
                                name.clone(),
                            )),
                        );
                    }
                });
            });
        });
    }
}

fn support_settings(ui: &mut Ui, state: &UiState, buffers: &mut PanelBuffers, stopping: bool) {
    theme::card().show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        if let Some((_, hint)) = buffers.hint.as_ref() {
            release_keys(ui, hint);
        }
        #[cfg(any(windows, target_os = "linux"))]
        {
            ui.separator();
            ui.label(RichText::new("Emergency release").strong());
            let keys = if cfg!(windows) {
                "Left Ctrl + Left Shift + Left Win + Left Alt + Esc"
            } else {
                "Left Ctrl + Left Shift + Left Super + Left Alt + Esc"
            };
            theme::caption(ui, keys);
            let message = if cfg!(windows) {
                "Releases input and stops the local service."
            } else {
                "On X11, releases input and stops the local service."
            };
            theme::caption(ui, message);
        }
    });
    theme::section(ui, "Recent events");
    if state.notices.is_empty() {
        theme::caption(ui, "No recent events.");
    }
    for notice in state.notices.iter().rev() {
        theme::caption(ui, notice);
    }
    ui.separator();
    service_badge(ui, state.link);
    if state.link == DaemonLink::Stopped {
        theme::caption(ui, "Reopen Crossover to start the local service again.");
    }
    let unavailable = if stopping {
        Some("Waiting for the service to stop.")
    } else if state.link == DaemonLink::Stopped {
        Some("The local service is stopped.")
    } else {
        None
    };
    let response = theme::action(
        ui,
        if stopping {
            "Stopping…"
        } else {
            "Stop local service"
        },
        Tone::Error,
        unavailable,
    );
    if response.clicked() {
        buffers.open(response.id, Dialog::Confirm(Confirmation::Stop));
    }
    if theme::button(ui, "Quit Crossover").clicked() {
        buffers.quit_requested = true;
    }
}

fn release_keys(ui: &mut Ui, hint: &ReleaseHint) {
    let title = |ui: &mut Ui| {
        ui.label(RichText::new("Release keys").strong().size(13.0));
        theme::caption(ui, hint.instruction);
    };
    let keys = |ui: &mut Ui| {
        for key in &hint.keys {
            theme::keycap(ui, key);
        }
    };
    if ui.available_width() < 520.0 {
        ui.horizontal_wrapped(title);
        ui.horizontal_wrapped(keys);
    } else {
        ui.horizontal_wrapped(|ui| {
            title(ui);
            keys(ui);
        });
    }
}

fn link_reason(state: &UiState) -> Option<&'static str> {
    (state.link != DaemonLink::Connected).then_some("Connect to the local service first.")
}

fn peer_action_unavailable(
    state: &UiState,
    peer: &Peer,
    capable: bool,
    action: &str,
) -> Option<String> {
    link_reason(state).map(str::to_owned).or_else(|| {
        if !peer.state.alive {
            Some("Device is offline.".to_owned())
        } else if !capable {
            Some(format!("{action} is unavailable on this device’s build."))
        } else {
            None
        }
    })
}

fn start_file_picker(peer: &Peer, buffers: &mut PanelBuffers) {
    let (sender, result) = mpsc::channel();
    match std::thread::Builder::new()
        .name("crossover-file-picker".into())
        .spawn(move || {
            let _ = sender.send(rfd::FileDialog::new().set_title("Send file").pick_file());
        }) {
        Ok(_) => {
            buffers.picker = Some(FilePicker {
                handle: peer.handle,
                config: peer.config.clone(),
                result,
            })
        }
        Err(error) => buffers.feedback = Some(format!("Could not open the file picker: {error}")),
    }
}

fn poll_file_picker(state: &UiState, requests: &Requests, buffers: &mut PanelBuffers) {
    let Some(picker) = &buffers.picker else {
        return;
    };
    match picker.result.try_recv() {
        Ok(Some(path)) => {
            let handle = picker.handle;
            let target = state
                .peers
                .get(&handle)
                .filter(|peer| matches_config(peer, &picker.config));
            buffers.picker = None;
            if let Some(peer) = target {
                if let Some(reason) = peer_action_unavailable(
                    state,
                    peer,
                    peer.supports_file_transfer(),
                    "File transfer",
                ) {
                    buffers.feedback = Some(reason);
                } else {
                    send_file(requests, handle, path, buffers);
                }
            } else {
                buffers.feedback =
                    Some("The selected device changed while picking a file.".to_owned());
            }
        }
        Ok(None) | Err(mpsc::TryRecvError::Disconnected) => {
            buffers.picker = None;
        }
        Err(mpsc::TryRecvError::Empty) => {}
    }
}

fn send_file(requests: &Requests, handle: ClientHandle, path: PathBuf, buffers: &mut PanelBuffers) {
    match path.into_os_string().into_string() {
        Ok(path) => {
            if send(requests, FrontendRequest::SendFile(handle, path)) {
                buffers.feedback = None;
                buffers.page = Page::Transfers;
            } else {
                buffers.feedback = Some("Could not send the file to the local service.".to_owned());
            }
        }
        Err(_) => {
            buffers.feedback =
                Some("The file path contains characters Crossover couldn’t read.".to_owned())
        }
    }
}

fn send(requests: &Requests, request: FrontendRequest) -> bool {
    match requests.try_send(request) {
        Ok(()) => true,
        Err(error) => {
            log::error!("failed to queue frontend request: {error}");
            false
        }
    }
}

fn show_dialog(
    ctx: &egui::Context,
    state: &mut UiState,
    requests: &Requests,
    stop: &async_channel::Sender<()>,
    buffers: &mut PanelBuffers,
) {
    let Some(mut dialog) = buffers.dialog.take() else {
        return;
    };
    let action = dialogs::show(
        ctx,
        &mut dialog,
        state,
        buffers.pending_device.is_some(),
        buffers.feedback.as_deref(),
    );
    use dialogs::Decision;
    let close = match action {
        Decision::Wait => false,
        Decision::Cancel => {
            buffers.feedback = None;
            true
        }
        Decision::Configure {
            handle,
            config,
            active,
        } => {
            if send(
                requests,
                FrontendRequest::ConfigureDevice {
                    handle,
                    config: config.clone(),
                    active,
                },
            ) {
                buffers.pending_device = Some(PendingDevice {
                    handle,
                    config,
                    active,
                    started: Instant::now(),
                });
                buffers.feedback = None;
            } else {
                buffers.feedback = Some("Could not send changes to the local service.".to_owned());
            }
            false
        }
        Decision::Resolve(handle) => {
            send(requests, FrontendRequest::ResolveDns(handle));
            false
        }
        Decision::Approve(fingerprint, name) => {
            if send(
                requests,
                FrontendRequest::AuthorizeKey(name, fingerprint.clone()),
            ) {
                buffers.approval = Some((fingerprint, Instant::now()));
                true
            } else {
                buffers.feedback =
                    Some("Could not request approval from the local service.".to_owned());
                false
            }
        }
        Decision::Deny(fingerprint) => {
            state
                .pending_approvals
                .retain(|entry| entry != &fingerprint);
            true
        }
        Decision::Recipient(handle) => {
            if let Some(peer) = state.peers.get(&handle) {
                start_file_picker(peer, buffers);
            }
            true
        }
        Decision::Confirm(confirmation) => {
            let sent = match confirmation {
                Confirmation::Lock(handle, _) => send(requests, FrontendRequest::LockPeer(handle)),
                Confirmation::Remove(handle, _) => send(requests, FrontendRequest::Delete(handle)),
                Confirmation::Revoke(fingerprint, _) => {
                    send(requests, FrontendRequest::RemoveAuthorizedKey(fingerprint))
                }
                Confirmation::Stop => stop.try_send(()).is_ok(),
            };
            if !sent {
                buffers.feedback =
                    Some("Could not send the action to the local service.".to_owned());
            }
            sent
        }
    };
    if close {
        buffers.close_dialog(ctx);
    } else {
        buffers.dialog = Some(dialog);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overview_tabs_and_add_device_are_reachable_by_pointer() {
        let context = egui::Context::default();
        theme::apply(&context);
        let mut window = TestWindow {
            context,
            state: UiState {
                link: DaemonLink::Connected,
                capture: Status::Enabled,
                emulation: Status::Enabled,
                ..UiState::default()
            },
            buffers: PanelBuffers::default(),
        };
        window.frame(Vec::new());

        window.click(169.0, 22.0);
        assert!(window.buffers.page == Page::Transfers);
        window.click(279.0, 22.0);
        assert!(window.buffers.page == Page::Settings);
        window.click(65.0, 22.0);
        assert!(window.buffers.page == Page::Overview);
        window.click(638.0, 309.0);
        assert!(matches!(window.buffers.dialog, Some(Dialog::Device(_))));
    }

    struct TestWindow {
        context: egui::Context,
        state: UiState,
        buffers: PanelBuffers,
    }

    impl TestWindow {
        fn frame(&mut self, events: Vec<egui::Event>) {
            let input = egui::RawInput {
                events,
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    vec2(716.0, 600.0),
                )),
                ..egui::RawInput::default()
            };
            let (requests, _requests_rx) = async_channel::unbounded();
            let (stop, _stop_rx) = async_channel::unbounded();
            let mut output = self.context.run_ui(input, |ui| {
                draw(
                    &mut self.state,
                    ui,
                    &requests,
                    &stop,
                    &mut self.buffers,
                    false,
                );
            });
            // The harness never renders, so nothing applies the
            // font-atlas texture deltas. Dropping them with `set`
            // entries still pending trips epaint's unapplied-deltas
            // drop assertion on the next frame; consume them here.
            output.textures_delta.clear();
        }

        fn click(&mut self, x: f32, y: f32) {
            let pos = egui::pos2(x, y);
            self.frame(vec![egui::Event::PointerMoved(pos)]);
            for pressed in [true, false] {
                self.frame(vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                }]);
            }
        }
    }
}
