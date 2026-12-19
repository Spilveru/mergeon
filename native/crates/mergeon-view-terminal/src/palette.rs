//! Colores del terminal: los 16 ANSI por tema, el cubo 6×6×6 y los grises de
//! xterm, y el fondo y el texto del tema de la app.

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::{App, Hsla, Rgba};
use mergeon_terminal::{Color, NamedColor, Rgb};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TerminalPalette {
    pub foreground: Hsla,
    pub background: Hsla,
    pub cursor: Hsla,
    pub selection: Hsla,
    /// Coincidencias de la búsqueda y la actual.
    pub search_match: Hsla,
    pub search_current: Hsla,
    /// Marca de un comando en el margen: en curso, bien, con error.
    pub prompt_pending: Hsla,
    pub prompt_succeeded: Hsla,
    pub prompt_failed: Hsla,
    ansi: [Hsla; 16],
}

/// Paleta ANSI oscura (legible sobre el fondo oscuro de Señal).
const DARK_ANSI: [u32; 16] = [
    0x1d1f21, 0xe0565b, 0x5fb87a, 0xd9b45b, 0x5a9bdb, 0xb487d6, 0x4fb5b8, 0xc8ccd1, //
    0x6b7078, 0xff7a7f, 0x7fd99a, 0xf2cf7a, 0x7db6f2, 0xcfa6ee, 0x72d3d6, 0xf4f5f7,
];

/// Paleta ANSI clara (contraste suficiente sobre blanco).
const LIGHT_ANSI: [u32; 16] = [
    0x1f2328, 0xc22f36, 0x1f7f3f, 0x8a6400, 0x1f5fb8, 0x8146b0, 0x167c80, 0x6e7781, //
    0x57606a, 0xd8434a, 0x2a9150, 0xa67800, 0x2f72d0, 0x9a5bc9, 0x1d9297, 0x8c959f,
];

impl TerminalPalette {
    pub fn from_theme(cx: &App) -> Self {
        let theme = cx.theme();
        let table = if theme.is_dark() {
            &DARK_ANSI
        } else {
            &LIGHT_ANSI
        };
        Self {
            foreground: theme.foreground,
            background: theme.background,
            cursor: theme.caret,
            selection: theme.selection,
            search_match: theme.warning.opacity(0.4),
            search_current: theme.warning.opacity(0.7),
            prompt_pending: theme.muted_foreground.opacity(0.5),
            prompt_succeeded: theme.success,
            prompt_failed: theme.danger,
            ansi: table.map(hex),
        }
    }

    /// Color del texto o del fondo de una celda. `None` = el fondo por defecto
    /// (no hace falta pintarlo).
    pub fn resolve(&self, color: Color, is_background: bool) -> Option<Hsla> {
        match color {
            Color::Spec(rgb) => Some(rgb_to_hsla(rgb)),
            Color::Indexed(index) => Some(self.indexed(index)),
            Color::Named(named) => self.named(named, is_background),
        }
    }

    pub fn background_rgb(&self) -> Rgb {
        hsla_to_rgb(self.background)
    }

    pub fn foreground_rgb(&self) -> Rgb {
        hsla_to_rgb(self.foreground)
    }

    fn named(&self, named: NamedColor, is_background: bool) -> Option<Hsla> {
        let index = named as usize;
        if index < 16 {
            return Some(self.ansi[index]);
        }
        Some(match named {
            NamedColor::Foreground | NamedColor::BrightForeground => self.foreground,
            NamedColor::Background if is_background => return None,
            NamedColor::Background => self.background,
            NamedColor::Cursor => self.cursor,
            NamedColor::DimForeground => self.foreground.opacity(0.66),
            dim => {
                // DimBlack … DimWhite: el ANSI normal atenuado.
                let base = (dim as usize).saturating_sub(NamedColor::DimBlack as usize) % 8;
                self.ansi[base].opacity(0.66)
            }
        })
    }

    fn indexed(&self, index: u8) -> Hsla {
        match index {
            0..=15 => self.ansi[index as usize],
            16..=231 => {
                let i = index - 16;
                let level = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
                rgb_to_hsla(Rgb {
                    r: level(i / 36),
                    g: level((i / 6) % 6),
                    b: level(i % 6),
                })
            }
            232..=255 => {
                let v = 8 + (index - 232) * 10;
                rgb_to_hsla(Rgb { r: v, g: v, b: v })
            }
        }
    }
}

fn hex(value: u32) -> Hsla {
    rgb_to_hsla(Rgb {
        r: (value >> 16) as u8,
        g: (value >> 8) as u8,
        b: value as u8,
    })
}

fn rgb_to_hsla(rgb: Rgb) -> Hsla {
    Rgba {
        r: rgb.r as f32 / 255.,
        g: rgb.g as f32 / 255.,
        b: rgb.b as f32 / 255.,
        a: 1.,
    }
    .into()
}

fn hsla_to_rgb(color: Hsla) -> Rgb {
    let rgba = color.to_rgb();
    let channel = |v: f32| (v.clamp(0., 1.) * 255.).round() as u8;
    Rgb {
        r: channel(rgba.r),
        g: channel(rgba.g),
        b: channel(rgba.b),
    }
}
