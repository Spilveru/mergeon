//! Búsqueda en el scrollback: texto literal (no regex), sin distinguir
//! mayúsculas salvo que la búsqueda tenga alguna, con el motor de búsqueda de
//! alacritty (recorre el historial sin copiarlo).

use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Boundary, Column, Direction, Line, Point, Side};
use alacritty_terminal::term::Term;
use alacritty_terminal::term::search::{Match, RegexIter, RegexSearch};

/// Hacia dónde se mueve la búsqueda.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchDirection {
    /// Hacia arriba (lo más reciente está abajo): Enter.
    Older,
    /// Hacia abajo: Shift+Enter.
    Newer,
}

/// Cómo se pinta una celda que coincide con la búsqueda.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SearchHighlight {
    #[default]
    None,
    Match,
    /// La coincidencia a la que se llegó con Enter.
    Current,
}

#[derive(Default)]
pub(crate) struct SearchState {
    regex: Option<RegexSearch>,
    current: Option<Match>,
}

impl SearchState {
    pub fn is_active(&self) -> bool {
        self.regex.is_some()
    }

    /// Nueva búsqueda (vacía la apaga). `false` si no se pudo compilar.
    pub fn set_query(&mut self, query: &str) -> bool {
        self.current = None;
        if query.is_empty() {
            self.regex = None;
            return true;
        }
        self.regex = RegexSearch::new(&escape(query)).ok();
        self.regex.is_some()
    }

    /// Pasa a la coincidencia siguiente en `direction` (la primera: desde
    /// abajo de la pantalla) y la deja a la vista. `false` si no hay ninguna.
    pub fn step<T: alacritty_terminal::event::EventListener>(
        &mut self,
        term: &mut Term<T>,
        direction: SearchDirection,
    ) -> bool {
        let Some(regex) = self.regex.as_mut() else {
            return false;
        };
        let (origin, side) = match (self.current.as_ref(), direction) {
            (Some(current), SearchDirection::Older) => {
                (current.start().sub(term, Boundary::None, 1), Side::Left)
            }
            (Some(current), SearchDirection::Newer) => {
                (current.end().add(term, Boundary::None, 1), Side::Left)
            }
            (None, _) => (
                Point::new(Line(term.screen_lines() as i32 - 1), term.last_column()),
                Side::Left,
            ),
        };
        let found = match direction {
            SearchDirection::Older => term.search_next(regex, origin, Direction::Left, side, None),
            SearchDirection::Newer if self.current.is_none() => {
                term.search_next(regex, origin, Direction::Left, side, None)
            }
            SearchDirection::Newer => term.search_next(regex, origin, Direction::Right, side, None),
        };
        match found {
            Some(found) => {
                term.scroll_to_point(*found.start());
                self.current = Some(found);
                true
            }
            None => {
                self.current = None;
                false
            }
        }
    }

    /// Las coincidencias en la pantalla visible (con `display_offset`) y si
    /// una es la actual. Vacío sin búsqueda.
    pub fn visible_matches<T>(&mut self, term: &Term<T>) -> Vec<(Match, bool)> {
        let Some(regex) = self.regex.as_mut() else {
            return Vec::new();
        };
        let offset = term.grid().display_offset() as i32;
        let start = Point::new(Line(-offset), Column(0));
        let end = Point::new(
            Line(term.screen_lines() as i32 - 1 - offset),
            term.last_column(),
        );
        let current = self.current.clone();
        RegexIter::new(start, end, Direction::Right, term, regex)
            .map(|found| {
                let is_current = current.as_ref() == Some(&found);
                (found, is_current)
            })
            .collect()
    }
}

/// La búsqueda es de texto literal: se escapan los metacaracteres.
fn escape(query: &str) -> String {
    let mut escaped = String::with_capacity(query.len());
    for c in query.chars() {
        if "\\.+*?()|[]{}^$".contains(c) {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::escape;

    #[test]
    fn metacharacters_are_literal() {
        assert_eq!(escape("a.b*(c)"), r"a\.b\*\(c\)");
        assert_eq!(escape("src/main.rs:12"), r"src/main\.rs:12");
    }
}
