//! Screen-edge diagram and the device status labels shared with its rows.
use eframe::egui::{
    self, Align, Color32, Label, Pos2, Rect, RichText, Role, Sense, Stroke, StrokeKind, Ui,
    WidgetInfo, pos2, vec2,
};
use lan_mouse_ipc::{Position, Status};

use crate::device_form::edge_name;
use crate::state::{DaemonLink, Dot, Peer, UiState};
use crate::theme::{self, Tone};

pub fn peer_status(peer: &Peer, link: DaemonLink) -> (&'static str, Tone) {
    if link != DaemonLink::Connected {
        return ("Status unavailable", Tone::Neutral);
    }
    let state = &peer.state;
    match peer.dot() {
        Dot::Green => ("Input ready", Tone::Live),
        Dot::Incoming => ("Connected · Incoming", Tone::Live),
        Dot::Amber if !state.peer_input_ready => ("Peer input unavailable", Tone::Warning),
        Dot::Amber => ("Edge switching off", Tone::Warning),
        Dot::Red => ("Offline", Tone::Error),
        Dot::Gray if state.resolving => ("Resolving address", Tone::Neutral),
        Dot::Gray if peer.config.hostname.is_some() => ("Address not resolved", Tone::Warning),
        Dot::Gray => ("Address needed", Tone::Neutral),
    }
}

pub fn screen_layout(ui: &mut Ui, state: &UiState, peer: Option<&Peer>, wide: bool) -> bool {
    let ready = state.capture == Status::Enabled
        && peer.is_some_and(|peer| state.link == DaemonLink::Connected && peer.dot() == Dot::Green);
    let edge = peer.map(|peer| peer.config.pos);
    let vertical = matches!(edge, Some(Position::Top | Position::Bottom));
    let (height, node_height) = if vertical {
        if wide { (247.0, 70.0) } else { (204.0, 53.0) }
    } else if wide {
        (176.0, 82.0)
    } else {
        (121.0, 55.0)
    };
    let footer_height = if wide { 38.0 } else { 42.0 };
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
    let area = Rect::from_min_max(rect.min, pos2(rect.right(), rect.bottom() - footer_height));
    let painter = ui.painter().clone();
    painter.rect(
        rect,
        8.0,
        theme::STAGE,
        Stroke::new(1.0, theme::BORDER),
        StrokeKind::Inside,
    );
    let grid = Color32::from_rgb(38, 56, 66);
    if wide && ui.is_rect_visible(rect) {
        for x in (16..(area.width() as u32).saturating_sub(8)).step_by(16) {
            for y in (16..(area.height() as u32).saturating_sub(5)).step_by(16) {
                painter.circle_filled(area.min + vec2(x as f32, y as f32), 0.75, grid);
            }
        }
    }

    let width = if wide {
        194.0
    } else {
        ((area.width() - 36.0) / 2.0).clamp(80.0, 150.0)
    };
    let size = vec2(width, node_height);
    let center = area.center() - vec2(0.0, if wide { 4.0 } else { 2.0 });
    let spread_x = (area.width() - width) * if wide { 0.365 } else { 0.415 };
    let spread_y = (area.height() - node_height) * 0.40;
    let offset = match edge {
        Some(Position::Left) => vec2(-spread_x, 0.0),
        Some(Position::Right) => vec2(spread_x, 0.0),
        Some(Position::Top) => vec2(0.0, -spread_y),
        Some(Position::Bottom) => vec2(0.0, spread_y),
        None => vec2(0.0, 0.0),
    };
    let local = Rect::from_center_size(center - offset, size);
    node(
        ui,
        local,
        "This device",
        local_platform(),
        true,
        wide,
        false,
    );
    let mut selected = false;
    if let Some(peer) = peer {
        let remote = Rect::from_center_size(center + offset, size);
        let title = peer.label();
        let edge = format!("{} edge", edge_name(peer.config.pos));
        let response = ui.interact(remote, ui.scope_id().with("diagram-peer"), Sense::click());
        response.widget_info(|| WidgetInfo::labeled(Role::Button, true, &title));
        selected = response.clicked();
        node(
            ui,
            remote,
            &title,
            &edge,
            false,
            wide,
            response.has_focus() || response.hovered(),
        );
        response.on_hover_text(title);
        let direction = offset.normalized();
        let half = if vertical {
            node_height / 2.0
        } else {
            width / 2.0
        };
        let source = local.center() + direction * half;
        let destination = remote.center() - direction * half;
        let color = if ready { theme::ACCENT } else { grid };
        let gap = source.distance(destination);
        let mut travel = 3.0;
        while travel < gap - 2.0 {
            painter.line_segment(
                [
                    source + direction * travel,
                    source + direction * (travel + 3.0).min(gap - 2.0),
                ],
                Stroke::new(1.0, color),
            );
            travel += 7.0;
        }
        if ready {
            let perpendicular = vec2(-direction.y, direction.x);
            let edge_stroke = Stroke::new(2.0, theme::ACCENT);
            let span = if vertical {
                width * 0.26
            } else {
                node_height * 0.3
            };
            for midpoint in [source, destination] {
                painter.line_segment(
                    [
                        midpoint - perpendicular * span,
                        midpoint + perpendicular * span,
                    ],
                    edge_stroke,
                );
            }
            let tip = center + direction * if wide { 13.0 } else { 4.0 };
            let back = tip - direction * 5.0;
            painter.line_segment([back + perpendicular * 5.0, tip], edge_stroke);
            painter.line_segment([tip, back - perpendicular * 5.0], edge_stroke);
            if wide && !vertical {
                let at = center - direction * 27.0 - vec2(4.0, 11.0);
                painter.line_segment(
                    [at + vec2(6.0, 11.0), at + vec2(12.0, 23.0)],
                    Stroke::new(3.5, theme::ACCENT),
                );
                painter.add(egui::Shape::convex_polygon(
                    vec![at, at + vec2(0.0, 20.0), at + vec2(17.0, 12.0)],
                    theme::ACCENT,
                    Stroke::new(1.0, theme::INK),
                ));
            }
        }
    }

    painter.line_segment(
        [area.left_bottom(), area.right_bottom()],
        Stroke::new(1.0, theme::BORDER),
    );
    let message = match (state.link, peer, ready) {
        (DaemonLink::Connected, Some(peer), _) if peer.dot() == Dot::Incoming => {
            "The other device has connected to this device.".to_owned()
        }
        (DaemonLink::Connected, _, _) if state.capture == Status::Disabled => {
            "Capture is off on this device.".to_owned()
        }
        (_, Some(peer), true) => format!(
            "Move your pointer past the {} edge to switch.",
            edge_name(peer.config.pos).to_lowercase()
        ),
        (DaemonLink::Connected, Some(peer), _)
            if peer.state.alive && !peer.state.peer_input_ready =>
        {
            "Enable receiving input on the other device.".to_owned()
        }
        (DaemonLink::Connected, Some(peer), _) if !peer.state.active => {
            "Enable edge switching in Edit.".to_owned()
        }
        (DaemonLink::Connected, Some(_), _) => {
            "Waiting for the other device to connect.".to_owned()
        }
        (DaemonLink::Connected, None, _) => "Add a device to set its screen edge.".to_owned(),
        _ => "Device status is unavailable while the local service is disconnected.".to_owned(),
    };
    painter.circle_filled(
        rect.left_bottom() + vec2(14.0, -footer_height / 2.0),
        3.0,
        if ready { theme::ACCENT } else { theme::QUIET },
    );
    let footer = Rect::from_min_max(
        area.left_bottom() + vec2(26.0, 3.0),
        rect.right_bottom() - vec2(9.0, 3.0),
    );
    let mut text_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(footer)
            .layout(egui::Layout::left_to_right(Align::Center)),
    );
    text_ui.add(Label::new(RichText::new(message).size(13.0).color(theme::MUTED)).wrap());
    selected
}

fn node(
    ui: &mut Ui,
    rect: Rect,
    title: &str,
    subtitle: &str,
    local: bool,
    wide: bool,
    highlight: bool,
) {
    let painter = ui.painter().clone();
    let fill = if local {
        Color32::from_rgb(26, 46, 49)
    } else {
        theme::CARD
    };
    let border = if highlight {
        theme::ACCENT
    } else if local {
        Color32::from_rgb(71, 117, 110)
    } else {
        Color32::from_rgb(57, 75, 86)
    };
    painter.rect(
        rect,
        8.0,
        fill,
        Stroke::new(1.0, border),
        StrokeKind::Inside,
    );
    if wide {
        let base = rect.center_bottom();
        painter.line_segment(
            [base, base + vec2(0.0, 7.0)],
            Stroke::new(2.0, theme::BORDER),
        );
        painter.line_segment(
            [base + vec2(-19.0, 8.0), base + vec2(19.0, 8.0)],
            Stroke::new(2.0, theme::BORDER),
        );
    }
    let icon_size = if wide { 34.0 } else { 22.0 };
    let icon_pos = pos2(
        rect.left() + if wide { 12.0 } else { 7.0 },
        rect.center().y - icon_size / 2.0,
    );
    let icon_rect = Rect::from_min_size(icon_pos, vec2(icon_size, icon_size));
    if wide {
        painter.rect(
            icon_rect,
            6.0,
            theme::STAGE,
            Stroke::new(1.0, theme::BORDER),
            StrokeKind::Inside,
        );
    }
    monitor(
        &painter,
        icon_rect.center(),
        if local { theme::ACCENT } else { theme::MUTED },
    );
    let x = icon_rect.right() + if wide { 12.0 } else { 6.0 };
    let title_rect = Rect::from_min_max(
        pos2(x, rect.center().y - 18.0),
        pos2(rect.right() - 6.0, rect.center().y + 1.0),
    );
    let subtitle_rect = Rect::from_min_max(
        pos2(x, rect.center().y + 3.0),
        pos2(rect.right() - 6.0, rect.center().y + 20.0),
    );
    put_line(
        ui,
        title_rect,
        RichText::new(title)
            .strong()
            .size(if wide { 17.0 } else { 13.0 }),
    );
    put_line(
        ui,
        subtitle_rect,
        RichText::new(subtitle).size(12.0).color(theme::MUTED),
    );
}

fn put_line(ui: &mut Ui, rect: Rect, text: RichText) {
    let mut text_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect)
            .layout(egui::Layout::left_to_right(Align::Center)),
    );
    text_ui.add(Label::new(text).truncate().selectable(false));
}

pub fn monitor(painter: &egui::Painter, center: Pos2, color: Color32) {
    let screen = Rect::from_center_size(center - vec2(0.0, 2.0), vec2(15.0, 10.0));
    let stroke = Stroke::new(1.4, color);
    painter.rect_stroke(screen, 1.5, stroke, StrokeKind::Inside);
    painter.line_segment([screen.center_bottom(), center + vec2(0.0, 6.0)], stroke);
    painter.line_segment([center + vec2(-4.0, 6.0), center + vec2(4.0, 6.0)], stroke);
}

fn local_platform() -> &'static str {
    match std::env::consts::OS {
        "windows" => "Windows",
        "linux" => "Linux",
        "macos" => "macOS",
        name => name,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incoming_link_keeps_peer_online_without_outbound_input() {
        let mut peer = Peer {
            handle: 0,
            config: Default::default(),
            state: lan_mouse_ipc::ClientState {
                active: true,
                ips: ["192.0.2.1".parse().unwrap()].into_iter().collect(),
                incoming_connected: true,
                ..Default::default()
            },
        };
        assert_eq!(
            peer_status(&peer, DaemonLink::Connected).0,
            "Connected · Incoming"
        );
        assert_eq!(
            peer_status(&peer, DaemonLink::Reconnecting).0,
            "Status unavailable"
        );
        peer.state.alive = true;
        peer.state.peer_input_ready = true;
        assert_eq!(peer_status(&peer, DaemonLink::Connected).0, "Input ready");
        peer.state.alive = false;
        peer.state.incoming_connected = false;
        assert_eq!(peer_status(&peer, DaemonLink::Connected).0, "Offline");
    }
}
