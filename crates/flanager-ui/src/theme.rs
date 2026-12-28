//! Colour tokens and egui style for the dark and light themes.
//!
//! Every colour in the UI comes from [`tokens()`], which returns a constant
//! table for the active theme: switching themes flips one atomic, and
//! reading a colour costs nothing per frame.

use std::sync::atomic::{AtomicBool, Ordering};

use eframe::egui::{self, Color32, CornerRadius, Stroke, Vec2};

use flanager_proto::config::Theme;

pub struct Tokens {
    pub dark: bool,
    /// Window and table body.
    pub bg: Color32,
    /// Sidebar and other docked surfaces.
    pub panel: Color32,
    /// Bars, footers, menus and dialogs.
    pub raised: Color32,
    /// Text inputs, plots and meter tracks.
    pub inset: Color32,
    /// Alternate table row.
    pub stripe: Color32,
    pub hover: Color32,
    pub separator: Color32,
    pub outline: Color32,
    pub text: Color32,
    pub text2: Color32,
    pub muted: Color32,
    /// Placeholders and measured zeros in tables, so non-zero values stand out.
    pub faint: Color32,
    pub accent: Color32,
    pub selected: Color32,
    pub ok: Color32,
    pub warn: Color32,
    pub bad: Color32,
    /// An agent that accepts actions.
    pub write: Color32,
    pub stale: Color32,
    pub cpu: Color32,
    pub ram: Color32,
    pub gpu: Color32,
    pub gpu_mem: Color32,
    pub net: Color32,
    pub disk: Color32,
    pub docker: Color32,
    pub wsl: Color32,
    pub vm: Color32,
    /// Text on the destructive button.
    pub danger_fill: Color32,
}

const fn c(hex: u32) -> Color32 {
    Color32::from_rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

/// A darkroom palette: near-black surfaces one step apart, so that hairlines
/// and figures carry the structure and the metric hues stand out.
pub const DARK: Tokens = Tokens {
    dark: true,
    bg: c(0x0B0E12),
    panel: c(0x0F1318),
    raised: c(0x12171D),
    inset: c(0x080B0E),
    stripe: c(0x0D1116),
    hover: c(0x18212A),
    separator: c(0x1E2630),
    outline: c(0x4E606E),
    text: c(0xECF2F5),
    text2: c(0xBCC9D1),
    muted: c(0x8496A3),
    faint: c(0x4C5B66),
    accent: c(0x61DECF),
    selected: c(0x162930),
    ok: c(0x7BDCA2),
    warn: c(0xF4C46C),
    bad: c(0xFF9292),
    write: c(0xF0A05A),
    stale: c(0xB4B5CB),
    cpu: c(0x79B7FA),
    ram: c(0xC1A0FA),
    gpu: c(0xEB82BC),
    gpu_mem: c(0xD9A4C7),
    net: c(0x8BCADC),
    disk: c(0xBBC993),
    docker: c(0x5AAEF0),
    wsl: c(0xE59A62),
    vm: c(0xB7A3F0),
    danger_fill: c(0xAD293C),
};

pub const LIGHT: Tokens = Tokens {
    dark: false,
    bg: c(0xF3F6F8),
    panel: c(0xFFFFFF),
    raised: c(0xFFFFFF),
    inset: c(0xE5EBEF),
    stripe: c(0xEDF2F5),
    hover: c(0xE3EDF2),
    separator: c(0xD1DCE2),
    outline: c(0x8194A0),
    text: c(0x15232C),
    text2: c(0x344955),
    muted: c(0x506471),
    faint: c(0x9AA9B3),
    accent: c(0x006D65),
    selected: c(0xD7EEEB),
    ok: c(0x196841),
    warn: c(0x814D00),
    bad: c(0xA8283A),
    write: c(0xA44A12),
    stale: c(0x575C75),
    cpu: c(0x235F9C),
    ram: c(0x6B4E9B),
    gpu: c(0xA82D74),
    gpu_mem: c(0x8C4B76),
    net: c(0x256577),
    disk: c(0x56652D),
    docker: c(0x0B5F9E),
    wsl: c(0xA44A12),
    vm: c(0x5B3FA8),
    danger_fill: c(0xAD293C),
};

static IS_DARK: AtomicBool = AtomicBool::new(true);

/// The active theme's colours.
pub fn tokens() -> &'static Tokens {
    if IS_DARK.load(Ordering::Relaxed) {
        &DARK
    } else {
        &LIGHT
    }
}

/// IBM Plex Sans (SIL Open Font License 1.1, see
/// `assets/IBMPlexSans-OFL.txt`) for proportional text, with egui's bundled
/// fonts behind it for glyphs Plex lacks. Monospace stays Hack.
pub fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        "plex-sans".into(),
        std::sync::Arc::new(egui::FontData::from_static(include_bytes!(
            "../assets/IBMPlexSans-Regular.ttf"
        ))),
    );
    if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
        family.insert(0, "plex-sans".into());
    }
    ctx.set_fonts(fonts);
}

/// Make `theme` active: colour tokens, egui visuals, text sizes and spacing.
pub fn apply(ctx: &egui::Context, theme: Theme) {
    IS_DARK.store(theme == Theme::Dark, Ordering::Relaxed);
    let t = tokens();
    let egui_theme = if t.dark {
        egui::Theme::Dark
    } else {
        egui::Theme::Light
    };
    let mut v = if t.dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    v.panel_fill = t.bg;
    v.window_fill = t.raised;
    v.window_stroke = Stroke::new(1.0_f32, t.outline);
    v.window_shadow = egui::Shadow::NONE;
    v.popup_shadow = egui::Shadow::NONE;
    v.window_corner_radius = CornerRadius::same(3);
    v.menu_corner_radius = CornerRadius::same(3);
    v.extreme_bg_color = t.inset;
    v.faint_bg_color = t.stripe;
    v.code_bg_color = t.inset;
    v.hyperlink_color = t.accent;
    v.warn_fg_color = t.warn;
    v.error_fg_color = t.bad;
    v.selection.bg_fill = t.selected;
    v.selection.stroke = Stroke::new(1.0_f32, t.accent);
    v.override_text_color = None;
    let radius = CornerRadius::same(2);
    let w = &mut v.widgets;
    w.noninteractive.bg_fill = t.panel;
    w.noninteractive.weak_bg_fill = t.panel;
    w.noninteractive.bg_stroke = Stroke::new(1.0_f32, t.separator);
    w.noninteractive.fg_stroke = Stroke::new(1.0_f32, t.text2);
    w.noninteractive.corner_radius = radius;
    w.inactive.bg_fill = t.inset;
    w.inactive.weak_bg_fill = Color32::TRANSPARENT;
    w.inactive.bg_stroke = Stroke::NONE;
    w.inactive.fg_stroke = Stroke::new(1.0_f32, t.text2);
    w.inactive.corner_radius = radius;
    w.hovered.bg_fill = t.hover;
    w.hovered.weak_bg_fill = t.hover;
    w.hovered.bg_stroke = Stroke::new(1.0_f32, t.outline);
    w.hovered.fg_stroke = Stroke::new(1.0_f32, t.text);
    w.hovered.corner_radius = radius;
    w.hovered.expansion = 0.0;
    w.active.bg_fill = t.selected;
    w.active.weak_bg_fill = t.selected;
    w.active.bg_stroke = Stroke::new(1.0_f32, t.accent);
    w.active.fg_stroke = Stroke::new(1.0_f32, t.text);
    w.active.corner_radius = radius;
    w.active.expansion = 0.0;
    w.open = w.active;
    ctx.set_theme(egui_theme);
    ctx.set_visuals_of(egui_theme, v);
    ctx.all_styles_mut(|s| {
        use egui::{FontFamily, FontId, TextStyle};
        s.text_styles = [
            (
                TextStyle::Heading,
                FontId::new(18.0, FontFamily::Proportional),
            ),
            (TextStyle::Body, FontId::new(13.0, FontFamily::Proportional)),
            (
                TextStyle::Button,
                FontId::new(13.0, FontFamily::Proportional),
            ),
            (
                TextStyle::Small,
                FontId::new(11.5, FontFamily::Proportional),
            ),
            (
                TextStyle::Monospace,
                FontId::new(12.5, FontFamily::Monospace),
            ),
        ]
        .into();
        s.spacing.item_spacing = Vec2::new(6.0, 3.0);
        s.spacing.button_padding = Vec2::new(7.0, 2.0);
        s.spacing.interact_size.y = 22.0;
        s.spacing.window_margin = egui::Margin::same(12);
        s.spacing.menu_margin = egui::Margin::same(6);
        s.interaction.selectable_labels = false;
    });
}
