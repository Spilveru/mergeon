//! El spool: un archivo `<sesión>.json` por sesión de agente en un directorio
//! que la app vigila. El hook escribe de forma atómica (archivo temporal y
//! `rename`); en Unix el directorio es `0700` y los archivos `0600`.

use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::AgentRecord;

const EXTENSION: &str = "json";
const MAX_ID: usize = 100;

/// Nombre de archivo seguro para una sesión: letras, números, `-` y `_`.
pub fn file_name(session: &str) -> String {
    let mut id: String = session
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(MAX_ID)
        .collect();
    if id.is_empty() {
        id = "unknown".into();
    }
    format!("{id}.{EXTENSION}")
}

pub fn path_for(dir: &Path, session: &str) -> PathBuf {
    dir.join(file_name(session))
}

fn create_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir)
    }
}

fn create_private(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path)
}

/// Escribe (o reemplaza) el registro de su sesión.
pub fn write(dir: &Path, record: &AgentRecord) -> io::Result<()> {
    let json = serde_json::to_vec(record).map_err(io::Error::other)?;
    write_atomic(dir, &file_name(&record.session), &json)
}

/// Escribe `dir/name` de una vez (temporal y `rename`): quien lee nunca ve
/// un archivo a medias. Directorio y archivo, solo para el usuario.
pub(crate) fn write_atomic(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    create_dir(dir)?;
    let temporary = dir.join(format!(
        ".{name}.{}-{}.tmp",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let result = create_private(&temporary)
        .and_then(|mut file| file.write_all(bytes))
        .and_then(|()| fs::rename(&temporary, dir.join(name)));
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

/// Borra el registro de una sesión (si no existe, no es un error).
pub fn remove(dir: &Path, session: &str) -> io::Result<()> {
    match fs::remove_file(path_for(dir, session)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Lee un registro; `None` si falta o no se entiende.
pub fn read(dir: &Path, session: &str) -> Option<AgentRecord> {
    let bytes = fs::read(path_for(dir, session)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Todos los registros válidos del spool (los temporales y los que no se
/// entienden se saltan).
pub fn read_all(dir: &Path) -> Vec<AgentRecord> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut records: Vec<AgentRecord> = entries
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            !name.starts_with('.') && name.ends_with(".json")
        })
        .filter_map(|entry| fs::read(entry.path()).ok())
        .filter_map(|bytes| serde_json::from_slice(&bytes).ok())
        .collect();
    records.sort_by(|a, b| a.session.cmp(&b.session));
    records
}

/// Huella barata del contenido del directorio (nombre, tamaño, fecha) para
/// saber si hay que releerlo.
pub fn fingerprint(dir: &Path) -> Vec<(String, u64, Option<std::time::SystemTime>)> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut items: Vec<_> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                return None;
            }
            let meta = entry.metadata().ok()?;
            Some((name, meta.len(), meta.modified().ok()))
        })
        .collect();
    items.sort();
    items
}

/// Borra las sesiones de una pestaña de terminal (se cerró o su shell salió).
pub fn remove_terminal(dir: &Path, terminal: &str) {
    for record in read_all(dir) {
        if record.terminal.as_deref() == Some(terminal) {
            let _ = remove(dir, &record.session);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AgentKind, AgentState};

    fn record(session: &str, state: AgentState, terminal: &str) -> AgentRecord {
        AgentRecord {
            agent: AgentKind::Claude,
            session: session.into(),
            state,
            reason: None,
            cwd: "/repo".into(),
            terminal: Some(terminal.into()),
            ts: 1,
        }
    }

    #[test]
    fn writes_replaces_reads_and_removes() {
        let dir = tempfile::tempdir().unwrap();
        let spool = dir.path().join("agents");
        write(&spool, &record("a", AgentState::Working, "t1")).unwrap();
        write(&spool, &record("a", AgentState::Finished, "t1")).unwrap();
        write(&spool, &record("b", AgentState::Idle, "t2")).unwrap();
        // Basura y temporales no cuentan.
        fs::write(spool.join("roto.json"), b"{").unwrap();
        fs::write(spool.join(".c.json.1-0.tmp"), b"{}").unwrap();

        let records = read_all(&spool);
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].state, AgentState::Finished);
        assert_eq!(read(&spool, "b").unwrap().state, AgentState::Idle);

        remove_terminal(&spool, "t1");
        assert!(read(&spool, "a").is_none());
        remove(&spool, "b").unwrap();
        remove(&spool, "b").unwrap();
        assert!(read_all(&spool).is_empty());
    }

    #[test]
    fn session_ids_cannot_escape_the_directory() {
        assert_eq!(file_name("../../etc/passwd"), "etcpasswd.json");
        assert_eq!(file_name(""), "unknown.json");
        assert_eq!(file_name("3f2a-11_x"), "3f2a-11_x.json");
        assert_eq!(file_name(&"a".repeat(500)).len(), MAX_ID + 5);
    }

    #[cfg(unix)]
    #[test]
    fn the_spool_is_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let spool = dir.path().join("agents");
        write(&spool, &record("a", AgentState::Idle, "t")).unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&spool), 0o700);
        assert_eq!(mode(&path_for(&spool, "a")), 0o600);
    }

    #[test]
    fn the_fingerprint_changes_when_a_record_changes() {
        let dir = tempfile::tempdir().unwrap();
        let before = fingerprint(dir.path());
        write(dir.path(), &record("a", AgentState::Idle, "t")).unwrap();
        let after = fingerprint(dir.path());
        assert_ne!(before, after);
    }
}
