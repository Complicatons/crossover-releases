use eframe::egui::{
    self, Color32, Context, FontId, Frame, Margin, Response, RichText, Stroke, TextStyle, Ui,
    Visuals, vec2,
};

pub const BG: Color32 = Color32::from_rgb(17, 23, 29);
pub const CARD: Color32 = Color32::from_rgb(23, 31, 39);
pub const STAGE: Color32 = Color32::from_rgb(18, 27, 34);
pub const FIELD: Color32 = Color32::from_rgb(17, 24, 31);
pub const BORDER: Color32 = Color32::from_rgb(43, 57, 67);
pub const TEXT: Color32 = Color32::from_rgb(237, 244, 246);
pub const MUTED: Color32 = Color32::from_rgb(167, 186, 196);
pub const QUIET: Color32 = Color32::from_rgb(147, 167, 179);
pub const ACCENT: Color32 = Color32::from_rgb(98, 227, 195);
pub const ACCENT_BG: Color32 = Color32::from_rgb(23, 55, 48);
pub const INK: Color32 = Color32::from_rgb(12, 32, 26);
pub const WARN: Color32 = Color32::from_rgb(255, 199, 129);
pub const WARN_BG: Color32 = Color32::from_rgb(43, 35, 27);
pub const WARN_BORDER: Color32 = Color32::from_rgb(105, 80, 57);
pub const ERROR: Color32 = Color32::from_rgb(255, 164, 171);
pub const ERROR_BG: Color32 = Color32::from_rgb(45, 32, 39);
pub const ERROR_BORDER: Color32 = Color32::from_rgb(98, 56, 66);

pub fn apply(ctx: &Context) {
    ctx.set_theme(egui::ThemePreference::Dark);
    ctx.style_mut_of(egui::Theme::Dark, |style| {
        let mut visuals = Visuals::dark();
        visuals.panel_fill = BG;
        visuals.window_fill = CARD;
        visuals.extreme_bg_color = FIELD;
        visuals.text_edit_bg_color = Some(FIELD);
        visuals.override_text_color = Some(TEXT);
        visuals.hyperlink_color = ACCENT;
        visuals.warn_fg_color = WARN;
        visuals.error_fg_color = ERROR;
        visuals.selection.bg_fill = ACCENT_BG;
        visuals.selection.stroke = Stroke::new(2.0, ACCENT);
        visuals.window_stroke = Stroke::new(1.0, BORDER);
        visuals.window_corner_radius = 8.into();
        visuals.menu_corner_radius = 8.into();

        for widget in [
            &mut visuals.widgets.inactive,
            &mut visuals.widgets.hovered,
            &mut visuals.widgets.active,
            &mut visuals.widgets.open,
        ] {
            widget.corner_radius = 6.into();
            widget.bg_stroke = Stroke::new(1.0, BORDER);
        }
        visuals.widgets.inactive.bg_fill = CARD;
        visuals.widgets.inactive.weak_bg_fill = CARD;
        visuals.widgets.hovered.bg_fill = Color32::from_rgb(34, 46, 56);
        visuals.widgets.hovered.weak_bg_fill = visuals.widgets.hovered.bg_fill;
        visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, QUIET);
        visuals.widgets.active.bg_fill = ACCENT_BG;
        visuals.widgets.active.weak_bg_fill = ACCENT_BG;
        visuals.widgets.active.bg_stroke = Stroke::new(2.0, ACCENT);
        style.visuals = visuals;

        style.spacing.item_spacing = vec2(8.0, 8.0);
        style.spacing.interact_size = vec2(30.0, 32.0);
        style.spacing.button_padding = vec2(11.0, 5.0);
        style
            .text_styles
            .insert(TextStyle::Heading, FontId::proportional(26.0));
        style
            .text_styles
            .insert(TextStyle::Body, FontId::proportional(14.0));
        style
            .text_styles
            .insert(TextStyle::Button, FontId::proportional(14.0));
        style
            .text_styles
            .insert(TextStyle::Small, FontId::proportional(12.0));
        style
            .text_styles
            .insert(TextStyle::Monospace, FontId::monospace(13.0));
    });
}

pub fn card() -> Frame {
    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(8)
        .inner_margin(Margin::same(12))
}

pub fn caption(ui: &mut Ui, text: impl Into<String>) -> Response {
    ui.label(RichText::new(text).size(13.0).color(MUTED))
}

pub fn section(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).size(20.0).strong());
}

#[derive(Clone, Copy)]
pub enum Tone {
    Neutral,
    Live,
    Warning,
    Error,
}

impl Tone {
    fn palette(self) -> (Color32, Color32, Color32) {
        match self {
            Self::Neutral => (MUTED, STAGE, BORDER),
            Self::Live => (ACCENT, ACCENT_BG, Color32::from_rgb(46, 91, 80)),
            Self::Warning => (WARN, WARN_BG, WARN_BORDER),
            Self::Error => (ERROR, ERROR_BG, ERROR_BORDER),
        }
    }
}

pub fn badge(ui: &mut Ui, label: &str, tone: Tone) -> Response {
    pill(ui, label, tone, true)
}

pub fn keycap(ui: &mut Ui, label: &str) {
    pill(ui, label, Tone::Neutral, false);
}

fn pill(ui: &mut Ui, label: &str, tone: Tone, dot: bool) -> Response {
    let (fg, bg, border) = tone.palette();
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), FontId::proportional(12.0), fg);
    let inset = if dot { 19.0 } else { 8.0 };
    let size = vec2(inset + galley.size().x + 8.0, 24.0);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::hover());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, label));
    let painter = ui.painter();
    painter.rect(
        rect,
        5.0,
        bg,
        Stroke::new(1.0, border),
        egui::StrokeKind::Inside,
    );
    if dot {
        painter.circle_filled(egui::pos2(rect.left() + 10.0, rect.center().y), 2.7, fg);
    }
    let at = egui::pos2(rect.left() + inset, rect.center().y - galley.size().y / 2.0);
    painter.galley(at, galley, fg);
    response
}

pub fn notice(ui: &mut Ui, tone: Tone, content: impl FnOnce(&mut Ui)) {
    let (_, bg, border) = tone.palette();
    card()
        .fill(bg)
        .stroke(Stroke::new(1.0, border))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            content(ui);
        });
}

pub fn button(ui: &mut Ui, label: &str) -> Response {
    action(ui, label, Tone::Neutral, None)
}

pub fn action(ui: &mut Ui, label: &str, tone: Tone, unavailable: Option<&str>) -> Response {
    let enabled = unavailable.is_none() && ui.is_enabled();
    let (fg, bg, border) = tone.palette();
    let text = match (enabled, tone) {
        (true, Tone::Live) => RichText::new(label).strong().color(INK),
        (true, Tone::Warning | Tone::Error) => RichText::new(label).strong().color(fg),
        _ => RichText::new(label).strong(),
    };
    let mut widget = egui::Button::new(text).min_size(vec2(0.0, 34.0));
    if enabled && !matches!(tone, Tone::Neutral) {
        widget = if matches!(tone, Tone::Live) {
            widget.fill(ACCENT).stroke(Stroke::new(1.0, ACCENT))
        } else {
            widget.fill(bg).stroke(Stroke::new(1.0, border))
        };
    }
    let response = ui.add_enabled(enabled, widget);
    let response = if let Some(reason) = unavailable {
        response.on_disabled_hover_text(reason)
    } else {
        response
    };
    if response.has_focus() {
        ui.painter().rect_stroke(
            response.rect.expand(2.0),
            6.0,
            Stroke::new(2.0, ACCENT),
            egui::StrokeKind::Outside,
        );
    }
    response
}
