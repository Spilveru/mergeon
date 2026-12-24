//! Teclas → bytes para la PTY (xterm), sin depender de GPUI.
//!
//! Los nombres de tecla son los de GPUI (`Keystroke::key`): `enter`, `tab`,
//! `escape`, `backspace`, `up`, `pageup`, `f5`, `space` o un carácter.

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Modifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    /// Cmd en macOS, Super/Win en el resto: atajos de la app, nunca a la PTY.
    pub platform: bool,
}

/// Estado del terminal que cambia la codificación de las teclas.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KeyMode {
    /// DECCKM: flechas y Home/End como `ESC O x` en vez de `ESC [ x`.
    pub app_cursor: bool,
}

/// Bytes que produce la tecla, o `None` si no es para el terminal.
///
/// `key_char` es el texto que la tecla escribe con el layout actual (GPUI lo
/// da en `Keystroke::key_char`), si lo hay.
pub fn key_to_bytes(
    key: &str,
    key_char: Option<&str>,
    mods: Modifiers,
    mode: KeyMode,
) -> Option<Vec<u8>> {
    if mods.platform {
        return None;
    }
    let param = 1 + u8::from(mods.shift) + 2 * u8::from(mods.alt) + 4 * u8::from(mods.ctrl);
    let esc_prefixed = |bytes: &[u8]| -> Vec<u8> {
        let mut out = Vec::with_capacity(bytes.len() + 1);
        if mods.alt {
            out.push(0x1b);
        }
        out.extend_from_slice(bytes);
        out
    };

    let cursor = |letter: u8| -> Vec<u8> {
        if param > 1 {
            format!("\x1b[1;{param}{}", letter as char).into_bytes()
        } else if mode.app_cursor {
            vec![0x1b, b'O', letter]
        } else {
            vec![0x1b, b'[', letter]
        }
    };
    let tilde = |code: u8| -> Vec<u8> {
        if param > 1 {
            format!("\x1b[{code};{param}~").into_bytes()
        } else {
            format!("\x1b[{code}~").into_bytes()
        }
    };
    let ss3 = |letter: u8| -> Vec<u8> {
        if param > 1 {
            format!("\x1b[1;{param}{}", letter as char).into_bytes()
        } else {
            vec![0x1b, b'O', letter]
        }
    };

    let bytes = match key {
        "enter" => esc_prefixed(b"\r"),
        "tab" if mods.shift => b"\x1b[Z".to_vec(),
        "tab" => esc_prefixed(b"\t"),
        "escape" => esc_prefixed(b"\x1b"),
        "backspace" if mods.ctrl => esc_prefixed(b"\x08"),
        "backspace" => esc_prefixed(b"\x7f"),
        "space" if mods.ctrl => esc_prefixed(b"\0"),
        "space" => esc_prefixed(b" "),
        "up" => cursor(b'A'),
        "down" => cursor(b'B'),
        "right" => cursor(b'C'),
        "left" => cursor(b'D'),
        "home" => cursor(b'H'),
        "end" => cursor(b'F'),
        "insert" => tilde(2),
        "delete" => tilde(3),
        "pageup" => tilde(5),
        "pagedown" => tilde(6),
        "f1" => ss3(b'P'),
        "f2" => ss3(b'Q'),
        "f3" => ss3(b'R'),
        "f4" => ss3(b'S'),
        "f5" => tilde(15),
        "f6" => tilde(17),
        "f7" => tilde(18),
        "f8" => tilde(19),
        "f9" => tilde(20),
        "f10" => tilde(21),
        "f11" => tilde(23),
        "f12" => tilde(24),
        _ => {
            let mut chars = key.chars();
            let single = match (chars.next(), chars.next()) {
                (Some(c), None) => Some(c),
                _ => None,
            };
            if mods.ctrl
                && let Some(byte) = single.and_then(ctrl_byte)
            {
                return Some(esc_prefixed(&[byte]));
            }
            // Texto: lo que escribe el layout, o la tecla si es un carácter.
            let text = match key_char {
                Some(text) if !text.is_empty() => text.to_string(),
                _ => single?.to_string(),
            };
            esc_prefixed(text.as_bytes())
        }
    };
    Some(bytes)
}

/// La tecla escribe texto que debe llegar por la vía de entrada de texto
/// (IME, teclas muertas, AltGr) en vez de codificarse aquí.
///
/// En macOS, Option compone caracteres (Option+2 es `@` en el layout
/// español), así que Alt con texto también es texto; en el resto Alt es Meta.
pub fn is_text_input(key: &str, key_char: Option<&str>, mods: Modifiers, macos: bool) -> bool {
    if mods.platform || mods.ctrl || (mods.alt && !macos) {
        return false;
    }
    let Some(text) = key_char.filter(|text| !text.is_empty()) else {
        return false;
    };
    if text.chars().any(char::is_control) {
        return false;
    }
    // Las teclas con nombre (enter, tab, flechas, f5…) no son texto; un
    // carácter o el espacio sí.
    key == "space" || key.chars().count() == 1
}

/// Ctrl + carácter según xterm (Ctrl-A = 0x01 … Ctrl-? = DEL).
fn ctrl_byte(c: char) -> Option<u8> {
    Some(match c.to_ascii_lowercase() {
        c @ 'a'..='z' => c as u8 - b'a' + 1,
        '@' | '2' | ' ' => 0x00,
        '[' | '3' => 0x1b,
        '\\' | '4' => 0x1c,
        ']' | '5' => 0x1d,
        '^' | '6' => 0x1e,
        '_' | '-' | '7' | '/' => 0x1f,
        '?' | '8' => 0x7f,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_input_goes_through_the_ime_path() {
        let none = Modifiers::default();
        let shift = Modifiers {
            shift: true,
            ..none
        };
        let alt = Modifiers { alt: true, ..none };
        let ctrl = Modifiers { ctrl: true, ..none };
        assert!(is_text_input("a", Some("a"), none, false));
        assert!(is_text_input("a", Some("A"), shift, false));
        assert!(is_text_input("space", Some(" "), none, false));
        assert!(is_text_input("ñ", Some("ñ"), none, false));
        assert!(!is_text_input("enter", Some("\r"), none, false));
        assert!(!is_text_input("tab", Some("\t"), none, false));
        assert!(!is_text_input("left", None, none, false));
        assert!(!is_text_input("c", Some("c"), ctrl, false));
        // Option compone en macOS; en Linux y Windows Alt es Meta.
        assert!(is_text_input("2", Some("@"), alt, true));
        assert!(!is_text_input("2", Some("@"), alt, false));
        assert!(!is_text_input("left", None, alt, true));
    }

    fn key(k: &str, mods: Modifiers) -> Vec<u8> {
        key_to_bytes(k, None, mods, KeyMode::default()).unwrap()
    }

    const NONE: Modifiers = Modifiers {
        ctrl: false,
        alt: false,
        shift: false,
        platform: false,
    };
    const CTRL: Modifiers = Modifiers { ctrl: true, ..NONE };
    const ALT: Modifiers = Modifiers { alt: true, ..NONE };
    const SHIFT: Modifiers = Modifiers {
        shift: true,
        ..NONE
    };

    #[test]
    fn plain_text_and_layout_characters() {
        assert_eq!(key("a", NONE), b"a");
        assert_eq!(
            key_to_bytes("2", Some("@"), SHIFT, KeyMode::default()).unwrap(),
            b"@"
        );
        assert_eq!(
            key_to_bytes("n", Some("ñ"), NONE, KeyMode::default()).unwrap(),
            "ñ".as_bytes()
        );
    }

    #[test]
    fn control_characters() {
        assert_eq!(key("c", CTRL), [0x03]);
        assert_eq!(key("d", CTRL), [0x04]);
        assert_eq!(key("[", CTRL), [0x1b]);
        assert_eq!(key("space", CTRL), [0x00]);
        assert_eq!(key("c", Modifiers { alt: true, ..CTRL }), [0x1b, 0x03]);
    }

    #[test]
    fn alt_sends_escape_prefix() {
        assert_eq!(key("b", ALT), b"\x1bb");
        assert_eq!(key("backspace", ALT), b"\x1b\x7f");
    }

    #[test]
    fn cursor_keys_follow_decckm_and_modifiers() {
        assert_eq!(key("up", NONE), b"\x1b[A");
        let app = KeyMode { app_cursor: true };
        assert_eq!(key_to_bytes("up", None, NONE, app).unwrap(), b"\x1bOA");
        assert_eq!(key("right", CTRL), b"\x1b[1;5C");
        assert_eq!(
            key(
                "left",
                Modifiers {
                    shift: true,
                    alt: true,
                    ..NONE
                }
            ),
            b"\x1b[1;4D"
        );
    }

    #[test]
    fn editing_and_function_keys() {
        assert_eq!(key("enter", NONE), b"\r");
        assert_eq!(key("tab", SHIFT), b"\x1b[Z");
        assert_eq!(key("delete", NONE), b"\x1b[3~");
        assert_eq!(key("pageup", CTRL), b"\x1b[5;5~");
        assert_eq!(key("f1", NONE), b"\x1bOP");
        assert_eq!(key("f5", NONE), b"\x1b[15~");
        assert_eq!(key("f12", SHIFT), b"\x1b[24;2~");
    }

    #[test]
    fn platform_shortcuts_are_not_for_the_terminal() {
        let cmd = Modifiers {
            platform: true,
            ..NONE
        };
        assert_eq!(key_to_bytes("c", None, cmd, KeyMode::default()), None);
    }
}
