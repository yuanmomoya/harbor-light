use std::path::Path;
use std::time::Duration;

use anyhow::{ensure, Result};
use chrono::Utc;
use rusqlite::{Connection, OpenFlags, OptionalExtension};

use crate::activity::{ActivitySnapshot, ProviderResets};
use crate::paths::Paths;
use crate::providers::Provider;
use crate::status::LightState;

// Antigravity 2.38 stores the CortexStepStatus enum in steps.status.
// WAITING is used for a blocked step until the user answers the card.
const STEP_WAITING: i64 = 9;

/// Overlay the current desktop approval state on the matching hook activity.
/// Missing, busy, or incompatible databases leave the hook state intact.
pub fn apply_approvals(
    paths: &Paths,
    activities: &mut [ActivitySnapshot],
    resets: &ProviderResets,
) {
    let reset = resets.get(&Provider::Antigravity);
    let mut candidates = activities
        .iter_mut()
        .filter(|activity| {
            activity.provider == Provider::Antigravity
                && activity.state == LightState::Working
                && reset.is_none_or(|reset| activity.updated_at > *reset)
                && activity.conversation_id.as_deref().is_some_and(is_uuid)
        })
        .peekable();
    if candidates.peek().is_none() {
        return;
    }

    let data_dir = paths.antigravity_data_dir();
    let Ok(summaries) = open_read_only(&data_dir.join("conversation_summaries.db")) else {
        return;
    };
    let Ok(mut active_turn) = summaries.prepare(
        "SELECT last_user_input_step_index
         FROM conversation_summaries
         WHERE conversation_id = ?1 AND killed = 0
           AND (status IN ('CASCADE_RUN_STATUS_RUNNING', 'CASCADE_RUN_STATUS_BUSY')
                OR not_fully_idle = 1)",
    ) else {
        return;
    };

    let now = Utc::now();
    for activity in candidates {
        let Some(id) = activity.conversation_id.as_deref() else {
            continue;
        };
        let Ok(Some(user_input)) = active_turn
            .query_row([id], |row| row.get::<_, i64>(0))
            .optional()
        else {
            continue;
        };
        let steps_path = data_dir.join("conversations").join(format!("{id}.db"));
        if is_waiting(&steps_path, user_input).unwrap_or(false) {
            activity.state = LightState::Waiting;
            activity.updated_at = now;
        }
    }
}

fn is_waiting(path: &Path, after_step: i64) -> Result<bool> {
    let waiting = open_read_only(path)?.query_row(
        "SELECT EXISTS(SELECT 1 FROM steps WHERE idx > ?1 AND status = ?2)",
        [after_step, STEP_WAITING],
        |row| row.get(0),
    )?;
    Ok(waiting)
}

fn open_read_only(path: &Path) -> Result<Connection> {
    // Antigravity's live databases use WAL. Without both sidecars, SQLite can
    // create them even when the main database is opened with READ_ONLY.
    for suffix in ["-wal", "-shm"] {
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(suffix);
        ensure!(
            Path::new(&sidecar).is_file(),
            "Antigravity database is not live"
        );
    }
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    db.busy_timeout(Duration::ZERO)?;
    Ok(db)
}

fn is_uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activity::resolve_display_state;
    use crate::status::DisplayState;

    #[test]
    fn polling_does_not_open_a_closed_wal_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.db");
        Connection::open(&path)
            .unwrap()
            .execute_batch("PRAGMA journal_mode = WAL; CREATE TABLE steps(idx INTEGER);")
            .unwrap();
        assert!(open_read_only(&path).is_err());
        assert!(!dir.path().join("session.db-wal").exists());
        assert!(!dir.path().join("session.db-shm").exists());
    }

    #[test]
    fn current_waiting_step_overrides_only_the_matching_activity() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths {
            home: home.path().to_path_buf(),
            codex_home: None,
            claude_home: None,
        };
        let root = paths.antigravity_data_dir();
        std::fs::create_dir_all(root.join("conversations")).unwrap();
        let summaries = Connection::open(root.join("conversation_summaries.db")).unwrap();
        summaries
            .execute_batch(
                "PRAGMA journal_mode = WAL;
                 CREATE TABLE conversation_summaries (
                     conversation_id TEXT PRIMARY KEY, status TEXT, killed INTEGER,
                     not_fully_idle INTEGER, last_user_input_step_index INTEGER
                 );",
            )
            .unwrap();
        let id = "55555555-5555-5555-5555-555555555555";
        let other_id = "77777777-7777-7777-7777-777777777777";
        for (test_id, state) in [
            (id, "CASCADE_RUN_STATUS_RUNNING"),
            (other_id, "CASCADE_RUN_STATUS_IDLE"),
        ] {
            summaries
                .execute(
                    "INSERT INTO conversation_summaries VALUES (?1, ?2, 0, 0, 4)",
                    [test_id, state],
                )
                .unwrap();
        }
        let open_steps = |id| {
            let steps =
                Connection::open(root.join("conversations").join(format!("{id}.db"))).unwrap();
            steps
                .execute_batch(
                    "PRAGMA journal_mode = WAL;
                     CREATE TABLE steps (idx INTEGER PRIMARY KEY, status INTEGER);
                     INSERT INTO steps VALUES (3, 9), (5, 9);",
                )
                .unwrap();
            steps
        };
        let steps = open_steps(id);
        let _other_steps = open_steps(other_id);
        let snapshot = |id: &str| ActivitySnapshot {
            provider: Provider::Antigravity,
            activity_id: id.to_owned(),
            conversation_id: Some(id.to_owned()),
            generation_id: None,
            pending_approvals: Vec::new(),
            workspace_roots: Vec::new(),
            state: LightState::Working,
            updated_at: Utc::now(),
            source: "hook".into(),
            event: "PreInvocation".into(),
        };
        let original = [snapshot(id), snapshot(other_id)];
        let mut activities = original.clone();
        let resets = ProviderResets::new();
        apply_approvals(&paths, &mut activities, &resets);
        assert_eq!(activities[0].state, LightState::Waiting);
        assert_eq!(activities[1], original[1]);
        assert_eq!(
            resolve_display_state(None, &activities, &[], &resets),
            DisplayState::WAITING_AND_WORKING
        );

        // Completion or denial clears the overlay even with a historical WAITING row.
        for status in [3, 7] {
            steps
                .execute("UPDATE steps SET status = ?1 WHERE idx = 5", [status])
                .unwrap();
            let mut activities = original.clone();
            apply_approvals(&paths, &mut activities, &resets);
            assert_eq!(activities, original);
        }
        steps
            .execute("UPDATE steps SET status = 9 WHERE idx = 5", [])
            .unwrap();
        let resets = ProviderResets::from([(Provider::Antigravity, Utc::now())]);
        let mut activities = original.clone();
        apply_approvals(&paths, &mut activities, &resets);
        assert_eq!(activities, original);
    }
}
