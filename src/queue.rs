use crate::model::{BuildOrigin, QueuedItem};
use rusqlite::{Connection, OpenFlags};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone)]
pub struct BulkQueueState {
    pub active_task: Option<String>,
    pub ready_queue: Vec<QueuedItem>,
    pub editing_sessions: Vec<QueuedItem>,
}

/// Reads a project's `Intermediate/BuildQueue/bulk.sqlite` in strictly read-only mode
/// so UEMon never blocks or mutates `Bulk.py` or active builds.
pub fn read_bulk_queue(project_root: &Path) -> Option<BulkQueueState> {
    let db_path = project_root
        .join("Intermediate")
        .join("BuildQueue")
        .join("bulk.sqlite");
    if !db_path.exists() {
        return None;
    }

    let conn = Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);

    let active_owner: Option<String> = conn
        .query_row("SELECT owner FROM build LIMIT 1", [], |row| row.get(0))
        .ok();

    let mut stmt = conn
        .prepare("SELECT id, task, state, stamp FROM sessions ORDER BY stamp ASC")
        .ok()?;

    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, f64>(3)?,
            ))
        })
        .ok()?;

    let worktree = project_root
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "Projeto".to_string());
    let root_str = project_root.to_string_lossy().to_string();

    let mut active_task: Option<String> = None;
    let mut ready_queue = Vec::new();
    let mut editing_sessions = Vec::new();

    for row in rows.flatten() {
        let (id, task, state, stamp) = row;
        let age_secs = (now - stamp).max(0.0) as u64;

        // Ignore stale edit entries older than 1 hour (matches Bulk.py TTL)
        if state == "edit" && age_secs > 3600 {
            continue;
        }
        let clean_task = if task.trim().is_empty() {
            id.clone()
        } else {
            task.trim().to_string()
        };

        let origin = infer_origin_from_session_id(&id);

        if let Some(ref owner) = active_owner {
            if owner.contains(&id) || (state == "ready" && active_task.is_none()) {
                active_task = Some(clean_task.clone());
            }
        }

        let age_str = format_age(age_secs);

        match state.as_str() {
            "ready" | "fix" => {
                let reason = if state == "fix" {
                    format!("Corrigir · {}", age_str)
                } else {
                    format!("Pronto · {}", age_str)
                };
                ready_queue.push(QueuedItem {
                    session_id: id,
                    project_root: root_str.clone(),
                    origin,
                    session_name: clean_task,
                    target: worktree.clone(),
                    worktree: worktree.clone(),
                    reason,
                });
            }
            "edit" => {
                editing_sessions.push(QueuedItem {
                    session_id: id,
                    project_root: root_str.clone(),
                    origin,
                    session_name: clean_task,
                    target: worktree.clone(),
                    worktree: worktree.clone(),
                    reason: format!("A editar · {}", age_str),
                });
            }
            _ => {}
        }
    }

    Some(BulkQueueState {
        active_task,
        ready_queue,
        editing_sessions,
    })
}

/// Removes a stuck/ghost session from `Intermediate/BuildQueue/bulk.sqlite`.
pub fn remove_bulk_session(project_root: &Path, session_id: &str) {
    let db_path = project_root
        .join("Intermediate")
        .join("BuildQueue")
        .join("bulk.sqlite");
    if !db_path.exists() {
        return;
    }
    if let Ok(conn) = Connection::open(&db_path) {
        let _ = conn.busy_timeout(std::time::Duration::from_secs(3));
        let _ = conn.execute("DELETE FROM sessions WHERE id = ?1", [session_id]);
    }
}

fn format_age(secs: u64) -> String {
    if secs < 60 {
        "agora".to_string()
    } else if secs < 3600 {
        format!("há {}m", secs / 60)
    } else {
        format!("há {}h", secs / 3600)
    }
}

fn infer_origin_from_session_id(id: &str) -> BuildOrigin {
    let lower = id.to_ascii_lowercase();
    if lower.contains("antigravity") || lower.contains("agy") {
        BuildOrigin::Antigravity
    } else if lower.contains("claude") {
        BuildOrigin::Claude
    } else if lower.starts_with("ps:") {
        BuildOrigin::Terminal
    } else if id.len() >= 20 && id.contains('-') {
        BuildOrigin::Codex
    } else {
        BuildOrigin::Unknown
    }
}
