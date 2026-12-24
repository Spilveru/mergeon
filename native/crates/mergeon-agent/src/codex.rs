//! Codex no tiene hooks de estado: con `tui.notifications` emite una
//! notificación OSC 9 al pedir una aprobación ("Approval requested: …") y al
//! terminar el turno ("Agent turn complete" o un resumen de la respuesta).
//! El lanzador la fuerza a OSC 9 y sin depender del foco.

use crate::{AgentState, clean_reason};

/// Argumentos que el lanzador agrega a `codex`.
pub const LAUNCH_ARGS: &[&str] = &[
    "-c",
    "tui.notifications=true",
    "-c",
    "tui.notification_method=osc9",
    "-c",
    "tui.notification_condition=always",
];

/// Lo que dice una notificación de Codex del estado de la sesión.
pub fn classify(title: Option<&str>, body: &str) -> (AgentState, Option<String>) {
    let text = match title {
        Some(title) if !title.is_empty() => format!("{title} {body}"),
        _ => body.to_string(),
    };
    let lower = text.to_lowercase();
    let waiting = [
        "approval requested",
        "wants to",
        "approve",
        "question",
        "needs your",
    ]
    .iter()
    .any(|needle| lower.contains(needle));
    if waiting {
        (AgentState::NeedsInput, clean_reason(&text))
    } else {
        (AgentState::Finished, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approvals_need_input_and_the_rest_finishes_the_turn() {
        assert_eq!(
            classify(None, "Approval requested: cargo test"),
            (
                AgentState::NeedsInput,
                Some("Approval requested: cargo test".into())
            )
        );
        assert_eq!(
            classify(None, "Codex wants to edit 3 files"),
            (
                AgentState::NeedsInput,
                Some("Codex wants to edit 3 files".into())
            )
        );
        assert_eq!(
            classify(None, "Agent turn complete"),
            (AgentState::Finished, None)
        );
        assert_eq!(
            classify(Some("Codex"), "Listo: los tests pasan."),
            (AgentState::Finished, None)
        );
    }
}
