#[cfg(target_arch = "wasm32")]
use egui::{Color32, Context, FontFamily, Stroke, Visuals};
#[cfg(target_arch = "wasm32")]
use fogbreak_craft_theme::{
    CARMEL_STONE_HEX, FONT_FAMILY_MONO, FONT_FAMILY_SANS, MONTEREY_SHALE_HEX, ThemePalette,
    clamp_font_size, palette,
};

#[cfg(target_arch = "wasm32")]
fn rgb([r, g, b]: [u8; 3]) -> Color32 {
    Color32::from_rgb(r, g, b)
}

#[cfg(target_arch = "wasm32")]
fn hex_color([r, g, b]: [u8; 3]) -> String {
    format!("#{r:02X}{g:02X}{b:02X}")
}

#[cfg(target_arch = "wasm32")]
pub fn initial_dark_mode() -> bool {
    let Some(win) = web_sys::window() else { return false };
    if let Ok(search) = win.location().search()
        && let Ok(params) = web_sys::UrlSearchParams::new_with_str(&search)
        && let Some(t) = params.get("theme")
    {
        if t.eq_ignore_ascii_case("dark") {
            return true;
        }
        if t.eq_ignore_ascii_case("light") {
            return false;
        }
    }
    win.match_media("(prefers-color-scheme: dark)")
        .ok()
        .flatten()
        .is_some_and(|m| m.matches())
}

#[cfg(target_arch = "wasm32")]
pub fn apply_typography(ctx: &Context) {
    ctx.all_styles_mut(|style| {
        for font_id in style.text_styles.values_mut() {
            font_id.size = clamp_font_size(font_id.size);
            if matches!(font_id.family, FontFamily::Monospace) {
                let _ = FONT_FAMILY_MONO;
            } else {
                let _ = FONT_FAMILY_SANS;
            }
        }
    });
}

#[cfg(target_arch = "wasm32")]
fn apply_palette_tokens(visuals: &mut Visuals, p: ThemePalette) {
    let bg = rgb(p.background);
    let surface = rgb(p.surface);
    let border = rgb(p.border);
    let text = rgb(p.text);
    let accent = rgb(p.accent);

    visuals.window_fill = bg;
    visuals.panel_fill = surface;
    visuals.extreme_bg_color = bg;
    visuals.faint_bg_color = surface;
    visuals.window_stroke = Stroke::new(1.0, border);
    visuals.selection.bg_fill = accent;
    visuals.selection.stroke = Stroke::new(1.0, Color32::WHITE);
    visuals.hyperlink_color = accent;
    visuals.warn_fg_color = rgb(p.warn);
    visuals.error_fg_color = rgb(p.bad);
    visuals.override_text_color = Some(text);
    visuals.widgets.noninteractive.bg_fill = surface;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, border);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, text);
    visuals.widgets.inactive.bg_fill = bg;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, border);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, text);
    visuals.widgets.hovered.bg_fill = surface;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, accent);
    visuals.widgets.active.bg_fill = accent;
    visuals.widgets.active.fg_stroke = Stroke::new(1.5, Color32::WHITE);
}

#[cfg(target_arch = "wasm32")]
pub fn apply_palette(ctx: &Context, dark: bool) {
    let p = palette(dark);
    let mut visuals = if dark { Visuals::dark() } else { Visuals::light() };
    apply_palette_tokens(&mut visuals, p);
    ctx.set_visuals(visuals);
    apply_typography(ctx);
}

#[cfg(target_arch = "wasm32")]
pub fn sync_document_theme(dark: bool) {
    let p = palette(dark);
    let Some(doc) = web_sys::window().and_then(|w| w.document()) else { return };
    if let Some(root) = doc.document_element() {
        let _ = root.set_attribute("data-theme", if dark { "dark" } else { "light" });
    }
    if let Some(body) = doc.body() {
        let bg = if dark { MONTEREY_SHALE_HEX } else { CARMEL_STONE_HEX };
        let fg = hex_color(p.text);
        let style = body.style();
        let _ = style.set_property("background", bg);
        let _ = style.set_property("color", &fg);
        let _ = style.set_property("font-family", &format!("\"{FONT_FAMILY_SANS}\", system-ui, sans-serif"));
    }
}
