//! Escáner de secuencias OSC que `alacritty_terminal` no atiende.
//!
//! alacritty ignora OSC 9 / 777 (notificaciones de escritorio que emiten Codex
//! y otros agentes) y OSC 133 (marcas de prompt de la integración de shell).
//! Este escáner mira los mismos bytes antes que alacritty, sin modificarlos, y
//! conserva su estado entre lecturas: una secuencia puede llegar partida en dos
//! `read`.

/// Lo que el escáner reconoce en la salida del proceso.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OscSignal {
    /// OSC 9 (`ESC ] 9 ; texto BEL`) u OSC 777 (`ESC ] 777 ; notify ; título ; cuerpo BEL`).
    Notification { title: Option<String>, body: String },
    /// OSC 133 (FinalTerm / iTerm2): `A` prompt, `B` comando escrito, `C`
    /// comando en marcha, `D[;código]` comando terminado.
    PromptMark(PromptMark),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptMark {
    PromptStart,
    CommandStart,
    CommandExecuted,
    CommandFinished { exit_code: Option<i32> },
}

/// Tope del contenido de una OSC: lo que pasa de aquí se descarta (una OSC 52
/// con un portapapeles enorme no debe crecer sin límite en memoria).
const MAX_OSC_LEN: usize = 4096;
/// Tope del texto de una notificación una vez limpio.
const MAX_TEXT_LEN: usize = 240;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum State {
    #[default]
    Ground,
    Escape,
    Osc,
    /// Dentro de una OSC tras un `ESC`: si sigue `\` es el terminador ST.
    OscEscape,
}

#[derive(Debug, Default)]
pub struct OscScanner {
    state: State,
    buf: Vec<u8>,
    overflow: bool,
}

impl OscScanner {
    pub fn new() -> Self {
        Self::default()
    }

    /// Recorre `bytes` y llama a `on_signal` por cada secuencia reconocida.
    pub fn scan(&mut self, bytes: &[u8], mut on_signal: impl FnMut(OscSignal)) {
        self.scan_with_offsets(bytes, |_, signal| on_signal(signal));
    }

    /// Como [`Self::scan`], con la posición en `bytes` justo después de cada
    /// secuencia: hasta ahí hay que pasarle los bytes a alacritty para que el
    /// cursor esté donde la emitió el programa (marcas de prompt).
    pub fn scan_with_offsets(&mut self, bytes: &[u8], mut on_signal: impl FnMut(usize, OscSignal)) {
        for (index, &byte) in bytes.iter().enumerate() {
            let mut on_signal = |signal| on_signal(index + 1, signal);
            match self.state {
                State::Ground => {
                    if byte == 0x1b {
                        self.state = State::Escape;
                    } else if byte == 0x9d {
                        // OSC de 8 bits (C1).
                        self.begin();
                    }
                }
                State::Escape => {
                    if byte == b']' {
                        self.begin();
                    } else if byte != 0x1b {
                        self.state = State::Ground;
                    }
                }
                State::Osc => match byte {
                    0x07 | 0x9c => self.finish(&mut on_signal),
                    0x1b => self.state = State::OscEscape,
                    // CAN / SUB cancelan la secuencia.
                    0x18 | 0x1a => self.state = State::Ground,
                    _ => self.push(byte),
                },
                State::OscEscape => {
                    if byte == b'\\' {
                        self.finish(&mut on_signal);
                    } else {
                        // Un ESC suelto aborta la OSC y empieza otra secuencia.
                        self.state = if byte == b']' {
                            self.begin();
                            State::Osc
                        } else {
                            State::Ground
                        };
                    }
                }
            }
        }
    }

    fn begin(&mut self) {
        self.state = State::Osc;
        self.buf.clear();
        self.overflow = false;
    }

    fn push(&mut self, byte: u8) {
        if self.buf.len() < MAX_OSC_LEN {
            self.buf.push(byte);
        } else {
            self.overflow = true;
        }
    }

    fn finish(&mut self, on_signal: &mut impl FnMut(OscSignal)) {
        self.state = State::Ground;
        if self.overflow {
            return;
        }
        if let Some(signal) = parse_osc(&self.buf) {
            on_signal(signal);
        }
    }
}

fn parse_osc(content: &[u8]) -> Option<OscSignal> {
    let text = String::from_utf8_lossy(content);
    let (code, rest) = text.split_once(';').unwrap_or((&text, ""));
    match code {
        "9" => {
            // `9;4;…` es la barra de progreso de ConEmu/Windows Terminal, y
            // `9;1;…`…`9;12;…` otros comandos de ConEmu: no son notificaciones.
            let first = rest.split(';').next().unwrap_or("");
            if !first.is_empty() && first.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
            let body = clean_text(rest);
            (!body.is_empty()).then_some(OscSignal::Notification { title: None, body })
        }
        "777" => {
            let mut parts = rest.splitn(3, ';');
            if parts.next() != Some("notify") {
                return None;
            }
            let title = parts.next().map(clean_text).filter(|t| !t.is_empty());
            let body = parts.next().map(clean_text).unwrap_or_default();
            if title.is_none() && body.is_empty() {
                return None;
            }
            Some(OscSignal::Notification { title, body })
        }
        "133" => {
            let mut parts = rest.split(';');
            let mark = match parts.next()? {
                "A" => PromptMark::PromptStart,
                "B" => PromptMark::CommandStart,
                "C" => PromptMark::CommandExecuted,
                "D" => PromptMark::CommandFinished {
                    exit_code: parts.next().and_then(|code| code.parse().ok()),
                },
                _ => return None,
            };
            Some(OscSignal::PromptMark(mark))
        }
        _ => None,
    }
}

/// Quita caracteres de control y acota el largo: el texto viene de un proceso
/// cualquiera y termina en un título de pestaña o una notificación.
pub fn clean_text(text: &str) -> String {
    let cleaned: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if trimmed.chars().count() <= MAX_TEXT_LEN {
        trimmed
    } else {
        let mut cut: String = trimmed.chars().take(MAX_TEXT_LEN - 1).collect();
        cut.push('…');
        cut
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan_all(chunks: &[&[u8]]) -> Vec<OscSignal> {
        let mut scanner = OscScanner::new();
        let mut out = Vec::new();
        for chunk in chunks {
            scanner.scan(chunk, |signal| out.push(signal));
        }
        out
    }

    #[test]
    fn reads_osc_9_with_bel_and_st() {
        assert_eq!(
            scan_all(&[b"hola\x1b]9;Codex needs approval\x07fin"]),
            [OscSignal::Notification {
                title: None,
                body: "Codex needs approval".into()
            }]
        );
        assert_eq!(
            scan_all(&[b"\x1b]9;done\x1b\\"]),
            [OscSignal::Notification {
                title: None,
                body: "done".into()
            }]
        );
    }

    #[test]
    fn keeps_state_across_reads() {
        assert_eq!(
            scan_all(&[b"abc\x1b", b"]9;par", b"tida\x1b", b"\\"]),
            [OscSignal::Notification {
                title: None,
                body: "partida".into()
            }]
        );
    }

    #[test]
    fn ignores_conemu_progress_and_other_codes() {
        assert!(scan_all(&[b"\x1b]9;4;1;50\x07\x1b]0;title\x07\x1b]8;;http://x\x07"]).is_empty());
    }

    #[test]
    fn reads_osc_777() {
        assert_eq!(
            scan_all(&[b"\x1b]777;notify;Claude;Needs your permission\x07"]),
            [OscSignal::Notification {
                title: Some("Claude".into()),
                body: "Needs your permission".into()
            }]
        );
    }

    #[test]
    fn reads_prompt_marks() {
        assert_eq!(
            scan_all(&[b"\x1b]133;A\x07\x1b]133;C\x07\x1b]133;D;2\x07"]),
            [
                OscSignal::PromptMark(PromptMark::PromptStart),
                OscSignal::PromptMark(PromptMark::CommandExecuted),
                OscSignal::PromptMark(PromptMark::CommandFinished { exit_code: Some(2) }),
            ]
        );
    }

    #[test]
    fn drops_oversized_sequences_and_recovers() {
        let mut big = b"\x1b]9;".to_vec();
        big.extend(std::iter::repeat_n(b'x', MAX_OSC_LEN + 10));
        big.extend(b"\x07\x1b]9;ok\x07");
        assert_eq!(
            scan_all(&[&big]),
            [OscSignal::Notification {
                title: None,
                body: "ok".into()
            }]
        );
    }

    #[test]
    fn cleans_control_characters_and_length() {
        assert_eq!(clean_text("a\x1b[31mb\tc\n"), "a [31mb c");
        assert_eq!(clean_text(&"x".repeat(500)).chars().count(), MAX_TEXT_LEN);
    }
}
