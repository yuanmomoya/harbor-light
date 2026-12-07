use std::io::{Read, Write};

use anyhow::Result;

use crate::activity::apply_hook_action;
use crate::paths::{append_log, Paths};
use crate::providers::{
    adapter, antigravity_hook_response, is_local_claude_desktop, HookAction, Provider,
};
use crate::status::{write_current, StatusSnapshot};

/// Read one provider hook payload from `stdin` and update its independent
/// activity file.
///
/// Monitoring failures are logged. Antigravity receives a neutral JSON reply.
pub fn run(paths: &Paths, provider: Provider, stdin: impl Read) -> Result<()> {
    let from_claude_desktop = provider != Provider::ClaudeCode
        || is_local_claude_desktop(
            std::env::var("CLAUDE_CODE_ENTRYPOINT").ok().as_deref(),
            std::env::var("CLAUDE_CODE_REMOTE").ok().as_deref(),
        );
    handle_hook(
        paths,
        provider,
        stdin,
        std::io::stdout().lock(),
        from_claude_desktop,
    );
    Ok(())
}

fn handle_hook(
    paths: &Paths,
    provider: Provider,
    mut stdin: impl Read,
    mut stdout: impl Write,
    from_claude_desktop: bool,
) {
    let mut raw = String::new();
    if let Err(err) = stdin.read_to_string(&mut raw) {
        append_log(paths, &format!("{provider} hook stdin read failed: {err}"));
        if provider == Provider::Antigravity {
            let _ = stdout.write_all(antigravity_hook_response(None));
        }
        return;
    }
    if provider == Provider::ClaudeCode && !from_claude_desktop {
        return;
    }

    // Cursor on Windows may prefix hook stdin with a UTF-8 BOM. Rust's
    // `str::trim` does not remove U+FEFF, so strip it explicitly before
    // handing the payload to serde_json.
    let trimmed = raw.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        append_log(paths, &format!("{provider} hook received empty stdin"));
    }

    let parsed = serde_json::from_str::<serde_json::Value>(trimmed);
    if provider == Provider::Antigravity {
        let _ = stdout.write_all(antigravity_hook_response(parsed.as_ref().ok()));
        let _ = stdout.flush();
    }
    if trimmed.is_empty() {
        return;
    }

    let payload = match parsed {
        Ok(payload) => payload,
        Err(err) => match matches!(provider, Provider::Codex | Provider::Cursor)
            .then(|| salvage_hook_payload(trimmed))
            .flatten()
        {
            Some(payload) => {
                append_log(
                    paths,
                    &format!("{provider} hook salvaged truncated json after parse error: {err}"),
                );
                payload
            }
            None => {
                append_log(paths, &format!("{provider} hook json parse failed: {err}"));
                return;
            }
        },
    };

    let action = match adapter(provider).normalize(payload) {
        Ok(action) => action,
        Err(err) => {
            append_log(
                paths,
                &format!("{provider} hook normalization failed: {err}"),
            );
            return;
        }
    };

    if let HookAction::Ignore { event, reason } = &action {
        append_log(
            paths,
            &format!("{provider} hook ignored event={event:?} reason={reason}"),
        );
        return;
    }

    let action_summary = format!("{action:?}");
    match apply_hook_action(paths, action) {
        Ok(snapshot) => {
            // Keep the old Codex status file working for existing scripts and
            // installations while the UI uses the multi-activity store.
            if provider == Provider::Codex {
                if let Some(activity) = snapshot.as_ref() {
                    let legacy = StatusSnapshot::new(
                        activity.state,
                        "hook",
                        Some(activity.event.clone()),
                        activity.conversation_id.clone(),
                    );
                    if let Err(err) = write_current(paths, &legacy) {
                        append_log(paths, &format!("Codex legacy status write failed: {err}"));
                    }
                }
            }
            append_log(paths, &format!("{provider} hook applied {action_summary}"));
        }
        Err(err) => append_log(
            paths,
            &format!("{provider} hook activity write failed: {err}"),
        ),
    }
}

fn salvage_hook_payload(raw: &str) -> Option<serde_json::Value> {
    let hook_event_name = extract_json_string(raw, "hook_event_name")?;
    let mut payload = serde_json::json!({ "hook_event_name": hook_event_name });
    for key in [
        "conversation_id",
        "session_id",
        "turn_id",
        "generation_id",
        "status",
        "cwd",
        "permission",
    ] {
        if let Some(value) = extract_json_string(raw, key) {
            payload[key] = serde_json::Value::String(value);
        }
    }
    if let Some(value) = extract_json_bool(raw, "approval_required")
        .or_else(|| extract_json_bool(raw, "approvalRequired"))
        .or_else(|| extract_json_bool(raw, "requiresApproval"))
    {
        payload["approval_required"] = serde_json::Value::Bool(value);
    }
    Some(payload)
}

fn extract_json_string(raw: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let mut search = raw;
    while let Some(idx) = search.find(&needle) {
        let after = search[idx + needle.len()..].trim_start();
        if let Some(after) = after.strip_prefix(':') {
            if let Some(value) = parse_json_string(after.trim_start()) {
                return Some(value);
            }
        }
        search = &search[idx + needle.len()..];
    }
    None
}

fn extract_json_bool(raw: &str, key: &str) -> Option<bool> {
    let needle = format!("\"{key}\"");
    let idx = raw.find(&needle)?;
    let after = raw[idx + needle.len()..].trim_start().strip_prefix(':')?;
    let after = after.trim_start();
    if after.starts_with("true") {
        Some(true)
    } else if after.starts_with("false") {
        Some(false)
    } else {
        None
    }
}

fn parse_json_string(input: &str) -> Option<String> {
    let mut chars = input.strip_prefix('"')?.chars();
    let mut out = String::new();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                'u' => {
                    let mut hex = String::new();
                    for _ in 0..4 {
                        hex.push(chars.next()?);
                    }
                    let code = u32::from_str_radix(&hex, 16).ok()?;
                    out.push(char::from_u32(code)?);
                }
                other => out.push(other),
            },
            ch if ch.is_control() => return None,
            ch => out.push(ch),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use tempfile::tempdir;

    use super::*;
    use crate::activity::{read_activities, resolve_display_state, ProviderResets};
    use crate::status::{read_current, DisplayState, LightState};

    fn paths_in_tmp() -> (tempfile::TempDir, Paths) {
        let dir = tempdir().unwrap();
        let paths = Paths {
            home: dir.path().to_path_buf(),
            codex_home: None,
            claude_home: None,
        };
        (dir, paths)
    }

    #[test]
    fn codex_hook_writes_activity_and_legacy_status() {
        let (_dir, paths) = paths_in_tmp();
        run(
            &paths,
            Provider::Codex,
            Cursor::new(
                r#"{"hook_event_name":"PermissionRequest","session_id":"s1","cwd":"/tmp"}"#,
            ),
        )
        .unwrap();

        let activities = read_activities(&paths).unwrap();
        assert_eq!(activities.len(), 1);
        assert_eq!(activities[0].provider, Provider::Codex);
        assert_eq!(activities[0].state, LightState::Waiting);
        let legacy = read_current(&paths).unwrap().unwrap();
        assert_eq!(legacy.state, LightState::Waiting);
    }

    #[test]
    fn codex_keeps_waiting_for_the_requested_tools_and_ignores_late_hooks() {
        let (_dir, paths) = paths_in_tmp();
        let send = |event, turn, command, description| {
            let payload = serde_json::json!({
                "hook_event_name": event,
                "session_id": "session",
                "turn_id": turn,
                "tool_name": "Bash",
                "tool_input": {"command": command, "description": description}
            });
            run(&paths, Provider::Codex, Cursor::new(payload.to_string())).unwrap();
        };
        let state = || {
            read_activities(&paths)
                .unwrap()
                .first()
                .map(|activity| activity.state)
        };
        send("SessionStart", "first", "", "");
        assert_eq!(state(), None);
        send("UserPromptSubmit", "first", "", "");
        send("PermissionRequest", "first", "first tool", "reason");
        send("PermissionRequest", "first", "second tool", "reason");
        send("PreToolUse", "first", "other tool", "");
        send("PostToolUse", "first", "other tool", "");
        assert_eq!(state(), Some(LightState::Waiting));
        send("PostToolUse", "first", "first tool", "");
        assert_eq!(state(), Some(LightState::Waiting));
        send("PostToolUse", "first", "second tool", "");
        assert_eq!(state(), Some(LightState::Working));
        send("Interrupt", "first", "", "");
        send("PostToolUse", "first", "second tool", "");
        assert_eq!(state(), Some(LightState::Idle));
        send("UserPromptSubmit", "second", "", "");
        send("Interrupt", "first", "", "");
        assert_eq!(state(), Some(LightState::Working));
        send("Stop", "second", "", "");
        assert_eq!(state(), Some(LightState::Done));
    }

    #[test]
    fn cursor_conversations_do_not_overwrite_each_other_or_legacy_status() {
        let (_dir, paths) = paths_in_tmp();
        for id in ["chat-a", "chat-b"] {
            run(
                &paths,
                Provider::Cursor,
                Cursor::new(format!(
                    r#"{{"hook_event_name":"beforeSubmitPrompt","conversation_id":"{id}","generation_id":"turn-1"}}"#
                )),
            )
            .unwrap();
        }

        let activities = read_activities(&paths).unwrap();
        assert_eq!(activities.len(), 2);
        assert!(activities
            .iter()
            .all(|activity| activity.provider == Provider::Cursor));
        assert!(read_current(&paths).unwrap().is_none());
    }

    #[test]
    fn cursor_hook_accepts_utf8_bom() {
        let (_dir, paths) = paths_in_tmp();
        run(
            &paths,
            Provider::Cursor,
            Cursor::new(
                "\u{feff}{\"hook_event_name\":\"beforeSubmitPrompt\",\"conversation_id\":\"bom-chat\"}",
            ),
        )
        .unwrap();

        let activities = read_activities(&paths).unwrap();
        assert_eq!(activities.len(), 1);
        assert_eq!(activities[0].provider, Provider::Cursor);
        assert_eq!(activities[0].activity_id, "bom-chat");
        assert_eq!(activities[0].state, LightState::Working);
    }

    #[test]
    fn cursor_abort_finishes_only_its_conversation() {
        let (_dir, paths) = paths_in_tmp();
        for id in ["chat-a", "chat-b"] {
            run(
                &paths,
                Provider::Cursor,
                Cursor::new(format!(
                    r#"{{"hook_event_name":"beforeSubmitPrompt","conversation_id":"{id}"}}"#
                )),
            )
            .unwrap();
        }
        run(
            &paths,
            Provider::Cursor,
            Cursor::new(
                r#"{"hook_event_name":"stop","conversation_id":"chat-a","status":"aborted"}"#,
            ),
        )
        .unwrap();

        let activities = read_activities(&paths).unwrap();
        assert_eq!(activities.len(), 2);
        let chat_a = activities
            .iter()
            .find(|activity| activity.activity_id == "chat-a")
            .unwrap();
        assert_eq!(chat_a.state, LightState::Done);
        assert_eq!(
            activities
                .iter()
                .find(|activity| activity.activity_id == "chat-b")
                .unwrap()
                .state,
            LightState::Working
        );
    }

    #[test]
    fn cursor_approval_and_other_worker_display_both_lamps() {
        let (_dir, paths) = paths_in_tmp();
        for id in ["waiting-chat", "working-chat"] {
            run(
                &paths,
                Provider::Cursor,
                Cursor::new(format!(
                    r#"{{"hook_event_name":"beforeSubmitPrompt","conversation_id":"{id}"}}"#
                )),
            )
            .unwrap();
        }
        run(
            &paths,
            Provider::Cursor,
            Cursor::new(
                r#"{"hook_event_name":"preToolUse","conversation_id":"waiting-chat","approval_required":true}"#,
            ),
        )
        .unwrap();

        let activities = read_activities(&paths).unwrap();
        assert_eq!(
            resolve_display_state(None, &activities, &[], &ProviderResets::new()),
            DisplayState::WAITING_AND_WORKING
        );
    }

    #[test]
    fn malformed_and_unknown_payloads_do_not_fail() {
        let (_dir, paths) = paths_in_tmp();
        run(&paths, Provider::Cursor, Cursor::new("")).unwrap();
        run(&paths, Provider::Cursor, Cursor::new("not-json")).unwrap();
        run(
            &paths,
            Provider::Cursor,
            Cursor::new(r#"{"hook_event_name":"workspaceOpen"}"#),
        )
        .unwrap();
        assert!(read_activities(&paths).unwrap().is_empty());
    }

    #[test]
    fn claude_desktop_turn_tracks_approval_and_ignores_late_events() {
        let (_dir, paths) = paths_in_tmp();
        let state = || {
            read_activities(&paths)
                .unwrap()
                .first()
                .map(|activity| activity.state)
        };
        let send = |event, prompt, notification, from_desktop| {
            let payload = serde_json::json!({
                "hook_event_name": event,
                "session_id": "claude-test",
                "prompt_id": prompt,
                "notification_type": notification,
            });
            let mut stdout = Vec::new();
            handle_hook(
                &paths,
                Provider::ClaudeCode,
                Cursor::new(payload.to_string()),
                &mut stdout,
                from_desktop,
            );
            assert!(stdout.is_empty());
        };

        send("UserPromptSubmit", "first", "", false);
        assert_eq!(state(), None);
        send("UserPromptSubmit", "first", "", true);
        assert_eq!(state(), Some(LightState::Working));
        send("PermissionRequest", "first", "", true);
        assert_eq!(state(), Some(LightState::Waiting));
        send("PostToolUseFailure", "first", "", true);
        send("PostToolUse", "first", "", true);
        send("PreToolUse", "first", "", true);
        assert_eq!(state(), Some(LightState::Waiting));
        send("PostToolBatch", "first", "", true);
        assert_eq!(state(), Some(LightState::Working));
        send("Notification", "first", "idle_prompt", true);
        assert_eq!(state(), Some(LightState::Working));
        send("Notification", "first", "permission_prompt", true);
        assert_eq!(state(), Some(LightState::Waiting));
        send("UserPromptSubmit", "second", "", true);
        send("Stop", "first", "", true);
        send("SessionEnd", "first", "", true);
        send("PostToolBatch", "first", "", true);
        send("Notification", "first", "permission_prompt", true);
        assert_eq!(state(), Some(LightState::Working));
        send("Stop", "second", "", true);
        send("PostToolUse", "second", "", true);
        assert_eq!(state(), Some(LightState::Done));
        send("SessionEnd", "second", "", true);
        send("PermissionRequest", "second", "", true);
        assert_eq!(state(), None);

        send("UserPromptSubmit", "third", "", true);
        send("StopFailure", "third", "", true);
        assert_eq!(state(), Some(LightState::Idle));
        send("UserPromptSubmit", "fourth", "", true);
        handle_hook(
            &paths,
            Provider::ClaudeCode,
            Cursor::new(
                r#"{"hook_event_name":"PostToolUseFailure","session_id":"claude-test","prompt_id":"fourth","is_interrupt":true}"#,
            ),
            Vec::new(),
            true,
        );
        assert_eq!(state(), Some(LightState::Idle));
    }

    #[test]
    fn antigravity_preserves_vendor_decisions_and_tracks_turn_lifecycle() {
        let (_dir, paths) = paths_in_tmp();
        let state = || {
            read_activities(&paths)
                .unwrap()
                .first()
                .map(|activity| activity.state)
        };
        let send = |event, fully_idle, reason, surface| {
            let payload = serde_json::json!({
                "hookEventName": event,
                "conversationId": "agy-test",
                "transcriptPath": format!(
                    "C:\\Users\\Demo\\.gemini\\{surface}\\brain\\agy-test\\.system_generated\\logs\\transcript_full.jsonl"
                ),
                "fullyIdle": fully_idle,
                "terminationReason": reason
            });
            let mut stdout = Vec::new();
            handle_hook(
                &paths,
                Provider::Antigravity,
                Cursor::new(payload.to_string()),
                &mut stdout,
                true,
            );
            serde_json::from_slice::<serde_json::Value>(&stdout).unwrap()
        };

        send("PreInvocation", None, "", "antigravity-cli");
        assert_eq!(state(), None);
        send("PreInvocation", None, "", "antigravity");
        assert_eq!(state(), Some(LightState::Working));
        assert_eq!(
            send("PreToolUse", None, "", "antigravity")["decision"],
            "allow"
        );
        assert_eq!(
            send("Stop", Some(false), "NO_TOOL_CALL", "antigravity")["decision"],
            "stop"
        );
        assert_eq!(state(), Some(LightState::Working));
        send("Stop", Some(true), "NO_TOOL_CALL", "antigravity");
        send("PostToolUse", None, "", "antigravity");
        assert_eq!(state(), Some(LightState::Done));
        send("PreInvocation", None, "", "antigravity");
        send("Stop", Some(true), "ERROR", "antigravity");
        assert_eq!(state(), Some(LightState::Idle));
        send("PreInvocation", None, "", "antigravity");
        send("Stop", Some(false), "USER_CANCELED", "antigravity");
        assert_eq!(state(), None);
    }

    #[test]
    fn cursor_late_thought_does_not_revive_stopped_conversation() {
        let (_dir, paths) = paths_in_tmp();
        run(
            &paths,
            Provider::Cursor,
            Cursor::new(r#"{"hook_event_name":"beforeSubmitPrompt","conversation_id":"chat-a"}"#),
        )
        .unwrap();
        run(
            &paths,
            Provider::Cursor,
            Cursor::new(
                r#"{"hook_event_name":"stop","conversation_id":"chat-a","status":"completed"}"#,
            ),
        )
        .unwrap();
        run(
            &paths,
            Provider::Cursor,
            Cursor::new(
                r#"{"hook_event_name":"afterAgentThought","conversation_id":"chat-a","text":"late"}"#,
            ),
        )
        .unwrap();

        let activities = read_activities(&paths).unwrap();
        assert_eq!(activities.len(), 1);
        assert_eq!(activities[0].state, LightState::Done);
        assert_eq!(
            resolve_display_state(None, &activities, &[], &ProviderResets::new()),
            DisplayState::DONE
        );
    }

    #[test]
    fn cursor_late_thought_does_not_recreate_after_session_end() {
        let (_dir, paths) = paths_in_tmp();
        run(
            &paths,
            Provider::Cursor,
            Cursor::new(r#"{"hook_event_name":"beforeSubmitPrompt","conversation_id":"chat-a"}"#),
        )
        .unwrap();
        run(
            &paths,
            Provider::Cursor,
            Cursor::new(r#"{"hook_event_name":"sessionEnd","conversation_id":"chat-a"}"#),
        )
        .unwrap();
        run(
            &paths,
            Provider::Cursor,
            Cursor::new(r#"{"hook_event_name":"afterAgentThought","conversation_id":"chat-a"}"#),
        )
        .unwrap();
        assert!(read_activities(&paths).unwrap().is_empty());
    }

    #[test]
    fn cursor_shell_completion_does_not_create_activity() {
        let (_dir, paths) = paths_in_tmp();
        run(
            &paths,
            Provider::Cursor,
            Cursor::new(
                r#"{"hook_event_name":"afterShellExecution","conversation_id":"chat-a","exit_code":0}"#,
            ),
        )
        .unwrap();
        assert!(read_activities(&paths).unwrap().is_empty());
    }

    #[test]
    fn cursor_shell_completion_returns_waiting_conversation_to_working() {
        let (_dir, paths) = paths_in_tmp();
        run(
            &paths,
            Provider::Cursor,
            Cursor::new(r#"{"hook_event_name":"beforeSubmitPrompt","conversation_id":"chat-a"}"#),
        )
        .unwrap();
        run(
            &paths,
            Provider::Cursor,
            Cursor::new(
                r#"{"hook_event_name":"preToolUse","conversation_id":"chat-a","approval_required":true}"#,
            ),
        )
        .unwrap();
        run(
            &paths,
            Provider::Cursor,
            Cursor::new(
                r#"{"hook_event_name":"afterShellExecution","conversation_id":"chat-a","exit_code":0}"#,
            ),
        )
        .unwrap();

        let activities = read_activities(&paths).unwrap();
        assert_eq!(activities.len(), 1);
        assert_eq!(activities[0].state, LightState::Working);
    }

    #[test]
    fn salvages_truncated_cursor_thought_payload() {
        let (_dir, paths) = paths_in_tmp();
        run(
            &paths,
            Provider::Cursor,
            Cursor::new(r#"{"hook_event_name":"beforeSubmitPrompt","conversation_id":"chat-a"}"#),
        )
        .unwrap();
        run(
            &paths,
            Provider::Cursor,
            Cursor::new(
                r#"{"conversation_id":"chat-a","hook_event_name":"afterAgentThought","text":"unterminated"#,
            ),
        )
        .unwrap();

        let activities = read_activities(&paths).unwrap();
        assert_eq!(activities.len(), 1);
        assert_eq!(activities[0].state, LightState::Working);
        assert_eq!(activities[0].event, "afterAgentThought");
    }
}
