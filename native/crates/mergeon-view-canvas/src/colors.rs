//! Theme-aware color resolution for branch lanes and CSS tokens from `mergeon-model`.

use gpui_kit::{App, Hsla, Rgba};
use mergeon_model::commit_view_utils::{ColorSpec, parse_css_color};
use mergeon_ui::ActivePaletteExt as _;

/// Resolves a CSS color string (`var(--lane-N)`, `var(--primary)`, `oklch(...)`)
/// against the active Mergeon «Señal» palette.
pub(crate) fn resolve_color(color: &str, cx: &App) -> Hsla {
    let palette = cx.palette();
    match parse_css_color(color) {
        Some(ColorSpec::ThemeToken(token)) => match token.as_str() {
            lane if lane.starts_with("lane-") => lane["lane-".len()..]
                .parse::<usize>()
                .ok()
                .and_then(|index| palette.lanes.get(index))
                .map_or(palette.primary.into(), |c| (*c).into()),
            "warning" => palette.warning.into(),
            "success" => palette.success.into(),
            "destructive" => palette.destructive.into(),
            "foreground" => palette.foreground.into(),
            "muted-foreground" => palette.muted_foreground.into(),
            _ => palette.primary.into(),
        },
        Some(spec) => match spec.to_srgb() {
            Some([r, g, b]) => Rgba { r, g, b, a: 1.0 }.into(),
            None => palette.primary.into(),
        },
        None => palette.primary.into(),
    }
}
