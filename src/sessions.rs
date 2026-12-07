use std::cmp::Reverse;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::Deserialize;

use crate::status::LightState;

/// Last-resort lease for a working session when Codex disappears without a
/// terminal event (power loss, crash before AppKit notification, corrupt log).
/// Normal quits are reset immediately by the workspace termination observer.
pub const WORKING_IDLE_AFTER: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// One Codex rollout session and the light state inferred from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSnapshot {
    pub path: PathBuf,
    pub session_id: Option<String>,
    pub turn_id: Option<String>,
    /// 只有日志明确记录了 `task_started` 才有值，用来区分新一轮与旧轮的迟到事件。
    pub started_at: Option<DateTime<Utc>>,
    pub state: LightState,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Deserialize)]
struct Envelope {
    #[serde(default)]
    timestamp: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    payload: serde_json::Value,
}

/// Scan recent rollout JSONL files and return per-session states.
///
/// Only task lifecycle and explicit user-attention events are treated as
/// stable signals. A manually stopped response ends with `turn_aborted`
/// instead of `task_complete`.
pub fn scan_sessions(sessions_dir: &Path) -> Vec<SessionSnapshot> {
    let mut files = recent_rollout_files(sessions_dir);
    files.sort_by_key(|entry| Reverse(entry.1));
    files.truncate(24);

    files
        .into_iter()
        .filter_map(|(path, _)| parse_rollout(&path))
        .collect()
}

fn recent_rollout_files(sessions_dir: &Path) -> Vec<(PathBuf, std::time::SystemTime)> {
    let mut out = Vec::new();
    if !sessions_dir.exists() {
        return out;
    }
    let cutoff = std::time::SystemTime::now()
        .checked_sub(std::time::Duration::from_secs(36 * 3600))
        .unwrap_or(std::time::UNIX_EPOCH);

    let Ok(year_dirs) = fs::read_dir(sessions_dir) else {
        return out;
    };
    for year in year_dirs.flatten() {
        let year_path = year.path();
        if !year_path.is_dir() {
            continue;
        }
        let Ok(month_dirs) = fs::read_dir(&year_path) else {
            continue;
        };
        for month in month_dirs.flatten() {
            let month_path = month.path();
            if !month_path.is_dir() {
                continue;
            }
            let Ok(day_dirs) = fs::read_dir(&month_path) else {
                continue;
            };
            for day in day_dirs.flatten() {
                let day_path = day.path();
                if !day_path.is_dir() {
                    continue;
                }
                let Ok(entries) = fs::read_dir(&day_path) else {
                    continue;
                };
                for entry in entries.flatten() {
                    let path = entry.path();
                    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    if !name.starts_with("rollout-") || !name.ends_with(".jsonl") {
                        continue;
                    }
                    let Ok(meta) = entry.metadata() else {
                        continue;
                    };
                    let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
                    if mtime >= cutoff {
                        out.push((path, mtime));
                    }
                }
            }
        }
    }
    out
}

pub fn parse_rollout(path: &Path) -> Option<SessionSnapshot> {
    let raw = fs::read_to_string(path).ok()?;
    parse_rollout_text(path, &raw)
}

fn parse_rollout_text(path: &Path, raw: &str) -> Option<SessionSnapshot> {
    let mut session_id = session_id_from_filename(path);
    let mut last_task: Option<SessionSnapshot> = None;

    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(env) = serde_json::from_str::<Envelope>(line) else {
            continue;
        };
        match env.kind.as_deref() {
            Some("session_meta") => {
                if let Some(id) = env
                    .payload
                    .get("session_id")
                    .or_else(|| env.payload.get("id"))
                    .and_then(|v| v.as_str())
                {
                    session_id = Some(id.to_string());
                }
            }
            Some("event_msg") => {
                let Some(event) = env.payload.get("type").and_then(|value| value.as_str()) else {
                    continue;
                };
                let state = match event {
                    "task_started"
                    | "exec_command_begin"
                    | "exec_command_end"
                    | "patch_apply_begin"
                    | "patch_apply_end"
                    | "mcp_tool_call_begin"
                    | "mcp_tool_call_end"
                    | "agent_reasoning"
                    | "agent_message"
                    | "item_completed" => LightState::Working,
                    "exec_approval_request"
                    | "apply_patch_approval_request"
                    | "request_permissions"
                    | "request_user_input"
                    | "elicitation_request" => LightState::Waiting,
                    "task_complete" => LightState::Done,
                    "turn_aborted" => LightState::Idle,
                    _ => continue,
                };
                let turn_id = env.payload.get("turn_id").and_then(|value| value.as_str());
                // 只有能推断灯态的事件才更新时间，其他日志不能延长黄灯或红灯。
                let updated_at = env
                    .timestamp
                    .as_deref()
                    .and_then(parse_ts)
                    .unwrap_or_else(|| file_mtime_utc(path));
                if let Some(current) = last_task.as_mut().filter(|_| event != "task_started") {
                    // 普通进度不能重开已停止的轮次，也不能清除显式等待审批的状态。
                    if current
                        .turn_id
                        .as_deref()
                        .zip(turn_id)
                        .is_some_and(|(saved, incoming)| saved != incoming)
                        || updated_at < current.updated_at
                        || (!is_active(current.state) && is_active(state))
                        || (current.state == LightState::Waiting
                            && matches!(
                                event,
                                "agent_reasoning" | "agent_message" | "item_completed"
                            ))
                    {
                        continue;
                    }
                    current.state = state;
                    current.updated_at = updated_at;
                    if current.turn_id.is_none() {
                        current.turn_id = turn_id.map(str::to_owned);
                    }
                } else {
                    last_task = Some(SessionSnapshot {
                        path: path.to_path_buf(),
                        session_id: None,
                        turn_id: turn_id.map(str::to_owned),
                        started_at: (event == "task_started").then_some(updated_at),
                        state,
                        updated_at,
                    });
                }
            }
            _ => {}
        }
    }

    let mut snapshot = last_task?;
    snapshot.session_id = session_id;
    Some(snapshot)
}

pub(crate) fn is_active(state: LightState) -> bool {
    matches!(state, LightState::Working | LightState::Waiting)
}

fn session_id_from_filename(path: &Path) -> Option<String> {
    let name = path.file_stem()?.to_str()?;
    // 缺少会话元数据时，从 rollout-2026-08-20T03-34-00-<uuid> 保留完整会话 ID。
    let id = name.strip_prefix("rollout-")?.get(20..)?;
    (!id.is_empty()).then(|| id.to_owned())
}

fn parse_ts(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|ts| ts.with_timezone(&Utc))
}

fn file_mtime_utc(path: &Path) -> DateTime<Utc> {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .map(DateTime::<Utc>::from)
        .unwrap_or_else(Utc::now)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    use crate::activity::{resolve_display_state, ProviderResets};
    use crate::providers::Provider;
    use crate::status::{DisplayState, StatusSnapshot};

    use tempfile::tempdir;

    #[test]
    fn task_started_means_working() {
        let text = r#"
{"timestamp":"2026-08-20T03:00:00Z","type":"session_meta","payload":{"session_id":"abc"}}
{"timestamp":"2026-08-20T03:00:01Z","type":"event_msg","payload":{"type":"task_started"}}
"#;
        let snap = parse_rollout_text(Path::new("rollout-x-abc.jsonl"), text).unwrap();
        assert_eq!(snap.state, LightState::Working);
        assert_eq!(snap.session_id.as_deref(), Some("abc"));
    }

    #[test]
    fn complete_after_start_means_done() {
        let text = r#"
{"timestamp":"2026-08-20T03:00:00Z","type":"event_msg","payload":{"type":"task_started"}}
{"timestamp":"2026-08-20T03:00:05Z","type":"event_msg","payload":{"type":"token_count"}}
{"timestamp":"2026-08-20T03:00:10Z","type":"event_msg","payload":{"type":"task_complete"}}
"#;
        let snap = parse_rollout_text(Path::new("rollout.jsonl"), text).unwrap();
        assert_eq!(snap.state, LightState::Done);
    }

    #[test]
    fn abort_after_start_means_idle() {
        let text = r#"
{"timestamp":"2026-08-20T03:00:00Z","type":"event_msg","payload":{"type":"task_started"}}
{"timestamp":"2026-08-20T03:00:05Z","type":"event_msg","payload":{"type":"token_count"}}
{"timestamp":"2026-08-20T03:00:10Z","type":"event_msg","payload":{"type":"turn_aborted","reason":"interrupted"}}
{"timestamp":"2026-08-20T03:00:11Z","type":"event_msg","payload":{"type":"item_completed"}}
"#;
        let snap = parse_rollout_text(Path::new("rollout.jsonl"), text).unwrap();
        assert_eq!(snap.state, LightState::Idle);
    }

    #[test]
    fn generic_item_completion_does_not_clear_pending_rollout_approval() {
        let text = r#"
{"timestamp":"2026-08-20T03:00:00Z","type":"event_msg","payload":{"type":"task_started","turn_id":"current"}}
{"timestamp":"2026-08-20T03:00:05Z","type":"event_msg","payload":{"type":"exec_approval_request","turn_id":"current"}}
{"timestamp":"2026-08-20T03:00:06Z","type":"event_msg","payload":{"type":"item_completed","turn_id":"current"}}
{"timestamp":"2026-08-20T03:00:07Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"older"}}
"#;
        let snap = parse_rollout_text(Path::new("rollout.jsonl"), text).unwrap();
        assert_eq!(snap.state, LightState::Waiting);
        assert_eq!(snap.turn_id.as_deref(), Some("current"));
    }

    #[test]
    fn ignores_unrelated_events() {
        let text = r#"
{"timestamp":"2026-08-20T03:00:00Z","type":"response_item","payload":{"type":"function_call"}}
"#;
        assert!(parse_rollout_text(Path::new("rollout.jsonl"), text).is_none());
    }

    #[test]
    fn approval_request_means_waiting() {
        for subtype in [
            "exec_approval_request",
            "apply_patch_approval_request",
            "request_permissions",
        ] {
            let text = format!(
                r#"
{{"timestamp":"2026-08-20T03:00:00Z","type":"event_msg","payload":{{"type":"task_started"}}}}
{{"timestamp":"2026-08-20T03:00:05Z","type":"event_msg","payload":{{"type":"{subtype}"}}}}
"#
            );
            let snap = parse_rollout_text(Path::new("rollout.jsonl"), &text).unwrap();
            assert_eq!(snap.state, LightState::Waiting, "subtype={subtype}");
        }
    }

    #[test]
    fn tool_execution_after_approval_returns_to_working() {
        let text = r#"
{"timestamp":"2026-08-20T03:00:00Z","type":"event_msg","payload":{"type":"task_started"}}
{"timestamp":"2026-08-20T03:00:05Z","type":"event_msg","payload":{"type":"exec_approval_request"}}
{"timestamp":"2026-08-20T03:00:10Z","type":"event_msg","payload":{"type":"exec_command_begin"}}
"#;
        let snap = parse_rollout_text(Path::new("rollout.jsonl"), text).unwrap();
        assert_eq!(snap.state, LightState::Working);
    }

    #[test]
    fn scan_walks_date_tree() {
        let dir = tempdir().unwrap();
        let leaf = dir.path().join("2026/08/20");
        fs::create_dir_all(&leaf).unwrap();
        let file = leaf.join("rollout-2026-08-20T03-00-00-zzzz.jsonl");
        let mut f = fs::File::create(&file).unwrap();
        writeln!(
            f,
            r#"{{"timestamp":"2026-08-20T03:00:00Z","type":"event_msg","payload":{{"type":"task_started"}}}}"#
        )
        .unwrap();
        let sessions = scan_sessions(dir.path());
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].state, LightState::Working);
    }

    #[test]
    fn waiting_hook_outranks_working_session() {
        let sessions = [SessionSnapshot {
            path: PathBuf::from("a.jsonl"),
            session_id: Some("a".into()),
            turn_id: None,
            started_at: None,
            state: LightState::Working,
            updated_at: Utc::now(),
        }];
        let hook = StatusSnapshot::new(
            LightState::Waiting,
            "hook",
            Some("PermissionRequest".into()),
            Some("a".into()),
        );
        assert_eq!(
            resolve_display_state(Some(&hook), &[], &sessions, &ProviderResets::new()),
            DisplayState::WAITING
        );
    }

    #[test]
    fn stale_done_becomes_idle() {
        let mut hook = StatusSnapshot::new(LightState::Done, "hook", None, None);
        hook.updated_at = Utc::now() - chrono::Duration::seconds(10);
        assert_eq!(
            resolve_display_state(Some(&hook), &[], &[], &ProviderResets::new()),
            DisplayState::IDLE
        );
    }

    #[test]
    fn application_termination_resets_older_active_states() {
        let reset_at = Utc::now();
        let sessions = [SessionSnapshot {
            path: PathBuf::from("a.jsonl"),
            session_id: Some("a".into()),
            turn_id: None,
            started_at: None,
            state: LightState::Working,
            updated_at: reset_at - chrono::Duration::seconds(1),
        }];
        let mut hook = StatusSnapshot::new(
            LightState::Waiting,
            "hook",
            Some("PermissionRequest".into()),
            Some("a".into()),
        );
        hook.updated_at = reset_at - chrono::Duration::seconds(1);

        assert_eq!(
            resolve_display_state(
                Some(&hook),
                &[],
                &sessions,
                &ProviderResets::from([(Provider::Codex, reset_at)])
            ),
            DisplayState::IDLE
        );
    }

    #[test]
    fn activity_after_application_termination_becomes_working_again() {
        let reset_at = Utc::now() - chrono::Duration::seconds(2);
        let sessions = [SessionSnapshot {
            path: PathBuf::from("a.jsonl"),
            session_id: Some("a".into()),
            turn_id: None,
            started_at: None,
            state: LightState::Working,
            updated_at: reset_at + chrono::Duration::seconds(1),
        }];

        assert_eq!(
            resolve_display_state(
                None,
                &[],
                &sessions,
                &ProviderResets::from([(Provider::Codex, reset_at)])
            ),
            DisplayState::WORKING
        );
    }

    #[test]
    fn orphaned_working_session_eventually_becomes_idle() {
        let sessions = [SessionSnapshot {
            path: PathBuf::from("a.jsonl"),
            session_id: Some("a".into()),
            turn_id: None,
            started_at: None,
            state: LightState::Working,
            updated_at: Utc::now()
                - chrono::Duration::from_std(WORKING_IDLE_AFTER).unwrap()
                - chrono::Duration::seconds(1),
        }];

        assert_eq!(
            resolve_display_state(None, &[], &sessions, &ProviderResets::new()),
            DisplayState::IDLE
        );
    }
}
