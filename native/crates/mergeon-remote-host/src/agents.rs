//! Estado de los agentes del host para Remote Watch (protocolo v3).
//!
//! Los hooks de Claude Code instalados con `mergeon-watch hooks install` (o
//! los terminales de la app, en el host embebido) escriben un registro por
//! sesión en un spool. Cada repositorio vigilado manda solo las sesiones cuyo
//! directorio cae dentro de él o de uno de sus worktrees: un cliente nunca ve
//! sesiones de repositorios que el host no expone ni de carpetas sueltas.

use std::path::{Path, PathBuf};

use mergeon_agent::{AgentRecord, now_ms, spool};
use mergeon_observe::ObserveSnapshot;

/// Sesiones sin cambios por más de esto no se muestran (un agente que murió
/// sin `SessionEnd` no queda trabajando para siempre en el cliente).
pub const MAX_AGENT_AGE_MS: u64 = 12 * 60 * 60 * 1000;

/// Huella del spool, para no releerlo si no cambió.
pub type SpoolFingerprint = Vec<(String, u64, Option<std::time::SystemTime>)>;

/// Las sesiones del spool que pertenecen al repositorio `repo_path` (o a uno
/// de sus `worktrees`), sin la pestaña de terminal (dato local del host) y
/// sin las viejas, ordenadas por sesión.
pub fn agents_for_repository(
    records: &[AgentRecord],
    repo_path: &Path,
    worktrees: &[String],
    now: u64,
) -> Vec<AgentRecord> {
    let mut roots: Vec<PathBuf> = std::iter::once(repo_path.to_path_buf())
        .chain(worktrees.iter().map(PathBuf::from))
        .map(|path| canonical(&path))
        .collect();
    roots.sort();
    roots.dedup();
    let mut agents: Vec<AgentRecord> = records
        .iter()
        .filter(|record| !record.cwd.is_empty())
        .filter(|record| now.saturating_sub(record.ts) <= MAX_AGENT_AGE_MS)
        .filter(|record| {
            let cwd = canonical(Path::new(&record.cwd));
            roots.iter().any(|root| cwd.starts_with(root))
        })
        .map(|record| AgentRecord {
            terminal: None,
            ..record.clone()
        })
        .collect();
    agents.sort_by(|a, b| a.session.cmp(&b.session));
    agents
}

/// Lee el spool y deja en `snapshot.agents` las sesiones del repositorio.
pub fn attach_agents(snapshot: &mut ObserveSnapshot, spool_dir: Option<&Path>, repo_path: &Path) {
    let Some(dir) = spool_dir else {
        return;
    };
    let worktrees: Vec<String> = snapshot.worktrees.iter().map(|w| w.path.clone()).collect();
    snapshot.agents = agents_for_repository(&spool::read_all(dir), repo_path, &worktrees, now_ms());
}

fn canonical(path: &Path) -> PathBuf {
    dunce_canonicalize(path).unwrap_or_else(|| path.to_path_buf())
}

/// `canonicalize` sin el prefijo `\\?\` de Windows, para que las rutas del
/// spool (escritas por el agente) y las del catálogo se comparen igual.
fn dunce_canonicalize(path: &Path) -> Option<PathBuf> {
    let canonical = std::fs::canonicalize(path).ok()?;
    #[cfg(windows)]
    {
        let text = canonical.to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\")
            && !rest.starts_with("UNC\\")
        {
            return Some(PathBuf::from(rest));
        }
    }
    Some(canonical)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mergeon_agent::{AgentKind, AgentState};

    fn record(session: &str, cwd: &Path, ts: u64) -> AgentRecord {
        AgentRecord {
            agent: AgentKind::Claude,
            session: session.into(),
            state: AgentState::NeedsInput,
            reason: Some("Permission: Bash".into()),
            cwd: cwd.to_string_lossy().into_owned(),
            terminal: Some("123-1".into()),
            ts,
        }
    }

    #[test]
    fn only_sessions_inside_the_repository_or_its_worktrees_are_exposed() {
        let tmp = tempfile::tempdir().unwrap();
        let exposed = tmp.path().join("exposed");
        let worktree = tmp.path().join("exposed-wt");
        let hidden = tmp.path().join("hidden");
        let loose = tmp.path().join("loose");
        // Un hermano con prefijo común no cuenta como "dentro".
        let sibling = tmp.path().join("exposed-other");
        for dir in [&exposed, &worktree, &hidden, &loose, &sibling] {
            std::fs::create_dir_all(dir.join("src")).unwrap();
        }
        let now = 10 * MAX_AGENT_AGE_MS;
        let records = vec![
            record("a-root", &exposed, now),
            record("b-subdir", &exposed.join("src"), now),
            record("c-worktree", &worktree, now),
            record("d-hidden", &hidden, now),
            record("e-loose", &loose, now),
            record("f-sibling", &sibling, now),
            record("g-old", &exposed, now - MAX_AGENT_AGE_MS - 1),
            AgentRecord {
                cwd: String::new(),
                ..record("h-no-cwd", &exposed, now)
            },
        ];

        let agents = agents_for_repository(
            &records,
            &exposed,
            &[worktree.to_string_lossy().into_owned()],
            now,
        );

        let sessions: Vec<&str> = agents.iter().map(|a| a.session.as_str()).collect();
        assert_eq!(sessions, ["a-root", "b-subdir", "c-worktree"]);
        assert!(agents.iter().all(|a| a.terminal.is_none()));
        assert!(
            agents
                .iter()
                .all(|a| a.reason.as_deref() == Some("Permission: Bash"))
        );
    }

    #[test]
    fn attach_agents_reads_the_spool_and_is_a_no_op_without_one() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let spool_dir = tmp.path().join("spool");
        std::fs::create_dir_all(&repo).unwrap();
        spool::write(&spool_dir, &record("s1", &repo, now_ms())).unwrap();
        spool::write(&spool_dir, &record("s2", tmp.path(), now_ms())).unwrap();

        let mut snapshot = ObserveSnapshot::default();
        attach_agents(&mut snapshot, None, &repo);
        assert!(snapshot.agents.is_empty());

        attach_agents(&mut snapshot, Some(&spool_dir), &repo);
        let sessions: Vec<&str> = snapshot.agents.iter().map(|a| a.session.as_str()).collect();
        assert_eq!(sessions, ["s1"]);
    }
}
