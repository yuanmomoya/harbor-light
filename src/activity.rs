use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::paths::Paths;
use crate::providers::{ApprovalUpdate, HookAction, NormalizedActivity, Provider};
use crate::sessions::{is_active, SessionSnapshot, WORKING_IDLE_AFTER};
use crate::status::{apply_done_timeout, DisplayState, LightState, StatusSnapshot};

pub type ProviderResets = BTreeMap<Provider, DateTime<Utc>>;

/// One independently tracked agent conversation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActivitySnapshot {
    pub provider: Provider,
    pub activity_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation_id: Option<String>,
    /// 本轮尚未结清的审批。相同工具和参数可能被调用多次，因此保留重复项。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_approvals: Vec<Option<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workspace_roots: Vec<String>,
    pub state: LightState,
    pub updated_at: DateTime<Utc>,
    pub source: String,
    pub event: String,
}

impl From<NormalizedActivity> for ActivitySnapshot {
    fn from(activity: NormalizedActivity) -> Self {
        Self {
            provider: activity.provider,
            activity_id: activity.activity_id,
            conversation_id: activity.conversation_id,
            generation_id: activity.generation_id,
            pending_approvals: Vec::new(),
            workspace_roots: activity.workspace_roots,
            state: activity.state,
            updated_at: Utc::now(),
            source: "hook".into(),
            event: activity.event,
        }
    }
}

pub fn apply_hook_action(paths: &Paths, action: HookAction) -> Result<Option<ActivitySnapshot>> {
    match action {
        HookAction::Upsert(activity) => {
            let snapshot = ActivitySnapshot::from(activity);
            write_activity(paths, &snapshot)?;
            Ok(Some(snapshot))
        }
        HookAction::UpdateActive {
            activity,
            preserve_waiting,
            approval,
        } => update_active_turn(paths, activity, preserve_waiting, approval),
        HookAction::Touch {
            provider,
            activity_id,
            generation_id,
            workspace_roots,
            event,
        } => touch_activity(
            paths,
            provider,
            &activity_id,
            generation_id,
            workspace_roots,
            None,
            event,
        ),
        HookAction::SetExisting {
            provider,
            activity_id,
            generation_id,
            workspace_roots,
            state,
            event,
        } => touch_activity(
            paths,
            provider,
            &activity_id,
            generation_id,
            workspace_roots,
            Some(state),
            event,
        ),
        HookAction::RemoveConversation {
            provider,
            conversation_id,
            generation_id,
            ..
        } => {
            remove_conversation(paths, provider, &conversation_id, generation_id.as_deref())?;
            Ok(None)
        }
        HookAction::Ignore { .. } => Ok(None),
    }
}

pub fn write_activity(paths: &Paths, snapshot: &ActivitySnapshot) -> Result<()> {
    let _lock = lock_provider_activities(paths, snapshot.provider)?;
    let path = activity_path(paths, snapshot.provider, &snapshot.activity_id);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut merged = snapshot.clone();
    if let Some(existing) = read_activity(&path)? {
        if merged.conversation_id.is_none() {
            merged.conversation_id = existing.conversation_id;
        }
        // Codex 和 Claude Code 的提交事件开始新一轮，即使缺少轮次 ID，也要丢弃旧 ID。
        if merged.generation_id.is_none()
            && !matches!(merged.provider, Provider::ClaudeCode | Provider::Codex)
        {
            merged.generation_id = existing.generation_id;
        }
        if merged.workspace_roots.is_empty() {
            merged.workspace_roots = existing.workspace_roots;
        }
    }
    atomic_write_json(&path, &merged)
}

fn update_active_turn(
    paths: &Paths,
    activity: NormalizedActivity,
    preserve_waiting: bool,
    approval: Option<ApprovalUpdate>,
) -> Result<Option<ActivitySnapshot>> {
    let _lock = lock_provider_activities(paths, activity.provider)?;
    let path = activity_path(paths, activity.provider, &activity.activity_id);
    let mut snapshot = match read_activity(&path)? {
        Some(snapshot) if is_active(snapshot.state) => snapshot,
        // 提交 Hook 可能漏发，明确的审批请求仍可为尚无记录的会话亮红灯。
        None if matches!(approval, Some(ApprovalUpdate::Requested(_))) => {
            fs::create_dir_all(paths.provider_activities_dir(activity.provider))?;
            ActivitySnapshot::from(activity.clone())
        }
        _ => return Ok(None),
    };
    if different_generation(&snapshot, activity.generation_id.as_deref()) {
        return Ok(None);
    }
    if activity.generation_id.is_some() {
        snapshot.generation_id = activity.generation_id;
    }
    if !activity.workspace_roots.is_empty() {
        snapshot.workspace_roots = activity.workspace_roots;
    }
    match approval {
        Some(ApprovalUpdate::Requested(key)) => snapshot.pending_approvals.push(key),
        Some(ApprovalUpdate::ToolCompleted(key)) => {
            // 一次工具完成只结清一条匹配的审批，其他并行请求继续等待。
            if let Some(index) = snapshot
                .pending_approvals
                .iter()
                .position(|pending| *pending == key)
            {
                snapshot.pending_approvals.remove(index);
            }
        }
        None if !is_active(activity.state) => snapshot.pending_approvals.clear(),
        None => {}
    }
    if !snapshot.pending_approvals.is_empty() {
        snapshot.state = LightState::Waiting;
    } else if !preserve_waiting || snapshot.state != LightState::Waiting {
        snapshot.state = activity.state;
    }
    snapshot.event = activity.event;
    snapshot.updated_at = Utc::now();
    atomic_write_json(&path, &snapshot)?;
    Ok(Some(snapshot))
}

fn different_generation(snapshot: &ActivitySnapshot, incoming: Option<&str>) -> bool {
    snapshot
        .generation_id
        .as_deref()
        .zip(incoming)
        .is_some_and(|(current, incoming)| current != incoming)
}

// 同一工具的 Hook 可由多个进程并发触发，读改写需要串行，避免丢失待审批项。
fn lock_provider_activities(paths: &Paths, provider: Provider) -> Result<Option<fs::File>> {
    if provider == Provider::Cursor {
        return Ok(None);
    }
    let dir = paths.activities_dir();
    fs::create_dir_all(&dir)?;
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(format!("{provider}.lock")))?;
    file.lock()?;
    Ok(Some(file))
}

fn touch_activity(
    paths: &Paths,
    provider: Provider,
    activity_id: &str,
    generation_id: Option<String>,
    workspace_roots: Vec<String>,
    state: Option<LightState>,
    event: String,
) -> Result<Option<ActivitySnapshot>> {
    let path = activity_path(paths, provider, activity_id);
    let Some(mut snapshot) = read_activity(&path)? else {
        return Ok(None);
    };
    snapshot.updated_at = Utc::now();
    snapshot.event = event;
    if let Some(state) = state {
        snapshot.state = state;
    }
    if generation_id.is_some() {
        snapshot.generation_id = generation_id;
    }
    if !workspace_roots.is_empty() {
        snapshot.workspace_roots = workspace_roots;
    }
    atomic_write_json(&path, &snapshot)?;
    Ok(Some(snapshot))
}

pub fn read_activities(paths: &Paths) -> Result<Vec<ActivitySnapshot>> {
    let mut activities = Vec::new();
    for provider in Provider::ALL {
        let dir = paths.provider_activities_dir(provider);
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some("json") {
                continue;
            }
            if let Some(snapshot) = read_activity(&path)? {
                // Do not allow a misplaced or manually copied file to cross
                // provider cleanup boundaries.
                if snapshot.provider == provider {
                    activities.push(snapshot);
                }
            }
        }
    }
    Ok(activities)
}

pub fn read_display_activities(
    paths: &Paths,
    resets: &ProviderResets,
) -> Result<Vec<ActivitySnapshot>> {
    let mut activities = read_activities(paths)?;
    crate::antigravity_status::apply_approvals(paths, &mut activities, resets);
    Ok(activities)
}

fn read_activity(path: &Path) -> Result<Option<ActivitySnapshot>> {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("read {}", path.display())),
    };
    if raw.trim().is_empty() {
        return Ok(None);
    }
    let snapshot =
        serde_json::from_str(&raw).with_context(|| format!("parse {}", path.display()))?;
    Ok(Some(snapshot))
}

fn remove_conversation(
    paths: &Paths,
    provider: Provider,
    conversation_id: &str,
    generation_id: Option<&str>,
) -> Result<usize> {
    let _lock = lock_provider_activities(paths, provider)?;
    let dir = paths.provider_activities_dir(provider);
    let Ok(entries) = fs::read_dir(&dir) else {
        return Ok(0);
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|value| value.to_str()) != Some("json") {
            continue;
        }
        let Some(snapshot) = read_activity(&path)? else {
            continue;
        };
        if (snapshot.conversation_id.as_deref() == Some(conversation_id)
            || snapshot.activity_id == conversation_id)
            && !different_generation(&snapshot, generation_id)
        {
            fs::remove_file(&path).with_context(|| format!("remove {}", path.display()))?;
            removed += 1;
        }
    }
    Ok(removed)
}

pub fn remove_provider_activities(paths: &Paths, provider: Provider) -> Result<usize> {
    let dir = paths.provider_activities_dir(provider);
    if !dir.exists() {
        return Ok(0);
    }
    let _lock = lock_provider_activities(paths, provider)?;
    let Ok(entries) = fs::read_dir(&dir) else {
        return Ok(0);
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|value| value.to_str()) == Some("json") {
            fs::remove_file(&path).with_context(|| format!("remove {}", path.display()))?;
            removed += 1;
        }
    }
    Ok(removed)
}

pub fn clear_all_activities(paths: &Paths) -> Result<usize> {
    let mut removed = 0;
    for provider in Provider::ALL {
        removed += remove_provider_activities(paths, provider)?;
    }
    Ok(removed)
}

/// 将各工具的活动、Codex 旧状态文件和会话日志合并为最终灯态。
///
/// 先合并同一会话的记录，再计算灯态超时。绿灯熄灭后，完成记录仍能压住同一轮的旧黄灯。
pub fn resolve_display_state(
    legacy: Option<&StatusSnapshot>,
    activities: &[ActivitySnapshot],
    codex_sessions: &[SessionSnapshot],
    resets: &ProviderResets,
) -> DisplayState {
    let now = Utc::now();
    let mut rollouts = BTreeMap::<String, &SessionSnapshot>::new();
    for session in codex_sessions {
        let identity = session
            .session_id
            .clone()
            .unwrap_or_else(|| format!("rollout:{}", session.path.display()));
        rollouts
            .entry(identity)
            .and_modify(|selected| {
                if rollout_is_newer(session, selected) {
                    *selected = session;
                }
            })
            .or_insert(session);
    }

    let mut states = Vec::new();
    let mut observed_codex = std::collections::BTreeSet::new();
    for activity in activities {
        let mut state = (activity.state, activity.updated_at);
        if activity.provider == Provider::Codex {
            let id = activity
                .conversation_id
                .as_deref()
                .unwrap_or(&activity.activity_id);
            observed_codex.insert(id);
            state = reconcile_codex(
                state,
                activity.generation_id.as_deref(),
                rollouts.remove(id),
            );
        }
        states.push(effective_state(
            state.0,
            state.1,
            resets.get(&activity.provider).copied(),
            now,
        ));
    }

    let codex_reset = resets.get(&Provider::Codex).copied();
    // 已有活动记录的会话不再计算旧状态文件，避免同一会话同时贡献红灯和黄灯。
    if let Some(legacy) = legacy.filter(|snapshot| snapshot.age() < chrono::Duration::hours(2)) {
        let id = legacy.session_id.as_deref();
        if !id.is_some_and(|id| observed_codex.contains(id)) {
            let state = reconcile_codex(
                (legacy.state, legacy.updated_at),
                None,
                id.and_then(|id| rollouts.remove(id)),
            );
            states.push(effective_state(state.0, state.1, codex_reset, now));
        }
    }
    states.extend(
        rollouts
            .into_values()
            .map(|session| effective_state(session.state, session.updated_at, codex_reset, now)),
    );

    DisplayState::from_states(states)
}

fn rollout_is_newer(candidate: &SessionSnapshot, current: &SessionSnapshot) -> bool {
    // 同一轮的终止记录优先。比较不同轮次时先看开轮时间，避免旧轮迟到的日志胜出。
    if candidate.turn_id.is_some() && candidate.turn_id == current.turn_id {
        return (!is_active(candidate.state), candidate.updated_at)
            > (!is_active(current.state), current.updated_at);
    }
    let current_turn = current.started_at.unwrap_or(current.updated_at);
    let candidate_turn = candidate.started_at.unwrap_or(candidate.updated_at);
    (
        candidate_turn,
        candidate.updated_at,
        !is_active(candidate.state),
    ) > (current_turn, current.updated_at, !is_active(current.state))
}

fn reconcile_codex(
    hook: (LightState, DateTime<Utc>),
    hook_turn: Option<&str>,
    rollout: Option<&SessionSnapshot>,
) -> (LightState, DateTime<Utc>) {
    let Some(rollout) = rollout else { return hook };
    let matching_turn = hook_turn
        .zip(rollout.turn_id.as_deref())
        .map(|(hook, rollout)| hook == rollout);
    let (state, updated_at) = hook;
    let rollout_is_terminal = !is_active(rollout.state);

    // 同一轮的终止记录优先于迟到的工作或审批 Hook。不同轮次只在日志明确记录了较晚的开轮时接管。
    // 旧记录缺少轮次 ID 时按事件时间补判，普通进度不会覆盖 Hook 的等待审批状态。
    if (matching_turn == Some(true) && rollout_is_terminal && is_active(state))
        || (matching_turn != Some(true)
            && rollout.started_at.is_some_and(|start| start > updated_at))
        || (matching_turn != Some(false) && rollout_is_terminal && rollout.updated_at >= updated_at)
        || (matching_turn != Some(false)
            && state == LightState::Working
            && is_active(rollout.state)
            && rollout.updated_at > updated_at)
    {
        (rollout.state, rollout.updated_at)
    } else {
        hook
    }
}

fn effective_state(
    state: LightState,
    updated_at: DateTime<Utc>,
    reset_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> LightState {
    let active = is_active(state);
    if active && reset_at.is_some_and(|reset| updated_at <= reset) {
        return LightState::Idle;
    }

    let stale_after = chrono::Duration::from_std(WORKING_IDLE_AFTER).unwrap();
    if active && now - updated_at >= stale_after {
        return LightState::Idle;
    }

    apply_done_timeout(state, Some(updated_at))
}

fn activity_path(paths: &Paths, provider: Provider, activity_id: &str) -> PathBuf {
    let hash = fnv1a64(activity_id.as_bytes());
    paths
        .provider_activities_dir(provider)
        .join(format!("{hash:016x}.json"))
}

pub(crate) fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf29ce484222325_u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn atomic_write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let unique = format!(
        "tmp-{}-{}",
        std::process::id(),
        Utc::now().timestamp_nanos_opt().unwrap_or_default()
    );
    let tmp = path.with_extension(unique);
    let body = serde_json::to_vec_pretty(value)?;
    {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(&body)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
    }
    fs::rename(&tmp, path).with_context(|| format!("rename onto {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn paths_in_tmp() -> (tempfile::TempDir, Paths) {
        let dir = tempdir().unwrap();
        let paths = Paths {
            home: dir.path().to_path_buf(),
            codex_home: None,
            claude_home: None,
        };
        (dir, paths)
    }

    fn activity(provider: Provider, id: &str, state: LightState) -> ActivitySnapshot {
        ActivitySnapshot {
            provider,
            activity_id: id.into(),
            conversation_id: Some(id.into()),
            generation_id: None,
            pending_approvals: Vec::new(),
            workspace_roots: vec![format!("/{id}")],
            state,
            updated_at: Utc::now(),
            source: "hook".into(),
            event: "test".into(),
        }
    }

    #[test]
    fn stores_each_provider_and_conversation_separately() {
        let (_dir, paths) = paths_in_tmp();
        write_activity(
            &paths,
            &activity(Provider::Codex, "codex-a", LightState::Working),
        )
        .unwrap();
        write_activity(
            &paths,
            &activity(Provider::Cursor, "cursor-a", LightState::Done),
        )
        .unwrap();
        write_activity(
            &paths,
            &activity(Provider::Cursor, "cursor-b", LightState::Waiting),
        )
        .unwrap();

        let loaded = read_activities(&paths).unwrap();
        assert_eq!(loaded.len(), 3);
        assert_eq!(
            resolve_display_state(None, &loaded, &[], &ProviderResets::new()),
            DisplayState::WAITING_AND_WORKING
        );
    }

    #[test]
    fn completing_one_conversation_does_not_hide_another_worker() {
        let activities = [
            activity(Provider::Codex, "codex-a", LightState::Working),
            activity(Provider::Cursor, "cursor-a", LightState::Done),
        ];
        assert_eq!(
            resolve_display_state(None, &activities, &[], &ProviderResets::new()),
            DisplayState::WORKING
        );
    }

    #[test]
    fn terminal_event_preserves_existing_workspace_metadata() {
        let (_dir, paths) = paths_in_tmp();
        let initial = activity(Provider::Cursor, "cursor-a", LightState::Working);
        write_activity(&paths, &initial).unwrap();

        let mut done = activity(Provider::Cursor, "cursor-a", LightState::Done);
        done.workspace_roots.clear();
        done.generation_id = None;
        write_activity(&paths, &done).unwrap();

        let loaded = read_activities(&paths).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].workspace_roots, vec!["/cursor-a"]);
        assert_eq!(loaded[0].state, LightState::Done);
    }

    #[test]
    fn provider_reset_only_clears_that_provider() {
        let mut codex = activity(Provider::Codex, "codex-a", LightState::Working);
        let mut cursor = activity(Provider::Cursor, "cursor-a", LightState::Working);
        let reset = Utc::now();
        codex.updated_at = reset - chrono::Duration::seconds(1);
        cursor.updated_at = reset + chrono::Duration::seconds(1);
        let mut resets = ProviderResets::new();
        resets.insert(Provider::Codex, reset);

        assert_eq!(
            resolve_display_state(None, &[codex, cursor], &[], &resets),
            DisplayState::WORKING
        );
    }

    #[test]
    fn waiting_and_working_conversations_light_both_lamps() {
        let activities = [
            activity(Provider::Codex, "codex-waiting", LightState::Waiting),
            activity(Provider::Cursor, "cursor-working", LightState::Working),
        ];
        assert_eq!(
            resolve_display_state(None, &activities, &[], &ProviderResets::new()),
            DisplayState::WAITING_AND_WORKING
        );
    }

    #[test]
    fn same_codex_conversation_does_not_manufacture_yellow_fallback() {
        let waiting = activity(Provider::Codex, "same", LightState::Waiting);
        let sessions = [SessionSnapshot {
            path: PathBuf::from("rollout-same.jsonl"),
            session_id: Some("same".into()),
            turn_id: None,
            started_at: None,
            state: LightState::Working,
            updated_at: Utc::now(),
        }];
        assert_eq!(
            resolve_display_state(None, &[waiting], &sessions, &ProviderResets::new()),
            DisplayState::WAITING
        );
    }

    #[test]
    fn codex_rapid_cancel_clears_hook_and_legacy_working_state() {
        let (_dir, paths) = paths_in_tmp();
        let now = Utc::now();
        let mut working = activity(Provider::Codex, "same", LightState::Working);
        working.event = "UserPromptSubmit".into();
        working.updated_at = now - chrono::Duration::seconds(2);
        let legacy = StatusSnapshot {
            state: working.state,
            updated_at: working.updated_at,
            source: "hook".into(),
            event: Some(working.event.clone()),
            session_id: working.conversation_id.clone(),
        };
        let rollout = paths.home.join("rollout-same.jsonl");
        let trace = [
            serde_json::json!({"type":"session_meta","payload":{"id":"same"}}),
            serde_json::json!({
                "timestamp": working.updated_at, "type":"event_msg",
                "payload":{"type":"task_started","turn_id":"turn-a"}
            }),
            serde_json::json!({
                "timestamp": now, "type":"event_msg",
                "payload":{"type":"turn_aborted","turn_id":"turn-a","reason":"interrupted"}
            }),
        ];
        fs::write(rollout, trace.map(|line| line.to_string()).join("\n")).unwrap();
        let sessions =
            [crate::sessions::parse_rollout(&paths.home.join("rollout-same.jsonl")).unwrap()];
        assert_eq!(
            resolve_display_state(Some(&legacy), &[working], &sessions, &ProviderResets::new()),
            DisplayState::IDLE
        );
    }

    #[test]
    fn codex_expired_completion_masks_stale_rollout_but_not_a_new_turn() {
        let now = Utc::now();
        let mut done = activity(Provider::Codex, "same", LightState::Done);
        done.generation_id = Some("old".into());
        done.updated_at = now - chrono::Duration::seconds(6);
        let stale = SessionSnapshot {
            path: PathBuf::from("rollout-old.jsonl"),
            session_id: Some("same".into()),
            turn_id: done.generation_id.clone(),
            started_at: Some(now - chrono::Duration::seconds(12)),
            state: LightState::Working,
            updated_at: now - chrono::Duration::seconds(4),
        };
        assert_eq!(
            resolve_display_state(
                None,
                std::slice::from_ref(&done),
                std::slice::from_ref(&stale),
                &ProviderResets::new(),
            ),
            DisplayState::IDLE
        );
        let newer = SessionSnapshot {
            path: PathBuf::from("rollout-new.jsonl"),
            turn_id: Some("new".into()),
            started_at: Some(now - chrono::Duration::seconds(2)),
            updated_at: now,
            ..stale.clone()
        };
        assert_eq!(
            resolve_display_state(None, &[done], &[newer, stale], &ProviderResets::new()),
            DisplayState::WORKING
        );
    }

    #[test]
    fn older_rollout_for_same_turn_cannot_outvote_cancel_or_other_providers() {
        let now = Utc::now();
        let base = SessionSnapshot {
            path: PathBuf::from("rollout-original.jsonl"),
            session_id: Some("same".into()),
            turn_id: Some("turn-a".into()),
            started_at: Some(now - chrono::Duration::seconds(8)),
            state: LightState::Idle,
            updated_at: now - chrono::Duration::seconds(4),
        };
        let duplicate = SessionSnapshot {
            path: PathBuf::from("rollout-copy.jsonl"),
            state: LightState::Working,
            updated_at: now,
            ..base.clone()
        };
        let mut late_hook = activity(Provider::Codex, "same", LightState::Waiting);
        late_hook.generation_id = base.turn_id.clone();
        let cursor = activity(Provider::Cursor, "same", LightState::Waiting);
        assert_eq!(
            resolve_display_state(
                None,
                &[late_hook, cursor],
                &[base, duplicate],
                &ProviderResets::new(),
            ),
            DisplayState::WAITING
        );
    }

    #[test]
    fn active_conversations_hide_completed_lamp() {
        let activities = [
            activity(Provider::Codex, "done", LightState::Done),
            activity(Provider::Cursor, "working", LightState::Working),
        ];
        assert_eq!(
            resolve_display_state(None, &activities, &[], &ProviderResets::new()),
            DisplayState::WORKING
        );
    }

    #[test]
    fn remove_conversation_is_scoped_to_provider() {
        let (_dir, paths) = paths_in_tmp();
        write_activity(
            &paths,
            &activity(Provider::Codex, "same", LightState::Working),
        )
        .unwrap();
        write_activity(
            &paths,
            &activity(Provider::Cursor, "same", LightState::Working),
        )
        .unwrap();

        assert_eq!(
            remove_conversation(&paths, Provider::Cursor, "same", None).unwrap(),
            1
        );
        let loaded = read_activities(&paths).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].provider, Provider::Codex);
    }

    #[test]
    fn touch_does_not_manufacture_activity() {
        let (_dir, paths) = paths_in_tmp();
        let touched = touch_activity(
            &paths,
            Provider::Cursor,
            "missing",
            None,
            vec![],
            None,
            "preToolUse".into(),
        )
        .unwrap();
        assert!(touched.is_none());
        assert!(read_activities(&paths).unwrap().is_empty());
    }
}
