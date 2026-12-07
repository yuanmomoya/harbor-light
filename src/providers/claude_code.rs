use anyhow::Result;
use serde::Deserialize;
use serde_json::Value;

use crate::status::LightState;

use super::{HookAction, HookProvider, NormalizedActivity, Provider};

pub const CLAUDE_CODE: ClaudeCodeProvider = ClaudeCodeProvider;

pub const HOOK_EVENTS: &[&str] = &[
    "UserPromptSubmit",
    "PreToolUse",
    "PermissionRequest",
    "Notification",
    "PostToolUse",
    "PostToolUseFailure",
    "PostToolBatch",
    "Stop",
    "StopFailure",
    "SessionEnd",
];

pub fn is_local_desktop(entrypoint: Option<&str>, remote: Option<&str>) -> bool {
    matches!(entrypoint, Some("claude-desktop" | "claude-desktop-3p"))
        && !matches!(remote, Some("1" | "true"))
}

pub struct ClaudeCodeProvider;

#[derive(Deserialize)]
struct ClaudeHookPayload {
    hook_event_name: String,
    session_id: String,
    prompt_id: Option<String>,
    cwd: Option<String>,
    notification_type: Option<String>,
    #[serde(default)]
    is_interrupt: bool,
    tool_response: Option<Value>,
}

impl HookProvider for ClaudeCodeProvider {
    fn provider(&self) -> Provider {
        Provider::ClaudeCode
    }

    fn normalize(&self, payload: Value) -> Result<HookAction> {
        let payload: ClaudeHookPayload = serde_json::from_value(payload)?;
        let event = payload.hook_event_name;
        let session_id = payload.session_id;
        let generation_id = payload.prompt_id.filter(|id| !id.trim().is_empty());
        if session_id.trim().is_empty() {
            return Ok(HookAction::Ignore {
                event: Some(event),
                reason: "empty Claude Code session_id",
            });
        }

        let state = match event.as_str() {
            "SessionEnd" => {
                return Ok(HookAction::RemoveConversation {
                    provider: self.provider(),
                    conversation_id: session_id,
                    generation_id,
                    event,
                });
            }
            "PostToolUseFailure" if payload.is_interrupt => LightState::Idle,
            "PostToolUse"
                if payload
                    .tool_response
                    .as_ref()
                    .and_then(|response| response.get("interrupted"))
                    .and_then(Value::as_bool)
                    == Some(true) =>
            {
                LightState::Idle
            }
            "UserPromptSubmit" | "PreToolUse" | "PostToolUse" | "PostToolUseFailure"
            | "PostToolBatch" => LightState::Working,
            "PermissionRequest" => LightState::Waiting,
            "StopFailure" => LightState::Idle,
            "Notification" if payload.notification_type.as_deref() == Some("permission_prompt") => {
                LightState::Waiting
            }
            "Stop" => LightState::Done,
            _ => {
                return Ok(HookAction::Ignore {
                    event: Some(event),
                    reason: "unsupported Claude Code event",
                });
            }
        };

        let starts_turn = event == "UserPromptSubmit";
        // Claude can still be waiting on another tool in this batch.
        let preserve_waiting = matches!(
            event.as_str(),
            "PreToolUse" | "PostToolUse" | "PostToolUseFailure"
        ) && state == LightState::Working;
        let activity = NormalizedActivity {
            provider: self.provider(),
            activity_id: session_id.clone(),
            conversation_id: Some(session_id),
            generation_id,
            workspace_roots: payload
                .cwd
                .filter(|cwd| !cwd.is_empty())
                .into_iter()
                .collect(),
            state,
            event,
        };
        Ok(if starts_turn {
            HookAction::Upsert(activity)
        } else {
            HookAction::UpdateActive {
                activity,
                preserve_waiting,
                approval: None,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_local_code_tab_entrypoints_are_accepted() {
        assert!(is_local_desktop(Some("claude-desktop"), None));
        assert!(is_local_desktop(Some("claude-desktop-3p"), Some("0")));
        for entrypoint in [
            None,
            Some("cli"),
            Some("local-agent"),
            Some("remote_desktop"),
        ] {
            assert!(!is_local_desktop(entrypoint, None));
        }
        assert!(!is_local_desktop(Some("claude-desktop"), Some("true")));
    }
}
