//! Informes de ratón para los programas que los piden (vim, htop, less con
//! `--mouse`, tmux): xterm normal (X10) y SGR (DECSET 1006).

use crate::keys::Modifiers;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
    WheelUp,
    WheelDown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseAction {
    Press,
    Release,
    /// Movimiento con un botón pulsado (arrastre).
    Drag,
}

/// Bytes del informe, o `None` si no se puede codificar (en el formato
/// normal, las coordenadas pasan de 223).
pub fn encode(
    button: MouseButton,
    action: MouseAction,
    line: usize,
    column: usize,
    mods: Modifiers,
    sgr: bool,
) -> Option<Vec<u8>> {
    let base: u32 = match button {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
        MouseButton::WheelUp => 64,
        MouseButton::WheelDown => 65,
    };
    let mut code = base;
    if action == MouseAction::Drag {
        code += 32;
    }
    if mods.shift {
        code += 4;
    }
    if mods.alt {
        code += 8;
    }
    if mods.ctrl {
        code += 16;
    }
    let (x, y) = (column + 1, line + 1);

    if sgr {
        let suffix = if action == MouseAction::Release {
            'm'
        } else {
            'M'
        };
        return Some(format!("\x1b[<{code};{x};{y}{suffix}").into_bytes());
    }
    // Formato normal: la liberación no dice qué botón (3), y no hay
    // liberación de la rueda.
    if action == MouseAction::Release {
        if matches!(button, MouseButton::WheelUp | MouseButton::WheelDown) {
            return None;
        }
        code = 3 + (code & !3);
    }
    if x > 223 || y > 223 {
        return None;
    }
    Some(vec![
        0x1b,
        b'[',
        b'M',
        (32 + code) as u8,
        (32 + x) as u8,
        (32 + y) as u8,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: Modifiers = Modifiers {
        ctrl: false,
        alt: false,
        shift: false,
        platform: false,
    };

    #[test]
    fn sgr_press_release_and_drag() {
        assert_eq!(
            encode(MouseButton::Left, MouseAction::Press, 4, 9, NONE, true).unwrap(),
            b"\x1b[<0;10;5M"
        );
        assert_eq!(
            encode(MouseButton::Left, MouseAction::Release, 4, 9, NONE, true).unwrap(),
            b"\x1b[<0;10;5m"
        );
        assert_eq!(
            encode(MouseButton::Left, MouseAction::Drag, 0, 0, NONE, true).unwrap(),
            b"\x1b[<32;1;1M"
        );
        let ctrl = Modifiers { ctrl: true, ..NONE };
        assert_eq!(
            encode(MouseButton::WheelDown, MouseAction::Press, 0, 0, ctrl, true).unwrap(),
            b"\x1b[<81;1;1M"
        );
    }

    #[test]
    fn normal_format_and_its_limits() {
        assert_eq!(
            encode(MouseButton::Right, MouseAction::Press, 0, 0, NONE, false).unwrap(),
            [0x1b, b'[', b'M', 34, 33, 33]
        );
        assert_eq!(
            encode(MouseButton::Right, MouseAction::Release, 0, 0, NONE, false).unwrap(),
            [0x1b, b'[', b'M', 35, 33, 33]
        );
        assert_eq!(
            encode(MouseButton::Left, MouseAction::Press, 0, 300, NONE, false),
            None
        );
        assert_eq!(
            encode(
                MouseButton::WheelUp,
                MouseAction::Release,
                0,
                0,
                NONE,
                false
            ),
            None
        );
    }
}
