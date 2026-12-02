//! Modal forms. They produce explicit decisions for the IPC-facing panel.
use eframe::egui::{self, Align, Id, Label, Layout, Modal, RichText, ScrollArea, TextEdit, Ui};
use lan_mouse_ipc::{ClientConfig, ClientHandle, Position};

use crate::device_form::{DeviceEditor, EDGES, FormError, edge_name};
use crate::state::{DaemonLink, UiState};
use crate::theme::{self, Tone};

pub enum Dialog {
    Device(Box<DeviceEditor>),
    Pair { fingerprint: String, name: String },
    Fingerprint(String),
    PickRecipient,
    Confirm(Confirmation),
}

#[derive(Clone)]
pub enum Confirmation {
    Lock(ClientHandle, String),
    Remove(ClientHandle, String),
    Revoke(String, String),
    Stop,
}

pub enum Decision {
    Wait,
    Cancel,
    Configure {
        handle: Option<ClientHandle>,
        config: ClientConfig,
        active: bool,
    },
    Resolve(ClientHandle),
    Approve(String, String),
    Deny(String),
    Recipient(ClientHandle),
    Confirm(Confirmation),
}

pub fn show(
    ctx: &egui::Context,
    dialog: &mut Dialog,
    state: &UiState,
    applying: bool,
    feedback: Option<&str>,
) -> Decision {
    let frame = theme::card()
        .fill(theme::BG)
        .inner_margin(egui::Margin::same(16));
    let size = ctx.content_rect().size();
    let modal = Modal::new(Id::unique("crossover-dialog"))
        .frame(frame)
        .show(ctx, |ui| {
            let width = (size.x - 52.0).clamp(200.0, 540.0);
            ui.set_width(width);
            ScrollArea::vertical()
                .auto_shrink([false, true])
                .max_height((size.y - 56.0).max(100.0))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    match dialog {
                        Dialog::Device(editor) => {
                            device_editor(ui, editor, state, applying, feedback)
                        }
                        Dialog::Pair { fingerprint, name } => {
                            pair(ui, fingerprint, name, state, feedback)
                        }
                        Dialog::Fingerprint(fingerprint) => {
                            ui.heading("Device fingerprint");
                            show_fingerprint(ui, fingerprint);
                            footer(ui, |ui| {
                                if theme::button(ui, "Close").clicked() {
                                    Decision::Cancel
                                } else {
                                    Decision::Wait
                                }
                            })
                        }
                        Dialog::PickRecipient => recipient(ui, state),
                        Dialog::Confirm(confirmation) => confirm(ui, confirmation, state, feedback),
                    }
                })
                .inner
        });
    if !matches!(modal.inner, Decision::Wait) {
        return modal.inner;
    }
    if modal.should_close() && !applying {
        if let Dialog::Device(editor) = dialog {
            if editor.confirm_remove {
                editor.confirm_remove = false;
                return Decision::Wait;
            }
            if editor.original != editor.draft && !editor.confirm_discard {
                editor.confirm_discard = true;
                return Decision::Wait;
            }
            if editor.confirm_discard {
                // a second Escape on the discard prompt confirms the
                // discard: toggling the flag back off would close the
                // prompt only to re-open it on the next Escape, cycling
                // forever (integration review finding 3)
                editor.confirm_discard = false;
                return Decision::Cancel;
            }
        }
        return Decision::Cancel;
    }
    Decision::Wait
}

fn device_editor(
    ui: &mut Ui,
    editor: &mut DeviceEditor,
    state: &UiState,
    applying: bool,
    feedback: Option<&str>,
) -> Decision {
    if editor.confirm_discard {
        ui.heading("Discard changes?");
        theme::caption(ui, "The changes in this form haven’t been applied.");
        return footer(ui, |ui| {
            if theme::action(ui, "Discard changes", Tone::Error, None).clicked() {
                Decision::Cancel
            } else {
                if theme::button(ui, "Keep editing").clicked() {
                    editor.confirm_discard = false;
                }
                Decision::Wait
            }
        });
    }
    let peer = editor.handle.and_then(|handle| state.peers.get(&handle));
    if editor.confirm_remove {
        if let Some(peer) = peer {
            let action = confirm(
                ui,
                &Confirmation::Remove(peer.handle, peer.label()),
                state,
                feedback,
            );
            if matches!(action, Decision::Cancel) {
                editor.confirm_remove = false;
                return Decision::Wait;
            }
            return action;
        }
        editor.confirm_remove = false;
    }
    let editing = editor.handle.is_some();
    let title = peer.map_or_else(
        || "Add device".to_owned(),
        |peer| format!("Edit {}", peer.label()),
    );
    ui.heading(title);
    if !editing {
        theme::caption(
            ui,
            "Enter the other computer’s address on your local network.",
        );
    }
    if let Some(message) = feedback {
        ui.colored_label(theme::ERROR, message);
    }
    if editing && peer.is_none() {
        ui.colored_label(theme::ERROR, "This device is no longer in the device list.");
    }
    let mut resolve = None;
    ui.add_enabled_ui(!applying, |ui| {
        let invalid = editor
            .show_validation
            .then(|| editor.draft.validate().err())
            .flatten();
        let address_label = if editor.advanced && !editor.draft.fixed_ips.trim().is_empty() {
            "Host or IP address (optional with fixed IPs)"
        } else {
            "Host or IP address"
        };
        let host_error = matches!(invalid, Some(FormError::Endpoint));
        let port_error = matches!(invalid, Some(FormError::Port));
        if ui.available_width() >= 405.0 {
            ui.horizontal_top(|ui| {
                let width = ui.available_width() - 92.0;
                ui.vertical(|ui| {
                    ui.set_width(width);
                    let response = field(ui, address_label, &mut editor.draft.endpoint, "desk-02");
                    focus_address(editor, &response);
                    if host_error {
                        ui.colored_label(theme::ERROR, FormError::Endpoint.to_string());
                    }
                });
                ui.vertical(|ui| {
                    ui.set_width(80.0);
                    field(ui, "Port", &mut editor.draft.port, "4242");
                    if port_error {
                        ui.colored_label(theme::ERROR, "1–65535");
                    }
                });
            });
        } else {
            let response = field(ui, address_label, &mut editor.draft.endpoint, "desk-02");
            focus_address(editor, &response);
            if host_error {
                ui.colored_label(theme::ERROR, FormError::Endpoint.to_string());
            }
            field(ui, "Port", &mut editor.draft.port, "4242");
            if port_error {
                ui.colored_label(theme::ERROR, FormError::Port.to_string());
            }
        }
        ui.label(RichText::new("Screen edge").strong());
        edge_choices(ui, &mut editor.draft.edge);
        if editing {
            ui.checkbox(&mut editor.draft.active, "Enable edge switching");
        } else {
            theme::caption(ui, "Move the pointer past this edge to reach the device.");
        }
        if editor.draft.active
            && state.peers.values().any(|entry| {
                entry.state.active
                    && entry.config.pos == editor.draft.edge
                    && Some(entry.handle) != editor.handle
            })
        {
            ui.colored_label(
                theme::WARN,
                "The other device on this edge will have edge switching turned off.",
            );
        }
        if editing {
            if ui
                .selectable_label(
                    editor.advanced,
                    if editor.advanced {
                        "▾  Advanced"
                    } else {
                        "▸  Advanced"
                    },
                )
                .clicked()
            {
                editor.advanced = !editor.advanced;
            }
            if editor.advanced {
                if let Some(peer) = peer {
                    theme::caption(
                        ui,
                        format!(
                            "Resolved address: {}",
                            peer.endpoint().unwrap_or_else(|| "Unavailable".to_owned())
                        ),
                    );
                    let reason = if state.link != DaemonLink::Connected {
                        Some("The local service is disconnected.")
                    } else if peer.config.hostname.as_deref() != Some(editor.draft.endpoint.trim())
                        || peer.config.hostname.is_none()
                    {
                        Some("Save a hostname before resolving it.")
                    } else {
                        None
                    };
                    if theme::action(ui, "Resolve DNS", Tone::Neutral, reason).clicked() {
                        resolve = Some(peer.handle);
                    }
                    if peer.state.resolving {
                        theme::caption(ui, "Resolving address…");
                    }
                }
                field(
                    ui,
                    "Fixed IP addresses",
                    &mut editor.draft.fixed_ips,
                    "192.168.1.42, fe80::1",
                );
                if let Some(FormError::FixedIp(address)) = invalid {
                    ui.colored_label(theme::ERROR, FormError::FixedIp(address).to_string());
                }
                field(ui, "Enter command", &mut editor.draft.enter, "Optional");
                field(ui, "Leave command", &mut editor.draft.leave, "Optional");
            }
        }
    });
    if let Some(handle) = resolve {
        return Decision::Resolve(handle);
    }

    let unavailable = if applying {
        Some("Waiting for the local service.")
    } else if state.link != DaemonLink::Connected {
        Some("The local service is disconnected.")
    } else if editing && peer.is_none() {
        Some("This device was removed.")
    } else {
        None
    };
    let save = if applying {
        "Applying…"
    } else if editing {
        "Save changes"
    } else {
        "Add device"
    };
    let decision = footer(ui, |ui| {
        if theme::action(ui, save, Tone::Live, unavailable).clicked() {
            match editor.draft.validate() {
                Ok(config) => {
                    return Decision::Configure {
                        handle: editor.handle,
                        config,
                        active: editor.draft.active,
                    };
                }
                Err(FormError::FixedIp(_)) => {
                    editor.advanced = true;
                }
                Err(_) => {}
            }
            editor.show_validation = true;
        }
        if theme::action(
            ui,
            "Cancel",
            Tone::Neutral,
            applying.then_some("Waiting for the local service."),
        )
        .clicked()
        {
            if editor.original != editor.draft {
                editor.confirm_discard = true;
            } else {
                return Decision::Cancel;
            }
        }
        Decision::Wait
    });
    if peer.is_some() && theme::action(ui, "Remove device", Tone::Error, unavailable).clicked() {
        editor.confirm_remove = true;
    }
    decision
}

fn field(ui: &mut Ui, label: &str, value: &mut String, placeholder: &str) -> egui::Response {
    let label = ui.label(RichText::new(label).size(13.0).color(theme::MUTED).strong());
    ui.add_sized(
        [ui.available_width(), 32.0],
        TextEdit::singleline(value).hint_text(placeholder),
    )
    .labelled_by(label.id)
}

fn focus_address(editor: &mut DeviceEditor, response: &egui::Response) {
    if editor.focus_address {
        response.request_focus();
        editor.focus_address = false;
    }
}

fn edge_choices(ui: &mut Ui, selected: &mut Position) {
    ui.horizontal_wrapped(|ui| {
        for (index, edge) in EDGES.into_iter().enumerate() {
            let response = ui.add(egui::Button::new(edge_name(edge)).selected(*selected == edge));
            if response.clicked() {
                *selected = edge;
            }
            if response.has_focus() {
                let offset = ui.input_mut(|input| {
                    if input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowRight) {
                        Some(1)
                    } else if input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowLeft) {
                        Some(EDGES.len() - 1)
                    } else {
                        None
                    }
                });
                if let Some(offset) = offset {
                    *selected = EDGES[(index + offset) % EDGES.len()];
                    ui.data_mut(|data| {
                        data.insert_temp(Id::unique("focus-edge-choice"), *selected)
                    });
                }
            }
            if ui.data(|data| data.get_temp::<Position>(Id::unique("focus-edge-choice")))
                == Some(edge)
            {
                response.request_focus();
                ui.data_mut(|data| data.remove::<Position>(Id::unique("focus-edge-choice")));
            }
        }
    });
}

fn pair(
    ui: &mut Ui,
    fingerprint: &str,
    name: &mut String,
    state: &UiState,
    feedback: Option<&str>,
) -> Decision {
    ui.heading("Approve device");
    theme::caption(
        ui,
        "Compare the full fingerprint on the other computer before approving.",
    );
    theme::caption(
        ui,
        "On the other computer, open Settings → Trusted devices.",
    );
    theme::card().show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.label(RichText::new("Device fingerprint").strong());
        show_fingerprint(ui, fingerprint);
    });
    field(
        ui,
        "Device name (optional)",
        name,
        "Name for the trusted device",
    );
    if let Some(message) = feedback {
        ui.colored_label(theme::ERROR, message);
    }
    footer(ui, |ui| {
        let unavailable = if state.link != DaemonLink::Connected {
            Some("The local service is disconnected.")
        } else if !state
            .pending_approvals
            .iter()
            .any(|value| value == fingerprint)
        {
            Some("The request is no longer pending.")
        } else {
            None
        };
        if theme::action(ui, "Approve", Tone::Live, unavailable).clicked() {
            let label = name.trim();
            let label = if label.is_empty() {
                // keep the original default approval description
                // (integration review finding 4)
                "approved via Crossover UI"
            } else {
                label
            };
            return Decision::Approve(fingerprint.to_owned(), label.to_owned());
        }
        if theme::button(ui, "Deny").clicked() {
            Decision::Deny(fingerprint.to_owned())
        } else {
            Decision::Wait
        }
    })
}

pub fn show_fingerprint(ui: &mut Ui, fingerprint: &str) {
    let groups = ((ui.available_width() / 22.0) as usize).clamp(4, 16);
    let parts: Vec<_> = fingerprint.split(':').collect();
    let mut wrapped = String::new();
    for (index, part) in parts.iter().enumerate() {
        if index != 0 {
            wrapped.push(':');
            if index % groups == 0 {
                wrapped.push('\n');
            }
        }
        wrapped.push_str(part);
    }
    ui.add(
        Label::new(RichText::new(wrapped).monospace().color(theme::MUTED))
            .wrap()
            .selectable(true),
    );
    if theme::button(ui, "Copy").clicked() {
        ui.ctx().copy_text(fingerprint.to_owned());
    }
}

pub fn fingerprint_preview(ui: &mut Ui, fingerprint: &str) {
    let label = fingerprint.chars().take(17).collect::<String>();
    theme::caption(ui, format!("{label}…")).on_hover_text(fingerprint);
}

fn recipient(ui: &mut Ui, state: &UiState) -> Decision {
    ui.heading("Send file");
    theme::caption(ui, "Choose the device to receive the file.");
    if state.link == DaemonLink::Connected {
        for peer in state
            .peers
            .values()
            .filter(|peer| peer.state.alive && peer.supports_file_transfer())
        {
            if theme::button(ui, &peer.label()).clicked() {
                return Decision::Recipient(peer.handle);
            }
        }
    }
    footer(ui, |ui| {
        if theme::button(ui, "Cancel").clicked() {
            Decision::Cancel
        } else {
            Decision::Wait
        }
    })
}

fn confirm(
    ui: &mut Ui,
    confirmation: &Confirmation,
    state: &UiState,
    feedback: Option<&str>,
) -> Decision {
    let connected = state.link == DaemonLink::Connected;
    let (title, message, action, allowed) = match confirmation {
        Confirmation::Lock(handle, name) => (
            "Lock device?",
            format!("Lock {name} now? This may interrupt input on that computer."),
            "Lock device",
            connected
                && state.peers.get(handle).is_some_and(|peer| {
                    peer.label() == *name && peer.state.alive && peer.supports_remote_lock()
                }),
        ),
        Confirmation::Remove(handle, name) => (
            "Remove device?",
            format!(
                "Remove {name} from the screen layout? Its trusted fingerprint stays until you revoke it."
            ),
            "Remove device",
            connected
                && state
                    .peers
                    .get(handle)
                    .is_some_and(|peer| peer.label() == *name),
        ),
        Confirmation::Revoke(fingerprint, name) => (
            "Revoke trust?",
            format!(
                "Revoke trust for {name}? That fingerprint will need approval to connect again."
            ),
            "Revoke",
            connected && state.authorized.contains_key(fingerprint),
        ),
        Confirmation::Stop => (
            "Stop local service?",
            "Sharing and transfers will stop. Reopen Crossover to start the service again."
                .to_owned(),
            "Stop local service",
            state.link != DaemonLink::Stopped,
        ),
    };
    ui.heading(title);
    theme::caption(ui, message);
    if let Confirmation::Revoke(fingerprint, _) = confirmation {
        show_fingerprint(ui, fingerprint);
    }
    if let Some(message) = feedback {
        ui.colored_label(theme::ERROR, message);
    }
    footer(ui, |ui| {
        if theme::action(
            ui,
            action,
            Tone::Error,
            (!allowed).then_some("This action is currently unavailable."),
        )
        .clicked()
        {
            Decision::Confirm(confirmation.clone())
        } else if theme::button(ui, "Cancel").clicked() {
            Decision::Cancel
        } else {
            Decision::Wait
        }
    })
}

fn footer(ui: &mut Ui, content: impl FnOnce(&mut Ui) -> Decision) -> Decision {
    ui.add_space(8.0);
    ui.separator();
    ui.with_layout(Layout::right_to_left(Align::Center), content)
        .inner
}
