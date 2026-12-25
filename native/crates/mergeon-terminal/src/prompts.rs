//! Marcas de prompt (OSC 133) guardadas en la propia rejilla.
//!
//! Cuando el shell avisa que empieza a leer un comando (`133;B`), la primera
//! celda de esa línea recibe un carácter de ancho cero privado. Así la marca
//! se mueve con el contenido (historial, reflujo al redimensionar) y cae sola
//! cuando la línea se borra o sale del historial, sin llevar la cuenta de las
//! líneas que se desplazan. Al terminar el comando (`133;D;código`) la misma
//! celda recibe el resultado. Las marcas no se pintan ni se copian.
//!
//! Se marca la columna 0 porque el prompt ya la escribió: la celda del cursor
//! se pisaría con lo primero que se teclee.

use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::Term;
use alacritty_terminal::term::cell::Cell;

use crate::PromptMark;

const MARK: char = '\u{F8F0}';
const SUCCEEDED: char = '\u{F8F1}';
const FAILED: char = '\u{F8F2}';

/// Un carácter de las marcas (no se pinta ni se copia).
pub(crate) fn is_marker(c: char) -> bool {
    matches!(c, MARK | SUCCEEDED | FAILED)
}

/// Cómo terminó el comando de una línea con prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandStatus {
    /// Aún corre, o el shell no dijo cómo terminó.
    Pending,
    Succeeded,
    Failed,
}

/// El estado de la primera celda de una línea, si tiene marca.
pub(crate) fn status_of(cell: &Cell) -> Option<CommandStatus> {
    let extra = cell.zerowidth()?;
    if !extra.contains(&MARK) {
        return None;
    }
    Some(if extra.contains(&FAILED) {
        CommandStatus::Failed
    } else if extra.contains(&SUCCEEDED) {
        CommandStatus::Succeeded
    } else {
        CommandStatus::Pending
    })
}

/// Sigue la secuencia A → B → C → D del shell.
#[derive(Debug, Default)]
pub(crate) struct PromptTracker {
    /// Ya se marcó la línea del comando en curso.
    marked: bool,
    /// El comando de esa línea llegó a ejecutarse (`C`).
    executed: bool,
}

impl PromptTracker {
    /// Aplica una marca con el cursor donde la emitió el shell.
    pub fn apply<T>(&mut self, term: &mut Term<T>, mark: PromptMark) {
        let cursor = term.grid().cursor.point;
        match mark {
            PromptMark::PromptStart => {
                // Un prompt que no ejecutó nada (Enter en vacío, Ctrl+C) o que
                // el shell vuelve a pintar no es un comando: pierde su marca.
                if self.marked
                    && !self.executed
                    && let Some(line) = pending_line(term, cursor.line)
                {
                    unmark_line(term, line);
                }
                self.marked = false;
                self.executed = false;
            }
            PromptMark::CommandStart => {
                if !self.marked && cursor.column.0 > 0 {
                    mark_line(term, cursor.line);
                    self.marked = true;
                }
            }
            // Sin `B` (algunas integraciones solo mandan A, C y D), o si el
            // shell repintó la línea y se llevó la marca (prompts que se
            // abrevian al ejecutar): el comando se escribió en la línea
            // anterior a la salida.
            PromptMark::CommandExecuted => {
                let lost = !self.marked || pending_line(term, cursor.line).is_none();
                if lost && cursor.line > term.topmost_line() {
                    mark_line(term, cursor.line - 1);
                }
                self.marked = true;
                self.executed = true;
            }
            PromptMark::CommandFinished { exit_code } => {
                let result = match exit_code {
                    Some(0) => SUCCEEDED,
                    Some(_) => FAILED,
                    None => return,
                };
                if let Some(line) = pending_line(term, cursor.line) {
                    term.grid_mut()[line][Column(0)].push_zerowidth(result);
                }
            }
        }
    }
}

/// La línea marcada más cercana desde `from` (incluida) hacia arriba, si su
/// comando no tiene resultado.
fn pending_line<T>(term: &Term<T>, from: Line) -> Option<Line> {
    let line = find(term, from + 1, Direction::Up)?;
    let status = status_of(&term.grid()[line][Column(0)]);
    (status == Some(CommandStatus::Pending)).then_some(line)
}

/// Quita la marca y conserva el resto de la celda (acentos combinados, link).
fn unmark_line<T>(term: &mut Term<T>, line: Line) {
    let cell = &mut term.grid_mut()[line][Column(0)];
    let kept: Vec<char> = cell
        .zerowidth()
        .unwrap_or_default()
        .iter()
        .copied()
        .filter(|c| !is_marker(*c))
        .collect();
    let (underline, link) = (cell.underline_color(), cell.hyperlink());
    cell.extra = None;
    cell.set_underline_color(underline);
    cell.set_hyperlink(link);
    for c in kept {
        cell.push_zerowidth(c);
    }
}

fn mark_line<T>(term: &mut Term<T>, line: Line) {
    let cell = &mut term.grid_mut()[line][Column(0)];
    if status_of(cell).is_none() {
        cell.push_zerowidth(MARK);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Direction {
    Up,
    Down,
}

/// La primera línea con prompt desde `from` (sin incluirla) hacia arriba o
/// hacia abajo.
pub(crate) fn find<T>(term: &Term<T>, from: Line, direction: Direction) -> Option<Line> {
    let top = term.topmost_line();
    let bottom = term.bottommost_line();
    let mut line = from;
    loop {
        line = match direction {
            Direction::Up if line > top => line - 1,
            Direction::Down if line < bottom => line + 1,
            _ => return None,
        };
        if line > bottom {
            continue;
        }
        if status_of(&term.grid()[line][Column(0)]).is_some() {
            return Some(line);
        }
    }
}
