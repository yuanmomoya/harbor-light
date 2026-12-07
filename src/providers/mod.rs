mod antigravity;
mod claude_code;
mod codex;
mod cursor;

pub use antigravity::neutral_response as antigravity_hook_response;
pub use claude_code::is_local_desktop as is_local_claude_desktop;

use std::fmt;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::status::LightState;

/// A supported coding-agent application.
///
/// Provider-specific payload parsing and platform metadata live under this
/// module. The rest of the application only consumes normalized activities.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    clap::ValueEnum,
)]
#[serde(rename_all = "kebab-case")]
pub enum Provider {
    Codex,
    Cursor,
    Antigravity,
    ClaudeCode,
}

impl Provider {
    pub const ALL: [Self; 4] = [
        Self::Codex,
        Self::Cursor,
        Self::Antigravity,
        Self::ClaudeCode,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Cursor => "cursor",
            Self::Antigravity => "antigravity",
            Self::ClaudeCode => "claude-code",
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Codex => "Codex",
            Self::Cursor => "Cursor",
            Self::Antigravity => "Antigravity",
            Self::ClaudeCode => "Claude Code",
        }
    }

    pub const fn hook_events(self) -> &'static [&'static str] {
        match self {
            Self::Codex => codex::HOOK_EVENTS,
            Self::Cursor => cursor::HOOK_EVENTS,
            Self::Antigravity => antigravity::HOOK_EVENTS,
            Self::ClaudeCode => claude_code::HOOK_EVENTS,
        }
    }

    #[cfg(target_os = "macos")]
    pub const fn macos_bundle_ids(self) -> &'static [&'static str] {
        match self {
            Self::Codex => &["com.openai.codex"],
            Self::Cursor => &["com.todesktop.230313mzl4w4u92"],
            Self::Antigravity => &["com.google.antigravity"],
            Self::ClaudeCode => &["com.anthropic.claudefordesktop"],
        }
    }

    #[cfg(target_os = "windows")]
    pub const fn windows_process_names(self) -> &'static [&'static str] {
        match self {
            Self::Codex => &["chatgpt.exe", "codex.exe"],
            Self::Cursor => &["cursor.exe"],
            Self::Antigravity => &["antigravity.exe"],
            Self::ClaudeCode => &["claude.exe"],
        }
    }
}

impl fmt::Display for Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedActivity {
    pub provider: Provider,
    pub activity_id: String,
    pub conversation_id: Option<String>,
    pub generation_id: Option<String>,
    pub workspace_roots: Vec<String>,
    pub state: LightState,
    pub event: String,
}

/// 审批请求和工具完成事件共享匹配键。旧版 Hook 缺少匹配字段时，键为 `None`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalUpdate {
    Requested(Option<String>),
    ToolCompleted(Option<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookAction {
    Upsert(NormalizedActivity),
    /// 更新匹配的活动轮次。明确的审批请求也可以为缺失的活动补建记录。
    UpdateActive {
        activity: NormalizedActivity,
        preserve_waiting: bool,
        approval: Option<ApprovalUpdate>,
    },
    Touch {
        provider: Provider,
        activity_id: String,
        generation_id: Option<String>,
        workspace_roots: Vec<String>,
        event: String,
    },
    /// Update an existing activity's state. Never creates a new conversation,
    /// so a late tool-completion event cannot revive a finished turn.
    SetExisting {
        provider: Provider,
        activity_id: String,
        generation_id: Option<String>,
        workspace_roots: Vec<String>,
        state: LightState,
        event: String,
    },
    RemoveConversation {
        provider: Provider,
        conversation_id: String,
        generation_id: Option<String>,
        event: String,
    },
    Ignore {
        event: Option<String>,
        reason: &'static str,
    },
}

/// Provider adapters turn vendor-specific hook JSON into common operations.
pub trait HookProvider: Sync {
    fn provider(&self) -> Provider;
    fn normalize(&self, payload: Value) -> Result<HookAction>;
}

pub fn adapter(provider: Provider) -> &'static dyn HookProvider {
    match provider {
        Provider::Codex => &codex::CODEX,
        Provider::Cursor => &cursor::CURSOR,
        Provider::Antigravity => &antigravity::ANTIGRAVITY,
        Provider::ClaudeCode => &claude_code::CLAUDE_CODE,
    }
}

pub(crate) fn activity_id(
    conversation_id: Option<&str>,
    session_id: Option<&str>,
    generation_id: Option<&str>,
    workspace: Option<&str>,
) -> Option<String> {
    conversation_id
        .or(session_id)
        .or(generation_id)
        .or(workspace)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string)
}
