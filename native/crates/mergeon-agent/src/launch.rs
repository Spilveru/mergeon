//! El comando que una pestaña «Claude Code» o «Codex» escribe en su shell.
//!
//! La pestaña abre el shell del usuario (con su `PATH`, sus alias y su
//! perfil) y le escribe el comando, como si se tecleara: al salir del agente
//! queda el shell. Por eso el comando se cita según el shell.

use std::path::Path;

use crate::{AgentKind, codex};

/// Cómo cita argumentos el shell de la pestaña.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellFlavor {
    /// sh, bash, zsh, fish…: comillas simples.
    Posix,
    /// PowerShell y pwsh: comillas simples, `'` se duplica.
    PowerShell,
    /// cmd.exe: comillas dobles (una ruta no puede llevar `"`).
    Cmd,
}

impl ShellFlavor {
    /// El tipo de shell según el programa de la pestaña (`None`: el shell
    /// por defecto, PowerShell en Windows).
    pub fn for_program(program: Option<&str>) -> Self {
        let Some(program) = program else {
            return if cfg!(windows) {
                ShellFlavor::PowerShell
            } else {
                ShellFlavor::Posix
            };
        };
        // `Path` no separa `\` fuera de Windows: se corta a mano.
        let name = program
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(program)
            .to_ascii_lowercase();
        let stem = name.strip_suffix(".exe").unwrap_or(&name);
        match stem {
            "pwsh" | "powershell" => ShellFlavor::PowerShell,
            "cmd" => ShellFlavor::Cmd,
            _ => ShellFlavor::Posix,
        }
    }

    pub fn quote(self, arg: &str) -> String {
        match self {
            ShellFlavor::Posix => format!("'{}'", arg.replace('\'', r"'\''")),
            ShellFlavor::PowerShell => format!("'{}'", arg.replace('\'', "''")),
            ShellFlavor::Cmd => format!("\"{}\"", arg.replace('"', "")),
        }
    }
}

/// El comando (sin el Enter) que lanza el agente. Claude Code recibe el
/// archivo de settings con los hooks de Mergeon si lo hay; Codex, la
/// configuración que le hace avisar por OSC 9.
pub fn launch_command(
    kind: AgentKind,
    claude_settings: Option<&Path>,
    flavor: ShellFlavor,
) -> String {
    match kind {
        AgentKind::Claude => match claude_settings {
            Some(settings) => format!(
                "claude --settings {}",
                flavor.quote(&settings.to_string_lossy())
            ),
            None => "claude".into(),
        },
        AgentKind::Codex => {
            let mut command = String::from("codex");
            for arg in codex::LAUNCH_ARGS {
                command.push(' ');
                command.push_str(arg);
            }
            command
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_flavor_follows_the_program() {
        assert_eq!(
            ShellFlavor::for_program(Some("/bin/zsh")),
            ShellFlavor::Posix
        );
        assert_eq!(ShellFlavor::for_program(Some("fish")), ShellFlavor::Posix);
        assert_eq!(
            ShellFlavor::for_program(Some(r"C:\Program Files\PowerShell\7\pwsh.exe")),
            ShellFlavor::PowerShell
        );
        assert_eq!(
            ShellFlavor::for_program(Some("PowerShell.EXE")),
            ShellFlavor::PowerShell
        );
        assert_eq!(
            ShellFlavor::for_program(Some(r"C:\Windows\System32\cmd.exe")),
            ShellFlavor::Cmd
        );
    }

    #[test]
    fn quoting_survives_spaces_and_quotes() {
        assert_eq!(ShellFlavor::Posix.quote("/a b/it's"), r"'/a b/it'\''s'");
        assert_eq!(
            ShellFlavor::PowerShell.quote(r"C:\a b\it's"),
            r"'C:\a b\it''s'"
        );
        assert_eq!(ShellFlavor::Cmd.quote(r"C:\a b"), r#""C:\a b""#);
    }

    #[test]
    fn claude_gets_the_settings_file() {
        let path = Path::new("/data/Application Support/claude-settings-1.json");
        assert_eq!(
            launch_command(AgentKind::Claude, Some(path), ShellFlavor::Posix),
            "claude --settings '/data/Application Support/claude-settings-1.json'"
        );
        assert_eq!(
            launch_command(AgentKind::Claude, None, ShellFlavor::Posix),
            "claude"
        );
    }

    #[test]
    fn codex_gets_osc9_notifications() {
        let command = launch_command(AgentKind::Codex, None, ShellFlavor::PowerShell);
        assert!(command.starts_with("codex -c tui.notifications=true"));
        assert!(command.contains("tui.notification_method=osc9"));
    }
}
