use anyhow::Result;
use serde::Deserialize;
use serde_json::Value;

use crate::status::LightState;

use super::{HookAction, HookProvider, NormalizedActivity, Provider};

pub const ANTIGRAVITY: AntigravityProvider = AntigravityProvider;

pub const HOOK_EVENTS: &[&str] = &["PreInvocation", "PreToolUse", "PostToolUse", "Stop"];

/// "allow" delegates PreToolUse to the remaining hooks and the permission
/// engine. For Stop, any decision other than "continue" permits stopping.
pub fn neutral_response(payload: Option<&Value>) -> &'static [u8] {
    let event = payload
        .and_then(|payload| payload.get("hookEventName"))
        .and_then(Value::as_str);
    match event {
        Some("Stop") => b"{\"decision\":\"stop\"}\n",
        Some("PreToolUse") | None => b"{\"decision\":\"allow\"}\n",
        Some(_) => b"{}\n",
    }
}

pub struct AntigravityProvider;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AntigravityHookPayload {
    hook_event_name: String,
    conversation_id: String,
    transcript_path: Option<String>,
    #[serde(default)]
    workspace_paths: Vec<String>,
    cwd: Option<String>,
    fully_idle: Option<bool>,
    termination_reason: Option<String>,
}

fn is_desktop_transcript(transcript_path: &str, conversation_id: &str) -> bool {
    let parts: Vec<_> = transcript_path.rsplitn(8, ['/', '\\']).collect();
    matches!(
        parts.as_slice(),
        ["transcript.jsonl" | "transcript_full.jsonl", "logs", ".system_generated", id, "brain", "antigravity", ".gemini", ..]
            if *id == conversation_id
    )
}

impl HookProvider for AntigravityProvider {
    fn provider(&self) -> Provider {
        Provider::Antigravity
    }

    fn normalize(&self, payload: Value) -> Result<HookAction> {
        let payload: AntigravityHookPayload = serde_json::from_value(payload)?;
        let event = payload.hook_event_name;
        let conversation_id = payload.conversation_id;

        if conversation_id.trim().is_empty()
            || !payload
                .transcript_path
                .as_deref()
                .is_some_and(|path| is_desktop_transcript(path, &conversation_id))
        {
            return Ok(HookAction::Ignore {
                event: Some(event),
                reason: "missing conversation id or non-desktop Antigravity transcript",
            });
        }

        let state = match event.as_str() {
            "PreInvocation" | "PreToolUse" | "PostToolUse" => LightState::Working,
            "Stop" => match (payload.termination_reason.as_deref(), payload.fully_idle) {
                (Some("USER_CANCELED"), _) => {
                    return Ok(HookAction::RemoveConversation {
                        provider: self.provider(),
                        conversation_id,
                        generation_id: None,
                        event,
                    });
                }
                (_, Some(false)) => LightState::Working,
                (Some("ERROR"), Some(true)) => LightState::Idle,
                (_, Some(true)) => LightState::Done,
                (_, None) => {
                    return Ok(HookAction::Ignore {
                        event: Some(event),
                        reason: "Antigravity Stop missing fullyIdle",
                    });
                }
            },
            _ => {
                return Ok(HookAction::Ignore {
                    event: Some(event),
                    reason: "unsupported Antigravity event",
                });
            }
        };

        let starts_turn = event == "PreInvocation";
        let workspace_roots = if payload.workspace_paths.is_empty() {
            payload
                .cwd
                .filter(|cwd| !cwd.is_empty())
                .into_iter()
                .collect()
        } else {
            payload.workspace_paths
        };
        let activity = NormalizedActivity {
            provider: self.provider(),
            activity_id: conversation_id.clone(),
            conversation_id: Some(conversation_id),
            generation_id: None,
            workspace_roots,
            state,
            event,
        };
        Ok(if starts_turn {
            HookAction::Upsert(activity)
        } else {
            HookAction::UpdateActive {
                activity,
                preserve_waiting: false,
                approval: None,
            }
        })
    }
}
