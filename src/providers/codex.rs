use anyhow::Result;
use serde::Deserialize;
use serde_json::Value;

use crate::status::LightState;

use super::{activity_id, ApprovalUpdate, HookAction, HookProvider, NormalizedActivity, Provider};

pub const CODEX: CodexProvider = CodexProvider;

pub const HOOK_EVENTS: &[&str] = &[
    "SessionStart",
    "UserPromptSubmit",
    "PreToolUse",
    "PostToolUse",
    "Stop",
    "Interrupt",
    "PermissionRequest",
    "SessionEnd",
];

pub struct CodexProvider;

#[derive(Debug, Deserialize)]
struct CodexHookPayload {
    #[serde(default)]
    hook_event_name: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    turn_id: Option<String>,
    cwd: Option<String>,
    tool_name: Option<String>,
    tool_input: Option<Value>,
}

impl CodexHookPayload {
    fn approval_key(&self) -> Option<String> {
        let name = self.tool_name.as_deref()?;
        let input = self.tool_input.as_ref()?;
        // Shell 和补丁事件的描述字段可能不同。用工具名和实际命令匹配，只保存输入摘要。
        let identity = if matches!(name, "Bash" | "apply_patch") {
            input.get("command").unwrap_or(input)
        } else {
            input
        };
        let encoded = serde_json::to_vec(&(name, identity)).ok()?;
        Some(format!("{:016x}", crate::activity::fnv1a64(&encoded)))
    }
}

impl HookProvider for CodexProvider {
    fn provider(&self) -> Provider {
        Provider::Codex
    }

    fn normalize(&self, payload: Value) -> Result<HookAction> {
        let payload: CodexHookPayload = serde_json::from_value(payload)?;
        let Some(event) = payload.hook_event_name.as_deref() else {
            return Ok(HookAction::Ignore {
                event: None,
                reason: "missing hook_event_name",
            });
        };
        let state = match event {
            "UserPromptSubmit" | "PreToolUse" | "PostToolUse" => LightState::Working,
            "PermissionRequest" => LightState::Waiting,
            "Stop" => LightState::Done,
            "Interrupt" | "SessionEnd" => LightState::Idle,
            "SessionStart" => {
                return Ok(HookAction::Ignore {
                    event: Some(event.into()),
                    reason: "opening a session does not start a turn",
                });
            }
            _ => {
                return Ok(HookAction::Ignore {
                    event: Some(event.into()),
                    reason: "unsupported Codex event",
                })
            }
        };
        let Some(activity_id) = activity_id(
            None,
            payload.session_id.as_deref(),
            None,
            payload.cwd.as_deref(),
        ) else {
            return Ok(HookAction::Ignore {
                event: Some(event.into()),
                reason: "missing session_id and cwd",
            });
        };

        let approval = match event {
            "PermissionRequest" => Some(ApprovalUpdate::Requested(payload.approval_key())),
            "PostToolUse" => Some(ApprovalUpdate::ToolCompleted(payload.approval_key())),
            _ => None,
        };
        // 提交时重建本轮状态。工具和停止事件只更新当前轮，避免迟到事件重亮灯。
        let starts_turn = event == "UserPromptSubmit";
        let preserve_waiting = event == "PreToolUse";
        let activity = NormalizedActivity {
            provider: self.provider(),
            activity_id,
            conversation_id: payload.session_id,
            generation_id: payload.turn_id.filter(|id| !id.trim().is_empty()),
            workspace_roots: payload.cwd.into_iter().collect(),
            state,
            event: event.into(),
        };
        Ok(if starts_turn {
            HookAction::Upsert(activity)
        } else {
            HookAction::UpdateActive {
                activity,
                preserve_waiting,
                approval,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_permission_request() {
        let action = CODEX
            .normalize(serde_json::json!({
                "hook_event_name": "PermissionRequest",
                "session_id": "s1",
                "cwd": "/tmp/project"
            }))
            .unwrap();
        let HookAction::UpdateActive { activity, .. } = action else {
            panic!("expected turn update");
        };
        assert_eq!(activity.provider, Provider::Codex);
        assert_eq!(activity.activity_id, "s1");
        assert_eq!(activity.state, LightState::Waiting);
    }

    #[test]
    fn post_tool_use_returns_to_working_after_approval() {
        let action = CODEX
            .normalize(serde_json::json!({
                "hook_event_name": "PostToolUse",
                "session_id": "s1",
                "cwd": "/tmp/project"
            }))
            .unwrap();
        let HookAction::UpdateActive { activity, .. } = action else {
            panic!("expected turn update");
        };
        assert_eq!(activity.state, LightState::Working);
    }
}
