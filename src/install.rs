use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::process::Command;

use anyhow::{bail, Context, Result};
use serde_json::{json, Map, Value};

use crate::providers::Provider;

#[cfg(target_os = "macos")]
use crate::paths::{append_log, Paths};

#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
pub use windows::{install, package, uninstall};

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn install(
    _paths: &crate::paths::Paths,
    _dest: Option<PathBuf>,
    _skip_launch: bool,
    _skip_bundle: bool,
) -> Result<PathBuf> {
    bail!("Harbor Light 安装目前支持 macOS 和 Windows")
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn package(_out: PathBuf, _zip: bool) -> Result<PathBuf> {
    bail!("Harbor Light 打包目前支持 macOS 和 Windows")
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn uninstall(_paths: &crate::paths::Paths, _dest: Option<PathBuf>) -> Result<()> {
    bail!("Harbor Light 卸载目前支持 macOS 和 Windows")
}

#[cfg(target_os = "macos")]
pub const BUNDLE_ID: &str = "com.harborlight.app";
#[cfg(target_os = "macos")]
const LEGACY_BUNDLE_ID: &str = "com.codexlight.app";
#[cfg(target_os = "macos")]
pub const APP_NAME: &str = "HarborLight.app";
#[cfg(target_os = "macos")]
pub const BIN_NAME: &str = "harbor-light";
#[cfg(target_os = "macos")]
const APP_ICON_ICNS: &[u8] = include_bytes!("../resources/AppIcon.icns");
#[cfg(target_os = "macos")]
pub fn default_app_destination() -> PathBuf {
    let user_apps = dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("/"))
        .join("Applications");
    let system = PathBuf::from("/Applications").join(APP_NAME);
    if system.exists() {
        return system;
    }
    if user_apps.join(APP_NAME).exists() {
        return user_apps.join(APP_NAME);
    }
    if can_write_dir(Path::new("/Applications")) {
        system
    } else {
        let _ = fs::create_dir_all(&user_apps);
        user_apps.join(APP_NAME)
    }
}

#[cfg(target_os = "macos")]
fn can_write_dir(path: &Path) -> bool {
    if !path.exists() {
        return false;
    }
    let probe = path.join(".harborlight-write-probe");
    match fs::write(&probe, b"") {
        Ok(()) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

pub fn current_executable() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("current_exe")?;
    fs::canonicalize(&exe).or(Ok(exe))
}

pub fn hook_command_for(binary: &Path, provider: Provider) -> String {
    let display = hook_executable(binary);
    if display.contains(' ') {
        format!("\"{display}\" hook --provider {}", provider.as_str())
    } else {
        format!("{display} hook --provider {}", provider.as_str())
    }
}

fn hook_executable(binary: &Path) -> String {
    let display = binary.to_string_lossy();
    if let Some(unc) = display.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{unc}");
    }
    display
        .strip_prefix(r"\\?\")
        .or_else(|| display.strip_prefix(r"//?/"))
        .unwrap_or(&display)
        .to_owned()
}

const CURSOR_HOOK_TIMEOUT_SECS: u64 = 8;

pub fn is_our_hook_command(command: &str) -> bool {
    let normalized = command.replace('"', "").trim().to_ascii_lowercase();
    let has_hook = normalized.split_whitespace().any(|part| part == "hook");
    if !has_hook {
        return false;
    }
    normalized.contains("harbor-light")
        || normalized.contains("harborlight")
        || normalized.contains("codex-light")
        || normalized.contains("codexlight")
}

pub fn merge_codex_hooks(hooks_file: &Path, command: &str) -> Result<()> {
    if let Some(parent) = hooks_file.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut root = if hooks_file.exists() {
        let raw = fs::read_to_string(hooks_file)?;
        if raw.trim().is_empty() {
            json!({ "hooks": {} })
        } else {
            serde_json::from_str(&raw).with_context(|| format!("parse {}", hooks_file.display()))?
        }
    } else {
        json!({ "hooks": {} })
    };

    if !root.is_object() {
        bail!("hooks.json root must be an object");
    }
    if root.get("hooks").is_none() {
        root["hooks"] = json!({});
    }
    let hooks = root
        .get_mut("hooks")
        .and_then(Value::as_object_mut)
        .context("hooks.json missing hooks object")?;

    for event in Provider::Codex.hook_events() {
        let list = hooks
            .entry((*event).to_string())
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .with_context(|| format!("{event} must be an array"))?;
        if group_has_our_hook(list) {
            replace_our_command(list, command);
        } else {
            list.push(hook_entry(command));
        }
    }

    atomic_write(hooks_file, &serde_json::to_vec_pretty(&root)?)?;
    Ok(())
}

/// Merge native Cursor hooks. Cursor uses a flat list of command definitions,
/// unlike Codex's nested hook groups.
pub fn merge_cursor_hooks(hooks_file: &Path, command: &str) -> Result<()> {
    if let Some(parent) = hooks_file.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut root = if hooks_file.exists() {
        let raw = fs::read_to_string(hooks_file)?;
        if raw.trim().is_empty() {
            json!({ "version": 1, "hooks": {} })
        } else {
            serde_json::from_str(&raw).with_context(|| format!("parse {}", hooks_file.display()))?
        }
    } else {
        json!({ "version": 1, "hooks": {} })
    };

    if !root.is_object() {
        bail!("Cursor hooks.json root must be an object");
    }
    if root.get("version").is_none() {
        root["version"] = json!(1);
    }
    if root.get("hooks").is_none() {
        root["hooks"] = json!({});
    }
    let hooks = root
        .get_mut("hooks")
        .and_then(Value::as_object_mut)
        .context("Cursor hooks.json missing hooks object")?;

    for event in Provider::Cursor.hook_events() {
        let entries = hooks
            .entry((*event).to_string())
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .with_context(|| format!("{event} must be an array"))?;
        upsert_our_cursor_hook(entries, command);
    }

    atomic_write(hooks_file, &serde_json::to_vec_pretty(&root)?)?;
    Ok(())
}

fn upsert_our_cursor_hook(entries: &mut Vec<Value>, command: &str) {
    let mut replaced = false;
    entries.retain_mut(|entry| {
        let ours = entry
            .get("command")
            .and_then(Value::as_str)
            .is_some_and(is_our_hook_command);
        if !ours {
            return true;
        }
        if replaced {
            return false;
        }
        entry["command"] = json!(command);
        entry["timeout"] = json!(CURSOR_HOOK_TIMEOUT_SECS);
        replaced = true;
        true
    });
    if !replaced {
        entries.push(json!({
            "command": command,
            "timeout": CURSOR_HOOK_TIMEOUT_SECS
        }));
    }
}

pub fn install_provider_hooks(paths: &crate::paths::Paths, binary: &Path) -> Result<()> {
    fs::create_dir_all(paths.activities_dir())?;
    let _lock = lock_hook_configuration(paths)?;
    let binary = fs::canonicalize(binary).unwrap_or(std::path::absolute(binary)?);
    provider_hook_results([
        (
            paths.hooks_file(),
            merge_codex_hooks(
                &paths.hooks_file(),
                &hook_command_for(&binary, Provider::Codex),
            ),
        ),
        (
            paths.cursor_hooks_file(),
            merge_cursor_hooks(
                &paths.cursor_hooks_file(),
                &hook_command_for(&binary, Provider::Cursor),
            ),
        ),
        (
            paths.antigravity_hooks_file(),
            merge_antigravity_hooks(&paths.antigravity_hooks_file(), &binary),
        ),
        (
            paths.claude_settings_file(),
            merge_claude_hooks(&paths.claude_settings_file(), &binary),
        ),
    ])
}

const ANTIGRAVITY_HOOK_NAME: &str = "harbor-light";
const CLAUDE_HOOK_ARGS: [&str; 3] = ["hook", "--provider", "claude-code"];
const CLAUDE_HOOK_STATUS: &str = "Updating Harbor Light";

fn antigravity_handler(binary: &Path) -> Value {
    let binary = hook_executable(binary);
    #[cfg(not(target_os = "windows"))]
    let binary = format!("'{}'", binary.replace('\'', "'\\''"));
    #[cfg(target_os = "windows")]
    let binary = format!("\"{binary}\"");
    json!({
        "type": "command",
        "command": format!("{binary} hook --provider antigravity"),
        "timeout": 3
    })
}

fn is_antigravity_handler(handler: &Value) -> bool {
    handler
        .get("command")
        .and_then(Value::as_str)
        .is_some_and(|command| command.trim_end().ends_with(" hook --provider antigravity"))
}

fn is_claude_handler(handler: &Value) -> bool {
    let Some(args) = handler.get("args").and_then(Value::as_array) else {
        return false;
    };
    if !args
        .iter()
        .map(Value::as_str)
        .eq(CLAUDE_HOOK_ARGS.map(Some))
    {
        return false;
    }
    if handler.get("statusMessage").and_then(Value::as_str) == Some(CLAUDE_HOOK_STATUS) {
        return true;
    }
    // Recognize hooks installed by versions before the status message was added.
    handler
        .get("command")
        .and_then(Value::as_str)
        .and_then(|command| command.rsplit(['/', '\\']).next())
        .is_some_and(|name| {
            ["harbor-light", "harbor-light.exe", "HarborLight.exe"]
                .iter()
                .any(|binary| name.eq_ignore_ascii_case(binary))
        })
        && handler["onFailure"] == "continue"
        && handler["timeout"] == 3
}

fn merge_antigravity_hooks(path: &Path, binary: &Path) -> Result<()> {
    edit_hook_object(path, ANTIGRAVITY_HOOK_NAME, true, |events| {
        for event in Provider::Antigravity.hook_events() {
            let handler = antigravity_handler(binary);
            let entry = if matches!(*event, "PreToolUse" | "PostToolUse") {
                json!({ "hooks": [handler] })
            } else {
                handler
            };
            replace_handler(events, event, is_antigravity_handler, entry)?;
        }
        Ok(())
    })
}

fn merge_claude_hooks(path: &Path, binary: &Path) -> Result<()> {
    let handler = json!({
        "type": "command",
        "command": hook_executable(binary),
        "args": CLAUDE_HOOK_ARGS,
        "timeout": 3,
        "onFailure": "continue",
        "statusMessage": CLAUDE_HOOK_STATUS
    });
    edit_hook_object(path, "hooks", true, |events| {
        for event in Provider::ClaudeCode.hook_events() {
            let mut group = json!({ "hooks": [handler] });
            if *event == "Notification" {
                group["matcher"] = json!("permission_prompt");
            }
            replace_handler(events, event, is_claude_handler, group)?;
        }
        Ok(())
    })
}

fn replace_handler(
    events: &mut Map<String, Value>,
    event: &str,
    is_owned: fn(&Value) -> bool,
    entry: Value,
) -> Result<()> {
    let groups = events
        .entry(event)
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .with_context(|| format!("{event} must be an array"))?;
    remove_handlers(groups, is_owned);
    groups.push(entry);
    Ok(())
}

fn remove_handlers(groups: &mut Vec<Value>, is_owned: fn(&Value) -> bool) {
    groups.retain_mut(|group| {
        if is_owned(group) {
            return false;
        }
        let Some(handlers) = group.get_mut("hooks").and_then(Value::as_array_mut) else {
            return true;
        };
        let previous = handlers.len();
        handlers.retain(|handler| !is_owned(handler));
        !handlers.is_empty() || previous == 0
    });
}

fn remove_vendor_hooks(
    path: &Path,
    key: &str,
    provider: Provider,
    is_owned: fn(&Value) -> bool,
) -> Result<()> {
    edit_hook_object(path, key, false, |events| {
        for event in provider.hook_events() {
            let Some(groups) = events.get_mut(*event).and_then(Value::as_array_mut) else {
                continue;
            };
            let previous = groups.len();
            remove_handlers(groups, is_owned);
            if groups.is_empty() && previous != 0 {
                events.remove(*event);
            }
        }
        Ok(())
    })
}

fn edit_hook_object(
    path: &Path,
    key: &str,
    install: bool,
    edit: impl FnOnce(&mut Map<String, Value>) -> Result<()>,
) -> Result<()> {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(err).with_context(|| format!("read {}", path.display())),
    };
    let raw = raw.trim_start_matches('\u{feff}').trim();
    let mut root: Value = if raw.is_empty() {
        json!({})
    } else {
        serde_json::from_str(raw).with_context(|| format!("parse {}", path.display()))?
    };
    let previous = root.clone();
    let root_object = root
        .as_object_mut()
        .context("settings root must be an object")?;
    if install {
        root_object.entry(key).or_insert_with(|| json!({}));
    }
    let Some(group) = root_object.get_mut(key) else {
        return Ok(());
    };
    let group = group
        .as_object_mut()
        .with_context(|| format!("{key} must be an object"))?;
    edit(group)?;
    if !install && group.is_empty() && previous.get(key).is_some_and(|old| old != &json!({})) {
        root_object.remove(key);
    }
    if root != previous {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let target = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        atomic_write(&target, &serde_json::to_vec_pretty(&root)?)?;
    }
    Ok(())
}

fn lock_hook_configuration(paths: &crate::paths::Paths) -> Result<fs::File> {
    fs::create_dir_all(paths.light_dir())?;
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(paths.light_dir().join("hooks.lock"))?;
    file.lock()?;
    Ok(file)
}

fn provider_hook_results(results: [(PathBuf, Result<()>); 4]) -> Result<()> {
    let errors: Vec<_> = results
        .into_iter()
        .filter_map(|(path, result)| {
            result
                .err()
                .map(|err| format!("{}: {err:#}", path.display()))
        })
        .collect();
    if errors.is_empty() {
        return Ok(());
    }
    bail!("Hook 配置失败：{}", errors.join("\n"))
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn report_hook_result(paths: &crate::paths::Paths, result: Result<()>) -> bool {
    let Err(err) = result else {
        return true;
    };
    let message = format!("{err:#}");
    crate::paths::append_log(paths, &message);
    eprintln!("{message}");
    false
}

fn hook_entry(command: &str) -> Value {
    json!({
        "hooks": [{
            "type": "command",
            "command": command,
            "timeout": 3,
            "statusMessage": "Updating Harbor Light"
        }]
    })
}

fn group_has_our_hook(groups: &[Value]) -> bool {
    groups.iter().any(|group| {
        group
            .get("hooks")
            .and_then(Value::as_array)
            .map(|hooks| {
                hooks.iter().any(|h| {
                    h.get("command")
                        .and_then(Value::as_str)
                        .is_some_and(is_our_hook_command)
                })
            })
            .unwrap_or(false)
    })
}

fn replace_our_command(groups: &mut [Value], command: &str) {
    for group in groups {
        if let Some(hooks) = group.get_mut("hooks").and_then(Value::as_array_mut) {
            for hook in hooks {
                if hook
                    .get("command")
                    .and_then(Value::as_str)
                    .is_some_and(is_our_hook_command)
                {
                    hook["command"] = json!(command);
                    hook["timeout"] = json!(3);
                }
            }
        }
    }
}

pub fn remove_our_codex_hooks(hooks_file: &Path) -> Result<bool> {
    if !hooks_file.exists() {
        return Ok(false);
    }
    let raw = fs::read_to_string(hooks_file)?;
    if raw.trim().is_empty() {
        return Ok(false);
    }
    let mut root: Value = serde_json::from_str(&raw)?;
    let Some(hooks) = root.get_mut("hooks").and_then(Value::as_object_mut) else {
        return Ok(false);
    };
    let mut changed = false;
    for event in Provider::Codex.hook_events() {
        let Some(list) = hooks.get_mut(*event).and_then(Value::as_array_mut) else {
            continue;
        };
        for group in list.iter_mut() {
            if let Some(inner) = group.get_mut("hooks").and_then(Value::as_array_mut) {
                let inner_before = inner.len();
                inner.retain(|h| {
                    !h.get("command")
                        .and_then(Value::as_str)
                        .is_some_and(is_our_hook_command)
                });
                if inner.len() != inner_before {
                    changed = true;
                }
            }
        }
        let before = list.len();
        list.retain(|group| {
            group
                .get("hooks")
                .and_then(Value::as_array)
                .map(|h| !h.is_empty())
                .unwrap_or(true)
        });
        if list.len() != before {
            changed = true;
        }
        if list.is_empty() {
            hooks.remove(*event);
            changed = true;
        }
    }
    if changed {
        atomic_write(hooks_file, &serde_json::to_vec_pretty(&root)?)?;
    }
    Ok(changed)
}

pub fn remove_our_cursor_hooks(hooks_file: &Path) -> Result<bool> {
    if !hooks_file.exists() {
        return Ok(false);
    }
    let raw = fs::read_to_string(hooks_file)?;
    if raw.trim().is_empty() {
        return Ok(false);
    }
    let mut root: Value = serde_json::from_str(&raw)?;
    let Some(hooks) = root.get_mut("hooks").and_then(Value::as_object_mut) else {
        return Ok(false);
    };
    let mut changed = false;
    for event in Provider::Cursor.hook_events() {
        let Some(list) = hooks.get_mut(*event).and_then(Value::as_array_mut) else {
            continue;
        };
        let before = list.len();
        list.retain(|entry| {
            !entry
                .get("command")
                .and_then(Value::as_str)
                .is_some_and(is_our_hook_command)
        });
        if list.len() != before {
            changed = true;
        }
        if list.is_empty() {
            hooks.remove(*event);
        }
    }
    if changed {
        atomic_write(hooks_file, &serde_json::to_vec_pretty(&root)?)?;
    }
    Ok(changed)
}

pub fn remove_all_provider_hooks(paths: &crate::paths::Paths) -> Result<()> {
    let _lock = lock_hook_configuration(paths)?;
    provider_hook_results([
        (
            paths.hooks_file(),
            remove_our_codex_hooks(&paths.hooks_file()).map(drop),
        ),
        (
            paths.cursor_hooks_file(),
            remove_our_cursor_hooks(&paths.cursor_hooks_file()).map(drop),
        ),
        (
            paths.antigravity_hooks_file(),
            remove_vendor_hooks(
                &paths.antigravity_hooks_file(),
                ANTIGRAVITY_HOOK_NAME,
                Provider::Antigravity,
                is_antigravity_handler,
            ),
        ),
        (
            paths.claude_settings_file(),
            remove_vendor_hooks(
                &paths.claude_settings_file(),
                "hooks",
                Provider::ClaudeCode,
                is_claude_handler,
            ),
        ),
    ])
}

#[cfg(target_os = "macos")]
pub fn write_launch_agent(plist: &Path, app_binary: &Path) -> Result<()> {
    if let Some(parent) = plist.parent() {
        fs::create_dir_all(parent)?;
    }
    let body = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{BUNDLE_ID}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{}</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>ProcessType</key>
    <string>Interactive</string>
</dict>
</plist>
"#,
        app_binary.display()
    );
    fs::write(plist, body)?;
    Ok(())
}

#[cfg(target_os = "macos")]
pub fn info_plist() -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>en</string>
    <key>CFBundleExecutable</key>
    <string>{BIN_NAME}</string>
    <key>CFBundleIdentifier</key>
    <string>{BUNDLE_ID}</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>HarborLight</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>{version}</string>
    <key>CFBundleVersion</key>
    <string>{version}</string>
    <key>CFBundleIconFile</key>
    <string>AppIcon</string>
    <key>CFBundleIconName</key>
    <string>AppIcon</string>
    <key>LSMinimumSystemVersion</key>
    <string>12.0</string>
    <key>LSUIElement</key>
    <true/>
    <key>NSHighResolutionCapable</key>
    <true/>
</dict>
</plist>
"#,
        version = env!("CARGO_PKG_VERSION"),
    )
}

#[cfg(target_os = "macos")]
pub fn assemble_app_bundle(dest: &Path, binary: &Path) -> Result<PathBuf> {
    let macos = dest.join("Contents/MacOS");
    let resources = dest.join("Contents/Resources");
    fs::create_dir_all(&macos)?;
    fs::create_dir_all(&resources)?;
    fs::write(dest.join("Contents/Info.plist"), info_plist())?;
    fs::write(dest.join("Contents/PkgInfo"), b"APPL????")?;
    fs::write(resources.join("AppIcon.icns"), APP_ICON_ICNS)
        .with_context(|| format!("write icon into {}", resources.display()))?;
    let dest_bin = macos.join(BIN_NAME);
    fs::copy(binary, &dest_bin)
        .with_context(|| format!("copy {} -> {}", binary.display(), dest_bin.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&dest_bin)?.permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&dest_bin, perms)?;
    }
    let _ = Command::new("codesign")
        .args(["--force", "--sign", "-", "--timestamp=none"])
        .arg(dest)
        .status();
    Ok(dest_bin)
}

#[cfg(target_os = "macos")]
pub fn launchctl_bootout() {
    if let Ok(uid) = user_id() {
        for label in [BUNDLE_ID, LEGACY_BUNDLE_ID] {
            let _ = Command::new("launchctl")
                .args(["bootout", &format!("gui/{uid}/{label}")])
                .status();
        }
        let paths = Paths::current();
        for plist in [
            paths.launch_agent_plist(),
            paths.launch_agents_dir().join("com.codexlight.app.plist"),
        ] {
            let _ = Command::new("launchctl")
                .args(["unload", "-w"])
                .arg(plist.to_string_lossy().as_ref())
                .status();
        }
    }
}

#[cfg(target_os = "macos")]
pub fn launchctl_bootstrap(plist: &Path) -> Result<()> {
    let uid = user_id()?;
    let domain = format!("gui/{uid}");
    for label in [BUNDLE_ID, LEGACY_BUNDLE_ID] {
        let _ = Command::new("launchctl")
            .args(["bootout", &format!("{domain}/{label}")])
            .status();
    }
    let status = Command::new("launchctl")
        .args(["bootstrap", &domain])
        .arg(plist)
        .status()
        .context("launchctl bootstrap")?;
    if !status.success() {
        // Older macOS fallback.
        let fallback = Command::new("launchctl")
            .args(["load", "-w"])
            .arg(plist)
            .status()
            .context("launchctl load")?;
        if !fallback.success() {
            bail!("failed to register LaunchAgent");
        }
    }
    let _ = Command::new("launchctl")
        .args(["enable", &format!("{domain}/{BUNDLE_ID}")])
        .status();
    let _ = Command::new("launchctl")
        .args(["kickstart", "-k", &format!("{domain}/{BUNDLE_ID}")])
        .status();
    Ok(())
}

#[cfg(target_os = "macos")]
fn user_id() -> Result<u32> {
    let output = Command::new("id").arg("-u").output().context("id -u")?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout.trim().parse().context("parse uid")
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let stamp = chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default();
    let tmp = path.with_extension(format!("tmp-{}-{stamp}", std::process::id()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp)?;
    let result = (|| {
        file.write_all(bytes)?;
        if let Ok(metadata) = fs::metadata(path) {
            file.set_permissions(metadata.permissions())?;
        }
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

#[cfg(target_os = "macos")]
pub fn install(
    paths: &Paths,
    dest: Option<PathBuf>,
    skip_launch: bool,
    skip_bundle: bool,
) -> Result<PathBuf> {
    let dest = dest.unwrap_or_else(default_app_destination);
    let app_bin = if skip_bundle {
        let bin = dest.join("Contents/MacOS").join(BIN_NAME);
        if !bin.is_file() {
            bail!("找不到已安装的 App：{}", bin.display());
        }
        bin
    } else {
        let src = current_executable()?;
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        if dest.exists() {
            let _ = fs::remove_dir_all(&dest);
        }
        assemble_app_bundle(&dest, &src)?
    };
    let hooks_configured = report_hook_result(paths, install_provider_hooks(paths, &app_bin));
    write_launch_agent(&paths.launch_agent_plist(), &app_bin)?;
    let legacy_plist = paths.launch_agents_dir().join("com.codexlight.app.plist");
    if legacy_plist.exists() {
        let _ = fs::remove_file(&legacy_plist);
    }
    if !skip_launch {
        launchctl_bootstrap(&paths.launch_agent_plist())?;
    }
    append_log(
        paths,
        &format!(
            "installed app={} hooks_configured={hooks_configured} launchagent={} skip_bundle={skip_bundle}",
            dest.display(),
            paths.launch_agent_plist().display()
        ),
    );
    println!("已安装 {}", dest.display());
    if hooks_configured {
        println!("已配置 Codex、Cursor、Antigravity 和 Claude Code 用户级 Hooks。");
    }
    println!("首次在 Codex 里触发 Hook 时，请在弹窗或 /hooks 中允许信任。");
    Ok(dest)
}

/// Build a distributable `.app` (no hooks / LaunchAgent). Optionally zip it.
#[cfg(target_os = "macos")]
pub fn package(out: PathBuf, zip: bool) -> Result<PathBuf> {
    let src = current_executable()?;
    let dest = if out.extension().is_some_and(|ext| ext == "app") {
        out
    } else {
        fs::create_dir_all(&out)?;
        out.join(APP_NAME)
    };
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    if dest.exists() {
        fs::remove_dir_all(&dest)?;
    }
    assemble_app_bundle(&dest, &src)?;
    let dest = dest
        .canonicalize()
        .with_context(|| "canonicalize app bundle")?;
    println!("已打包 {}", dest.display());

    if zip {
        let zip_path = dest.with_extension("zip");
        if zip_path.exists() {
            fs::remove_file(&zip_path)?;
        }
        let status = Command::new("ditto")
            .args(["-c", "-k", "--keepParent"])
            .arg(&dest)
            .arg(&zip_path)
            .status()
            .context("ditto zip")?;
        if !status.success() {
            bail!("zip 失败: {}", zip_path.display());
        }
        println!("已压缩 {}", zip_path.display());
    }
    Ok(dest)
}

#[cfg(target_os = "macos")]
pub fn uninstall(paths: &Paths, dest: Option<PathBuf>) -> Result<()> {
    launchctl_bootout();
    let plist = paths.launch_agent_plist();
    if plist.exists() {
        fs::remove_file(&plist).ok();
    }
    let legacy_plist = paths.launch_agents_dir().join("com.codexlight.app.plist");
    if legacy_plist.exists() {
        fs::remove_file(&legacy_plist).ok();
    }
    let hooks_removed = report_hook_result(paths, remove_all_provider_hooks(paths));
    let dest = dest.unwrap_or_else(default_app_destination);
    let remove_app = dest.exists().then(|| fs::remove_dir_all(&dest));
    let _ = fs::remove_file(paths.status_file());
    if hooks_removed {
        let _ = fs::remove_file(paths.log_file());
    }
    let _ = fs::remove_file(paths.home.join(".codex-status-light.log"));
    let _ = crate::activity::clear_all_activities(paths);
    let _ = fs::remove_dir_all(paths.light_dir());
    let _ = fs::remove_dir_all(paths.home.join(".codex-light"));
    if let Some(result) = remove_app {
        result.with_context(|| format!("无法删除 {}，请使用管理员权限重试", dest.display()))?;
    }
    if !hooks_removed {
        bail!(
            "Harbor Light 已移除，部分 Hooks 清理失败，请查看 {}",
            paths.log_file().display()
        );
    }
    println!("已卸载 Harbor Light。");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn desktop_hook_install_is_idempotent_and_uninstall_preserves_other_settings() {
        let dir = tempdir().unwrap();
        let paths = crate::paths::Paths {
            home: dir.path().to_path_buf(),
            codex_home: None,
            claude_home: None,
        };
        let antigravity_file = paths.antigravity_hooks_file();
        let claude_file = paths.claude_settings_file();
        let antigravity_before = json!({
            "custom": {"PreInvocation": [{"hooks": [{"command": "my-script"}]}]}
        });
        let claude_before = json!({
            "permissions": {"ask": ["Bash(pwd)"]},
            "hooks": {
                "Notification": [{"matcher": "idle_prompt", "hooks": [{"command": "notify"}]}],
                "UserPromptSubmit": [{"hooks": [{
                    "type": "command",
                    "command": "/usr/local/bin/other-bridge",
                    "args": CLAUDE_HOOK_ARGS,
                    "timeout": 3,
                    "onFailure": "continue"
                }]}]
            }
        });
        for (path, root) in [
            (&antigravity_file, &antigravity_before),
            (&claude_file, &claude_before),
        ] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, root.to_string()).unwrap();
        }
        let binary = dir.path().join("Harbor Light/Binary.exe");
        install_provider_hooks(&paths, &binary).unwrap();
        let read = |file: &Path| serde_json::from_slice::<Value>(&fs::read(file).unwrap()).unwrap();
        let antigravity = read(&antigravity_file);
        let claude = read(&claude_file);
        install_provider_hooks(&paths, &binary).unwrap();
        assert_eq!(read(&antigravity_file), antigravity);
        assert_eq!(read(&claude_file), claude);
        assert_eq!(antigravity["custom"], antigravity_before["custom"]);
        assert!(antigravity["harbor-light"]["Stop"][0]["command"]
            .as_str()
            .unwrap()
            .ends_with(" hook --provider antigravity"));
        assert!(antigravity["harbor-light"]["PreToolUse"][0]["hooks"][0]["command"].is_string());
        assert_eq!(
            claude["hooks"]["Notification"][1]["matcher"],
            "permission_prompt"
        );
        assert_eq!(
            claude["hooks"]["Stop"][0]["hooks"][0]["args"],
            json!(CLAUDE_HOOK_ARGS)
        );
        assert_eq!(
            claude["hooks"]["Stop"][0]["hooks"][0]["command"],
            hook_executable(&binary)
        );
        remove_all_provider_hooks(&paths).unwrap();
        remove_all_provider_hooks(&paths).unwrap();
        assert_eq!(read(&antigravity_file), antigravity_before);
        assert_eq!(read(&claude_file), claude_before);
    }

    #[test]
    fn broken_configuration_is_reported_and_other_providers_are_processed() {
        let dir = tempdir().unwrap();
        let paths = crate::paths::Paths {
            home: dir.path().to_path_buf(),
            codex_home: None,
            claude_home: None,
        };
        let path = paths.claude_settings_file();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let invalid = r#"{"hooks":{"Stop":"unexpected"}}"#;
        fs::write(&path, invalid).unwrap();
        let err = install_provider_hooks(&paths, &dir.path().join("harbor-light")).unwrap_err();
        assert!(err.to_string().contains(&path.display().to_string()));
        assert_eq!(fs::read_to_string(&path).unwrap(), invalid);
        assert!(paths.antigravity_hooks_file().is_file());
        fs::write(&path, "{").unwrap();
        remove_all_provider_hooks(&paths).unwrap_err();
        assert_eq!(fs::read_to_string(&path).unwrap(), "{");
        assert_eq!(
            fs::read_to_string(paths.antigravity_hooks_file()).unwrap(),
            "{}"
        );
    }

    #[test]
    fn claude_command_uses_separate_args_for_windows_paths_with_spaces() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("settings.json");
        merge_claude_hooks(&file, Path::new(r"\\?\C:\A Folder\HarborLight.exe")).unwrap();
        let root: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
        let handler = &root["hooks"]["PermissionRequest"][0]["hooks"][0];
        assert_eq!(handler["command"], r"C:\A Folder\HarborLight.exe");
        assert_eq!(handler["args"], json!(CLAUDE_HOOK_ARGS));
    }

    #[test]
    fn merge_preserves_existing_hooks() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("hooks.json");
        fs::write(
            &file,
            r#"{
  "hooks": {
    "SessionStart": [
      { "hooks": [ { "type": "command", "command": "/usr/bin/true" } ] }
    ]
  }
}"#,
        )
        .unwrap();
        merge_codex_hooks(&file, "/tmp/harbor-light hook --provider codex").unwrap();
        let raw = fs::read_to_string(&file).unwrap();
        assert!(raw.contains("/usr/bin/true"));
        assert!(raw.contains("/tmp/harbor-light hook"));
        assert!(raw.contains("UserPromptSubmit"));
        assert!(raw.contains("PermissionRequest"));
        assert!(raw.contains("PostToolUse"));
        // second merge is idempotent
        merge_codex_hooks(
            &file,
            "/opt/HarborLight.app/Contents/MacOS/harbor-light hook --provider codex",
        )
        .unwrap();
        let raw2 = fs::read_to_string(&file).unwrap();
        assert_eq!(
            raw2.matches("harbor-light hook").count(),
            Provider::Codex.hook_events().len()
        );
        assert!(!raw2.contains("/tmp/harbor-light hook"));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn launch_agent_only_restarts_after_unsuccessful_exit() {
        let dir = tempdir().unwrap();
        let plist = dir.path().join("com.harborlight.app.plist");
        write_launch_agent(
            &plist,
            Path::new("/Applications/HarborLight.app/Contents/MacOS/harbor-light"),
        )
        .unwrap();

        let raw = fs::read_to_string(plist).unwrap();
        assert!(raw.contains("<key>SuccessfulExit</key>\n        <false/>"));
        assert!(!raw.contains("<key>KeepAlive</key>\n    <true/>"));
    }

    #[test]
    fn uninstall_only_removes_our_entries() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("hooks.json");
        merge_codex_hooks(&file, "/tmp/harbor-light hook --provider codex").unwrap();
        let mut root: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        root["hooks"]["Stop"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "hooks": [ { "type": "command", "command": "echo keep" } ] }));
        fs::write(&file, serde_json::to_vec_pretty(&root).unwrap()).unwrap();
        assert!(remove_our_codex_hooks(&file).unwrap());
        let raw = fs::read_to_string(&file).unwrap();
        assert!(raw.contains("echo keep"));
        assert!(!raw.contains("harbor-light hook"));
        assert!(!raw.contains("SessionStart"));
    }

    #[test]
    fn detects_our_command() {
        assert!(is_our_hook_command(
            "/Applications/HarborLight.app/Contents/MacOS/harbor-light hook"
        ));
        assert!(is_our_hook_command(
            "/Applications/HarborLight.app/Contents/MacOS/harbor-light hook --provider cursor"
        ));
        assert!(is_our_hook_command(
            "\"/Users/me/Applications/HarborLight.app/Contents/MacOS/harbor-light\" hook"
        ));
        assert!(is_our_hook_command(
            r#""C:\Users\me\AppData\Local\HarborLight\HarborLight.exe" hook"#
        ));
        assert!(is_our_hook_command(
            r#"C:\Users\me\AppData\Local\HarborLight\HarborLight-bom-fix.exe hook --provider cursor"#
        ));
        assert!(is_our_hook_command(
            "/Applications/CodexLight.app/Contents/MacOS/codex-light hook"
        ));
        assert!(is_our_hook_command(
            r#""C:\Users\me\AppData\Local\CodexLight\CodexLight.exe" hook"#
        ));
        assert!(!is_our_hook_command("python3 ~/.codex/hooks/session.py"));
    }

    #[test]
    fn hook_command_strips_windows_verbatim_prefix() {
        let command = hook_command_for(
            Path::new(r"\\?\C:\Users\me\AppData\Local\HarborLight\HarborLight.exe"),
            Provider::Cursor,
        );
        assert_eq!(
            command,
            r"C:\Users\me\AppData\Local\HarborLight\HarborLight.exe hook --provider cursor"
        );
        assert!(!command.contains(r"\\?\"));
    }

    #[test]
    fn upgrades_legacy_codex_light_hook_commands() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("hooks.json");
        merge_codex_hooks(&file, "/tmp/codex-light hook --provider codex").unwrap();
        merge_codex_hooks(
            &file,
            "/opt/HarborLight.app/Contents/MacOS/harbor-light hook --provider codex",
        )
        .unwrap();
        let raw = fs::read_to_string(&file).unwrap();
        assert_eq!(
            raw.matches("harbor-light hook").count(),
            Provider::Codex.hook_events().len()
        );
        assert!(!raw.contains("codex-light hook"));
    }

    #[test]
    fn cursor_merge_is_flat_idempotent_and_preserves_existing_hooks() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("hooks.json");
        fs::write(
            &file,
            r#"{"version":1,"hooks":{"stop":[{"command":"echo keep"}]}}"#,
        )
        .unwrap();

        merge_cursor_hooks(
            &file,
            "/Applications/HarborLight.app/Contents/MacOS/harbor-light hook --provider cursor",
        )
        .unwrap();
        merge_cursor_hooks(
            &file,
            "/opt/HarborLight.app/Contents/MacOS/harbor-light hook --provider cursor",
        )
        .unwrap();

        let raw = fs::read_to_string(&file).unwrap();
        let root: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(root["version"], json!(1));
        assert!(root["hooks"]["beforeShellExecution"].is_array());
        assert!(root["hooks"]["afterShellExecution"].is_array());
        assert!(root["hooks"]["beforeMCPExecution"].is_array());
        assert!(root["hooks"]["afterMCPExecution"].is_array());
        assert_eq!(
            raw.matches("harbor-light hook --provider cursor").count(),
            Provider::Cursor.hook_events().len()
        );
        assert!(raw.contains("echo keep"));
        assert!(!raw.contains("/Applications/HarborLight.app"));

        assert!(remove_our_cursor_hooks(&file).unwrap());
        let raw = fs::read_to_string(&file).unwrap();
        assert!(raw.contains("echo keep"));
        assert!(!raw.contains("harbor-light hook"));
    }

    #[test]
    fn cursor_merge_collapses_duplicate_harbor_light_binaries() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("hooks.json");
        fs::write(
            &file,
            r#"{
              "version": 1,
              "hooks": {
                "stop": [
                  {"command": "C:\\Users\\me\\AppData\\Local\\HarborLight\\HarborLight-bom-fix.exe hook --provider cursor", "timeout": 3},
                  {"command": "C:\\Users\\me\\AppData\\Local\\HarborLight\\HarborLight.exe hook --provider cursor", "timeout": 3},
                  {"command": "echo keep"}
                ]
              }
            }"#,
        )
        .unwrap();

        merge_cursor_hooks(
            &file,
            r#""C:\Users\me\AppData\Local\HarborLight\HarborLight.exe" hook --provider cursor"#,
        )
        .unwrap();

        let root: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        let stop = root["hooks"]["stop"].as_array().unwrap();
        let ours: Vec<_> = stop
            .iter()
            .filter(|entry| {
                entry
                    .get("command")
                    .and_then(Value::as_str)
                    .is_some_and(is_our_hook_command)
            })
            .collect();
        assert_eq!(ours.len(), 1);
        assert_eq!(ours[0]["timeout"], json!(8));
        assert!(ours[0]["command"]
            .as_str()
            .unwrap()
            .contains("HarborLight.exe"));
        assert!(!serde_json::to_string(&root)
            .unwrap()
            .contains("HarborLight-bom-fix.exe"));
        assert!(stop
            .iter()
            .any(|entry| { entry.get("command").and_then(Value::as_str) == Some("echo keep") }));
    }
}
