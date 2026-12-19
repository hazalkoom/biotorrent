//! Ember-orange Dark Glassmorphism palette and zero-bloat custom `egui::Painter` widgets.
//!
//! All icons, progress bars, pills, and live speed sparklines are drawn directly with
//! `egui::Painter` primitives so BioTorrent keeps zero image/font asset bloat and zero idle CPU.

use eframe::egui;

use crate::domain::DownloadStatus;

/// Visual theme preference for the desktop shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemeMode {
    /// Warm obsidian + ember-orange dark palette (default).
    #[default]
    Dark,
    /// Clean warm alabaster + ember-orange light palette.
    Light,
}

/// Color tokens used across panels, cards, progress tracks, and custom painter widgets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThemePalette {
    /// Primary application canvas background (`#0C0A09` dark).
    pub canvas_bg: egui::Color32,
    /// Left navigation rail background (`#120F0D` dark).
    pub sidebar_bg: egui::Color32,
    /// Default card surface (`#181310` dark).
    pub card_bg: egui::Color32,
    /// Selected card surface with subtle warm ember tint.
    pub card_selected_bg: egui::Color32,
    /// Subtle hairline border around cards and pills.
    pub card_border: egui::Color32,
    /// Primary ember-orange accent (`#F97316` dark / `#EA580C` light).
    pub accent: egui::Color32,
    /// Lighter ember-orange accent used for hover highlights.
    pub accent_hover: egui::Color32,
    /// Translucent orange tint used behind active navigation items, badges, and sparklines.
    pub accent_soft: egui::Color32,
    /// Unfilled progress bar track color (`#2A221D` dark).
    pub track_bg: egui::Color32,
    /// Crisp high-contrast primary text (`#F5F5F4` dark).
    pub text_primary: egui::Color32,
    /// Secondary warm-gray text (`#A8A29E` dark).
    pub text_muted: egui::Color32,
    /// Completion / connected peer indicator (`#22C55E` dark).
    pub success: egui::Color32,
    /// Failure / destructive indicator (`#EF4444` dark).
    pub danger: egui::Color32,
}

/// Returns the color palette for `mode`.
pub const fn palette(mode: ThemeMode) -> ThemePalette {
    match mode {
        ThemeMode::Dark => ThemePalette {
            canvas_bg: egui::Color32::from_rgb(12, 10, 9),
            sidebar_bg: egui::Color32::from_rgb(18, 15, 13),
            card_bg: egui::Color32::from_rgb(24, 19, 16),
            card_selected_bg: egui::Color32::from_rgb(34, 24, 18),
            card_border: egui::Color32::from_rgb(45, 35, 30),
            accent: egui::Color32::from_rgb(249, 115, 22),
            accent_hover: egui::Color32::from_rgb(251, 146, 60),
            accent_soft: egui::Color32::from_rgba_premultiplied(48, 22, 6, 220),
            track_bg: egui::Color32::from_rgb(42, 34, 29),
            text_primary: egui::Color32::from_rgb(245, 245, 244),
            text_muted: egui::Color32::from_rgb(168, 162, 158),
            success: egui::Color32::from_rgb(34, 197, 94),
            danger: egui::Color32::from_rgb(239, 68, 68),
        },
        ThemeMode::Light => ThemePalette {
            canvas_bg: egui::Color32::from_rgb(250, 248, 246),
            sidebar_bg: egui::Color32::from_rgb(243, 239, 234),
            card_bg: egui::Color32::WHITE,
            card_selected_bg: egui::Color32::from_rgb(255, 247, 237),
            card_border: egui::Color32::from_rgb(231, 223, 216),
            accent: egui::Color32::from_rgb(234, 88, 12),
            accent_hover: egui::Color32::from_rgb(249, 115, 22),
            accent_soft: egui::Color32::from_rgba_premultiplied(255, 237, 213, 235),
            track_bg: egui::Color32::from_rgb(231, 223, 216),
            text_primary: egui::Color32::from_rgb(28, 25, 23),
            text_muted: egui::Color32::from_rgb(120, 113, 108),
            success: egui::Color32::from_rgb(22, 163, 74),
            danger: egui::Color32::from_rgb(220, 38, 38),
        },
    }
}

/// Configures `egui` visuals, spacing, rounded corners, and ember-orange highlights.
pub fn apply_ember_theme(ctx: &egui::Context, mode: ThemeMode) {
    let p = palette(mode);
    let (egui_theme, mut visuals) = match mode {
        ThemeMode::Dark => (egui::Theme::Dark, egui::Visuals::dark()),
        ThemeMode::Light => (egui::Theme::Light, egui::Visuals::light()),
    };

    let radius = egui::CornerRadius::same(10);
    visuals.widgets.noninteractive.corner_radius = radius;
    visuals.widgets.inactive.corner_radius = radius;
    visuals.widgets.hovered.corner_radius = radius;
    visuals.widgets.active.corner_radius = radius;

    visuals.panel_fill = p.canvas_bg;
    visuals.window_fill = p.card_bg;
    visuals.faint_bg_color = p.card_bg;
    visuals.extreme_bg_color = p.sidebar_bg;
    visuals.override_text_color = Some(p.text_primary);

    visuals.widgets.noninteractive.bg_fill = p.card_bg;
    visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0, p.card_border);
    visuals.widgets.inactive.bg_fill = p.card_bg;
    visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0, p.card_border);
    visuals.widgets.hovered.bg_fill = p.card_selected_bg;
    visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0, p.accent);
    visuals.widgets.active.bg_fill = p.accent_soft;
    visuals.widgets.active.bg_stroke = egui::Stroke::new(1.2, p.accent);

    visuals.selection.bg_fill = p.accent;
    visuals.selection.stroke = egui::Stroke::new(1.2, p.accent_hover);

    ctx.set_visuals(visuals);
    ctx.style_mut_of(egui_theme, |style| {
        style.spacing.item_spacing = egui::vec2(10.0, 8.0);
        style.spacing.button_padding = egui::vec2(14.0, 7.0);
        style
            .text_styles
            .insert(egui::TextStyle::Heading, egui::FontId::proportional(20.0));
        style
            .text_styles
            .insert(egui::TextStyle::Body, egui::FontId::proportional(14.5));
        style
            .text_styles
            .insert(egui::TextStyle::Button, egui::FontId::proportional(14.0));
        style
            .text_styles
            .insert(egui::TextStyle::Small, egui::FontId::proportional(12.5));
        style
            .text_styles
            .insert(egui::TextStyle::Monospace, egui::FontId::monospace(13.5));
    });
}

/// Draws the vector ember-orange BioTorrent mark without bundling external image assets.
pub fn paint_brand_mark(ui: &mut egui::Ui, size: f32, p: &ThemePalette) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let painter = ui.painter();
    let center = rect.center();
    let r = size * 0.45;

    painter.circle_filled(center, r, p.accent_soft);
    painter.circle_stroke(center, r, egui::Stroke::new(2.2, p.accent));
    painter.circle_stroke(
        center + egui::vec2(r * 0.14, -r * 0.08),
        r * 0.56,
        egui::Stroke::new(2.0, p.accent_hover),
    );
    painter.circle_filled(center - egui::vec2(r * 0.18, r * 0.10), r * 0.20, p.accent);
}

/// Draws a sleek rounded ember-orange progress bar with zero cramped interior text.
pub fn paint_progress_bar(
    ui: &mut egui::Ui,
    fraction: f32,
    width: f32,
    height: f32,
    p: &ThemePalette,
) {
    let w = width.max(40.0);
    let h = height.max(4.0);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(w, h), egui::Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let painter = ui.painter();
    let radius = egui::CornerRadius::same((h * 0.5).round() as u8);
    painter.rect_filled(rect, radius, p.track_bg);

    let clamped = fraction.clamp(0.0, 1.0);
    if clamped > 0.0 {
        let fill_w = (rect.width() * clamped).max(h).min(rect.width());
        let fill_rect = egui::Rect::from_min_size(rect.min, egui::vec2(fill_w, rect.height()));
        painter.rect_filled(fill_rect, radius, p.accent);
    }
}

/// Normalizes a sequence of speed samples (`bytes/sec`) into `[0.0, 1.0]` ratios relative to the peak.
pub fn normalize_sparkline_samples(samples: &[u64]) -> Vec<f32> {
    if samples.is_empty() {
        return Vec::new();
    }
    let max = samples.iter().copied().max().unwrap_or(0);
    if max == 0 {
        return vec![0.0; samples.len()];
    }
    samples
        .iter()
        .map(|&v| (v as f32 / max as f32).clamp(0.0, 1.0))
        .collect()
}

/// Draws a crisp translucent orange area + line sparkline from speed history samples.
pub fn paint_speed_sparkline(ui: &mut egui::Ui, samples: &[u64], height: f32, p: &ThemePalette) {
    let w = ui.available_width().max(80.0);
    let h = height.max(24.0);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(w, h), egui::Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let painter = ui.painter();
    let baseline = rect.bottom() - 2.0;
    painter.line_segment(
        [
            egui::pos2(rect.left(), baseline),
            egui::pos2(rect.right(), baseline),
        ],
        egui::Stroke::new(1.0, p.card_border),
    );

    let norms = normalize_sparkline_samples(samples);
    if norms.len() < 2 {
        return;
    }

    let usable_h = (rect.height() - 6.0).max(4.0);
    let step_x = rect.width() / (norms.len() - 1) as f32;
    let pts: Vec<egui::Pos2> = norms
        .iter()
        .enumerate()
        .map(|(i, &n)| {
            let x = rect.left() + step_x * i as f32;
            let y = baseline - (usable_h * n);
            egui::pos2(x, y)
        })
        .collect();

    let fill_color =
        egui::Color32::from_rgba_unmultiplied(p.accent.r(), p.accent.g(), p.accent.b(), 36);
    for pair in pts.windows(2) {
        let a = pair[0];
        let b = pair[1];
        let poly = vec![a, b, egui::pos2(b.x, baseline), egui::pos2(a.x, baseline)];
        painter.add(egui::Shape::convex_polygon(
            poly,
            fill_color,
            egui::Stroke::NONE,
        ));
        painter.line_segment([a, b], egui::Stroke::new(1.8, p.accent));
    }
}

/// Primary ember-orange pill action button (`Add`, `Start Download`, etc.).
pub fn accent_button(ui: &mut egui::Ui, label: &str, p: &ThemePalette) -> egui::Response {
    let text = egui::RichText::new(label)
        .color(egui::Color32::WHITE)
        .strong();
    ui.add(
        egui::Button::new(text)
            .fill(p.accent)
            .stroke(egui::Stroke::new(1.0, p.accent_hover))
            .corner_radius(egui::CornerRadius::same(10)),
    )
}

/// Outlined translucent dark pill button (`Pause All`, `Resume All`, `Open Folder`, etc.).
pub fn pill_button(ui: &mut egui::Ui, label: &str, p: &ThemePalette) -> egui::Response {
    let text = egui::RichText::new(label).color(p.text_primary);
    ui.add(
        egui::Button::new(text)
            .fill(p.card_bg)
            .stroke(egui::Stroke::new(1.0, p.card_border))
            .corner_radius(egui::CornerRadius::same(10)),
    )
}

/// Circular `32x32` action button used on download cards for pause/resume (`⏸` / `▶`).
pub fn circle_action_button(
    ui: &mut egui::Ui,
    symbol: &str,
    active: bool,
    p: &ThemePalette,
) -> egui::Response {
    let (fill, stroke_color, text_color) = if active {
        (p.accent_soft, p.accent, p.accent_hover)
    } else {
        (p.card_bg, p.card_border, p.text_primary)
    };
    ui.add_sized(
        [32.0, 32.0],
        egui::Button::new(egui::RichText::new(symbol).size(13.0).color(text_color))
            .fill(fill)
            .stroke(egui::Stroke::new(1.2, stroke_color))
            .corner_radius(egui::CornerRadius::same(16)),
    )
}

/// Returns `(label, color)` for a task status badge under `p`.
pub const fn status_style(
    status: DownloadStatus,
    p: &ThemePalette,
) -> (&'static str, egui::Color32) {
    match status {
        DownloadStatus::Checking => ("Checking", p.accent_hover),
        DownloadStatus::Downloading => ("Downloading", p.accent),
        DownloadStatus::Completed => ("Completed", p.success),
        DownloadStatus::Paused => ("Paused", p.text_muted),
        DownloadStatus::Failed => ("Failed", p.danger),
        DownloadStatus::Queued => ("Queued", p.text_muted),
        DownloadStatus::Stopped => ("Stopped", p.text_muted),
    }
}

/// Renders a warm translucent status pill (`● Downloading`, etc.).
pub fn status_pill(ui: &mut egui::Ui, status: DownloadStatus, p: &ThemePalette) {
    let (label, color) = status_style(status, p);
    let fill = match status {
        DownloadStatus::Downloading | DownloadStatus::Checking => p.accent_soft,
        _ => p.track_bg,
    };
    egui::Frame::NONE
        .fill(fill)
        .stroke(egui::Stroke::new(1.0, p.card_border))
        .corner_radius(egui::CornerRadius::same(12))
        .inner_margin(egui::Margin::symmetric(10, 4))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                ui.label(egui::RichText::new("●").small().color(color));
                ui.label(egui::RichText::new(label).small().strong().color(color));
            });
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dark_and_light_palettes_use_ember_orange_accent() {
        let dark = palette(ThemeMode::Dark);
        let light = palette(ThemeMode::Light);

        assert_ne!(dark.canvas_bg, light.canvas_bg);
        assert!(dark.accent.r() > dark.accent.b());
        assert!(light.accent.r() > light.accent.b());
        assert_eq!(dark.accent, egui::Color32::from_rgb(249, 115, 22));
    }

    #[test]
    fn normalize_sparkline_samples_handles_empty_flat_and_peaks() {
        assert!(normalize_sparkline_samples(&[]).is_empty());
        assert_eq!(normalize_sparkline_samples(&[0, 0, 0]), vec![0.0, 0.0, 0.0]);

        let norm = normalize_sparkline_samples(&[500, 1000, 250]);
        assert!((norm[0] - 0.5).abs() < f32::EPSILON);
        assert!((norm[1] - 1.0).abs() < f32::EPSILON);
        assert!((norm[2] - 0.25).abs() < f32::EPSILON);
    }
}
