//! Hace que bash y zsh emitan las marcas de comando (OSC 133) sin tocar los
//! archivos del usuario.
//!
//! El shell arranca leyendo un script de Mergeon, que devuelve el entorno a su
//! sitio, carga los archivos de siempre y añade sus hooks al prompt:
//!
//! - **bash** (4.4 o posterior): `--posix` con `ENV` apuntando al script. En
//!   modo POSIX bash solo lee ese archivo y sigue siendo un shell de login.
//! - **zsh**: `ZDOTDIR` apunta a una carpeta con nuestro `.zshenv`.
//!
//! El resto de shells se lanza tal cual (fish 4 ya emite las marcas).

use std::io;
use std::path::Path;

const BASH_SCRIPT: &str = include_str!("shell/integration.bash");
const ZSH_ENV: &str = include_str!("shell/zshenv.zsh");

/// Lo que cambia al lanzar el shell.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Injection {
    /// Van antes de los argumentos del shell.
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

/// Escribe en `dir` el script del shell y dice cómo lanzarlo. `None`: ese
/// shell, o esa forma de lanzarlo, no se integra. `user_var` da las variables
/// que recibiría el shell.
pub(crate) fn prepare(
    dir: &Path,
    program: &str,
    args: &[String],
    user_var: impl Fn(&str) -> Option<String>,
) -> io::Result<Option<Injection>> {
    let login = args.iter().any(|arg| arg == "-l" || arg == "--login");
    // Con otros argumentos (`-c`, `--norc`…) no es el shell interactivo de
    // siempre.
    if !args
        .iter()
        .all(|arg| matches!(arg.as_str(), "-l" | "--login" | "-i"))
    {
        return Ok(None);
    }
    // Las variables del entorno viajan como texto.
    if dir.to_str().is_none() {
        return Ok(None);
    }
    match program.rsplit('/').next() {
        // El bash 3.2 de Apple no lee `ENV`: quedaría sin configuración.
        Some("bash") if login && !(cfg!(target_os = "macos") && program == "/bin/bash") => {
            let script = dir.join("integration.bash");
            let path = script.to_string_lossy().into_owned();
            // bash expande el valor de `ENV` como entre comillas dobles.
            if path.contains(['$', '`', '\\', '"']) {
                return Ok(None);
            }
            write_if_changed(&script, BASH_SCRIPT)?;
            let mut env = vec![("ENV".to_string(), path)];
            env.extend(user_var("ENV").map(|value| ("MERGEON_USER_ENV".to_string(), value)));
            Ok(Some(Injection {
                args: vec!["--posix".into()],
                env,
            }))
        }
        Some("zsh") => {
            let zdotdir = dir.join("zsh");
            write_if_changed(&zdotdir.join(".zshenv"), ZSH_ENV)?;
            let mut env = vec![(
                "ZDOTDIR".to_string(),
                zdotdir.to_string_lossy().into_owned(),
            )];
            env.extend(
                user_var("ZDOTDIR").map(|value| ("MERGEON_USER_ZDOTDIR".to_string(), value)),
            );
            Ok(Some(Injection {
                args: Vec::new(),
                env,
            }))
        }
        _ => Ok(None),
    }
}

/// Escribe con temporal y `rename`: otro Mergeon puede estar lanzando un shell
/// que lee el mismo archivo.
fn write_if_changed(path: &Path, content: &str) -> io::Result<()> {
    if std::fs::read(path).is_ok_and(|current| current == content.as_bytes()) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&temporary, content)?;
    std::fs::rename(&temporary, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| arg.to_string()).collect()
    }

    #[test]
    fn only_touches_the_interactive_shells_it_knows() {
        let dir = tempfile::tempdir().unwrap();
        let prepare = |program: &str, list: &[&str]| {
            prepare(dir.path(), program, &args(list), |_| None).unwrap()
        };
        assert_eq!(prepare("/usr/bin/fish", &["-l"]), None);
        assert_eq!(prepare("/bin/sh", &["-l"]), None);
        assert_eq!(prepare("/usr/bin/bash", &["-c", "true"]), None);
        assert_eq!(prepare("/usr/bin/bash", &[]), None, "no es de login");
        assert_eq!(prepare("/usr/bin/zsh", &["-f"]), None);
        assert!(
            std::fs::read_dir(dir.path()).unwrap().next().is_none(),
            "no escribe nada si no se integra"
        );
        assert!(prepare("/usr/bin/bash", &["-l"]).is_some());
        assert!(prepare("/usr/bin/zsh", &["-l"]).is_some());
    }

    #[test]
    fn hands_over_the_variables_it_replaces() {
        let dir = tempfile::tempdir().unwrap();
        let user = |name: &str| (name == "ENV" || name == "ZDOTDIR").then(|| "/mine".to_string());
        let value = |injection: &Injection, name: &str| {
            let found = injection.env.iter().find(|(key, _)| key == name);
            found.map(|(_, value)| value.clone())
        };
        let bash = prepare(dir.path(), "/usr/bin/bash", &args(&["-l"]), user)
            .unwrap()
            .unwrap();
        assert_eq!(bash.args, ["--posix"]);
        assert_eq!(value(&bash, "MERGEON_USER_ENV").as_deref(), Some("/mine"));
        assert_eq!(
            std::fs::read_to_string(value(&bash, "ENV").unwrap()).unwrap(),
            BASH_SCRIPT
        );
        let zsh = prepare(dir.path(), "zsh", &[], user).unwrap().unwrap();
        assert_eq!(
            value(&zsh, "MERGEON_USER_ZDOTDIR").as_deref(),
            Some("/mine")
        );
        let zdotdir = value(&zsh, "ZDOTDIR").unwrap();
        assert_eq!(
            std::fs::read_to_string(Path::new(&zdotdir).join(".zshenv")).unwrap(),
            ZSH_ENV
        );
    }

    /// Una versión anterior del script se reemplaza, y una ruta que bash
    /// expandiría deja el shell como estaba.
    #[test]
    fn refreshes_the_script_and_refuses_paths_bash_would_expand() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("integration.bash");
        std::fs::write(&script, "viejo").unwrap();
        prepare(dir.path(), "bash", &args(&["-l"]), |_| None).unwrap();
        assert_eq!(std::fs::read_to_string(&script).unwrap(), BASH_SCRIPT);
        let odd = dir.path().join("a$HOME");
        assert_eq!(
            prepare(&odd, "bash", &args(&["-l"]), |_| None).unwrap(),
            None
        );
    }
}
