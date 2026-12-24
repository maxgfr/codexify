use crate::codex_config;
use crate::command;
use crate::fsutil::{atomic_write, ensure_replaceable, read_or_empty};
use crate::hooks;
use crate::paths::Paths;
use crate::state::{ManagedState, OriginalToml};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use toml_edit::{Array, Item, Value as TomlValue};

const EVENTS: [&str; 2] = ["agent-turn-complete", "approval-requested"];
const METHOD: &str = "bel";
const CONDITION: &str = "always";
const STATUS_MESSAGE: &str = "Codexify Action Required notification";
const HOOK_ARGS: &[&str] = &["notify", "emit", "--source", "hook"];
const CALLBACK_ARGS: &[&str] = &["notify", "emit", "--source", "codex"];

pub fn on(paths: &Paths, executable: &std::path::Path) -> Result<()> {
    if !executable.is_absolute() || executable.to_string_lossy().contains('~') {
        bail!("Codexify notification callbacks require an absolute binary path");
    }
    let mut state = ManagedState::load(paths)?;
    let mut doc = codex_config::load(paths)?;
    codex_config::ensure_table(&doc, "tui")?;
    // Do not capture an orphaned Codexify callback as the user's previous callback.
    // One set since the last `notify on` is the user's too, and replaces the
    // callback captured then.
    let previous = doc.get("notify").filter(|item| !is_owned_callback(item));
    if !doc.get("notify").is_some_and(is_owned_callback) {
        state.notify = OriginalToml::default();
    }
    codex_config::capture(previous, &mut state.notify);
    if !state.tui_notifications.captured {
        state.tui_table_existed = doc.get("tui").is_some();
    }
    let current_tui = doc
        .get("tui")
        .and_then(|item| item.get("notifications"))
        .cloned();
    let current_method = doc
        .get("tui")
        .and_then(|item| item.get("notification_method"))
        .cloned();
    let current_condition = doc
        .get("tui")
        .and_then(|item| item.get("notification_condition"))
        .cloned();
    for (current, written, original) in [
        (&current_method, METHOD, &mut state.tui_notification_method),
        (
            &current_condition,
            CONDITION,
            &mut state.tui_notification_condition,
        ),
    ] {
        if current.as_ref().and_then(Item::as_str) != Some(written) {
            *original = OriginalToml::default();
        }
    }
    codex_config::capture(current_tui.as_ref(), &mut state.tui_notifications);
    codex_config::capture(current_method.as_ref(), &mut state.tui_notification_method);
    codex_config::capture(
        current_condition.as_ref(),
        &mut state.tui_notification_condition,
    );
    let hooks = build_hook_document(paths, executable)?;
    ensure_replaceable(&paths.config())?;
    ensure_replaceable(&paths.hooks())?;
    state.notifications_enabled = true;
    state.save(paths)?;

    let mut callback = Array::new();
    callback.push(executable.to_string_lossy().as_ref());
    callback.push("notify");
    callback.push("emit");
    callback.push("--source");
    callback.push("codex");
    codex_config::replace_value(&mut doc["notify"], Item::Value(TomlValue::Array(callback)));

    codex_config::replace_value(
        &mut doc["tui"]["notifications"],
        merged_notifications(current_tui.as_ref()),
    );
    codex_config::replace_value(
        &mut doc["tui"]["notification_method"],
        codex_config::string_item(METHOD),
    );
    codex_config::replace_value(
        &mut doc["tui"]["notification_condition"],
        codex_config::string_item(CONDITION),
    );
    codex_config::save(paths, &doc)?;
    write_hook_document(paths, &hooks)?;
    println!("Notifications enabled.");
    println!("Open /hooks in Codex and trust the new PermissionRequest hook if prompted.");
    Ok(())
}

fn merged_notifications(item: Option<&Item>) -> Item {
    if item.and_then(Item::as_bool) == Some(true) {
        return item.cloned().expect("the notifications item is present");
    }
    let mut result = item.and_then(Item::as_array).cloned().unwrap_or_default();
    for required in EVENTS {
        if !result.iter().any(|value| value.as_str() == Some(required)) {
            result.push(required);
        }
    }
    Item::Value(TomlValue::Array(result))
}

pub fn off(paths: &Paths) -> Result<()> {
    detach(paths)?;
    let mut state = ManagedState::load(paths)?;
    if let Some(restoring) = state.restoring.as_mut().filter(|it| it.notifications) {
        restoring.notifications = false;
        state.save(paths)?;
    }
    println!("Notifications disabled and previous callbacks restored.");
    Ok(())
}

/// `off`, without a word and without forgetting that a restore will need them.
pub(crate) fn detach(paths: &Paths) -> Result<()> {
    let mut state = ManagedState::load(paths)?;
    let mut doc = codex_config::load(paths)?;
    let changed = restore_config(&mut doc, &mut state)?;
    if changed {
        codex_config::save(paths, &doc)?;
    }
    remove_hook(paths)?;
    if changed || state.notifications_enabled {
        state.notifications_enabled = false;
        state.save(paths)?;
    }
    Ok(())
}

pub(crate) fn is_owned_callback(item: &Item) -> bool {
    let Some(array) = item.as_array() else {
        return false;
    };
    array.len() == CALLBACK_ARGS.len() + 1
        && array
            .get(0)
            .and_then(TomlValue::as_str)
            .is_some_and(command::is_codexify_binary)
        && array
            .iter()
            .skip(1)
            .zip(CALLBACK_ARGS)
            .all(|(value, arg)| value.as_str() == Some(*arg))
}

pub(crate) fn restore_config(
    doc: &mut toml_edit::DocumentMut,
    state: &mut ManagedState,
) -> Result<bool> {
    let captured = state.notify.captured
        || state.tui_notifications.captured
        || state.tui_notification_method.captured
        || state.tui_notification_condition.captured;
    let owned = doc.get("notify").is_some_and(is_owned_callback);
    if !captured && !owned {
        return Ok(false);
    }
    if state.tui_notifications.captured
        || state.tui_notification_method.captured
        || state.tui_notification_condition.captured
    {
        codex_config::ensure_table(doc, "tui")?;
    }
    // A value that is no longer the one Codexify wrote was changed since by the
    // user: it stays, and what was captured is out of date.
    if owned {
        if !state.notify.captured {
            doc.remove("notify");
        }
        codex_config::restore_key(doc, "notify", &mut state.notify)?;
    }
    if state.tui_notifications.captured {
        restore_notifications(doc, &mut state.tui_notifications)?;
    }
    for (key, written, original) in [
        (
            "notification_method",
            METHOD,
            &mut state.tui_notification_method,
        ),
        (
            "notification_condition",
            CONDITION,
            &mut state.tui_notification_condition,
        ),
    ] {
        let current = doc.get("tui").and_then(|tui| tui.get(key));
        if current.and_then(Item::as_str) == Some(written) {
            codex_config::restore_table_key(doc, "tui", key, original)?;
        }
    }
    state.notify = OriginalToml::default();
    state.tui_notifications = OriginalToml::default();
    state.tui_notification_method = OriginalToml::default();
    state.tui_notification_condition = OriginalToml::default();
    if captured
        && !state.tui_table_existed
        && doc
            .get("tui")
            .and_then(Item::as_table_like)
            .is_some_and(|table| table.is_empty())
    {
        doc.remove("tui");
    }
    Ok(true)
}

/// Give back the captured event list, or, when the user edited the list since,
/// take only Codexify's own events out of it.
fn restore_notifications(
    doc: &mut toml_edit::DocumentMut,
    original: &mut OriginalToml,
) -> Result<()> {
    let previous = match &original.value {
        Some(raw) => Some(
            codex_config::parse_captured(raw)?
                .remove("value")
                .context("captured notifications are empty")?,
        ),
        None => None,
    };
    let events = |item: &Item| -> Vec<String> {
        item.as_array().map_or_else(
            || vec![item.to_string().trim().to_owned()],
            |array| {
                array
                    .iter()
                    .map(|value| value.to_string().trim().to_owned())
                    .collect()
            },
        )
    };
    let Some(current) = doc.get("tui").and_then(|tui| tui.get("notifications")) else {
        return Ok(());
    };
    if events(current) == events(&merged_notifications(previous.as_ref())) {
        return codex_config::restore_table_key(doc, "tui", "notifications", original);
    }
    let kept: Vec<&str> = previous
        .as_ref()
        .and_then(Item::as_array)
        .into_iter()
        .flatten()
        .filter_map(TomlValue::as_str)
        .collect();
    if let Some(array) = doc["tui"]["notifications"].as_array_mut() {
        array.retain(|value| {
            value
                .as_str()
                .is_none_or(|event| !EVENTS.contains(&event) || kept.contains(&event))
        });
        if array.is_empty() && previous.is_none() {
            return codex_config::restore_table_key(doc, "tui", "notifications", original);
        }
    }
    Ok(())
}

pub fn status(paths: &Paths) -> Result<()> {
    let state = ManagedState::load(paths)?;
    let doc = codex_config::load(paths)?;
    let callback = doc
        .get("notify")
        .and_then(Item::as_array)
        .and_then(|array| array.get(0))
        .and_then(|value| value.as_str());
    let absolute = callback.is_some_and(|value| std::path::Path::new(value).is_absolute());
    let has_tilde = doc
        .get("notify")
        .is_some_and(|item| item.to_string().contains('~'));
    println!(
        "{}",
        if state.notifications_enabled {
            "on"
        } else {
            "off"
        }
    );
    println!("callback_absolute = {absolute}");
    println!("callback_contains_tilde = {has_tilde}");
    println!("permission_hook = {}", has_owned_hook(paths)?);
    let method = doc
        .get("tui")
        .and_then(|item| item.get("notification_method"))
        .and_then(Item::as_str)
        .unwrap_or("auto");
    let condition = doc
        .get("tui")
        .and_then(|item| item.get("notification_condition"))
        .and_then(Item::as_str)
        .unwrap_or("unfocused");
    println!("notification_method = {method}");
    println!("notification_condition = {condition}");
    Ok(())
}

pub fn test() -> Result<()> {
    deliver("Codexify", "Notifications are working")?;
    println!("Test notification sent.");
    Ok(())
}

pub fn emit(paths: &Paths, source: &str, payload_arg: Option<&str>) -> Result<()> {
    let payload = if let Some(raw) = payload_arg {
        raw.to_owned()
    } else {
        let mut raw = String::new();
        std::io::stdin().read_to_string(&mut raw)?;
        raw
    };
    let parsed: Value = serde_json::from_str(payload.trim()).unwrap_or_else(|_| json!({}));
    if is_subagent(&parsed) {
        return Ok(());
    }
    let (title, body) = if source == "hook" {
        let tool = parsed
            .get("tool_name")
            .and_then(Value::as_str)
            .unwrap_or("Codex");
        let description = parsed
            .pointer("/tool_input/description")
            .and_then(Value::as_str)
            .unwrap_or("Approval requested");
        ("Codex — Action Required", format!("{tool}: {description}"))
    } else {
        let body = parsed
            .get("last-assistant-message")
            .or_else(|| parsed.get("last_assistant_message"))
            .and_then(Value::as_str)
            .unwrap_or("Agent turn complete")
            .chars()
            .take(180)
            .collect();
        ("Codex", body)
    };
    let delivered = deliver(title, &body);
    if source == "codex" {
        chain_previous(paths, payload.trim());
    }
    delivered
}

fn is_subagent(payload: &Value) -> bool {
    payload.get("agent_id").is_some()
        || payload.get("subagent_id").is_some()
        || payload
            .get("is_subagent")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        || payload
            .get("hook_event_name")
            .and_then(Value::as_str)
            .is_some_and(|name| name.starts_with("Subagent"))
        || payload
            .get("transcript_path")
            .and_then(Value::as_str)
            .is_some_and(|path| path.contains("/subagents/"))
}

fn chain_previous(paths: &Paths, payload: &str) {
    let Ok(state) = ManagedState::load(paths) else {
        return;
    };
    let Some(raw) = state.notify.value else {
        return;
    };
    let Ok(wrapper) = codex_config::parse_captured(&raw) else {
        return;
    };
    let Some(array) = wrapper["value"].as_array() else {
        return;
    };
    let args: Vec<String> = array
        .iter()
        .filter_map(|value| value.as_str().map(str::to_owned))
        .collect();
    let Some((program, rest)) = args.split_first() else {
        return;
    };
    if command::is_codexify_binary(program) && rest == CALLBACK_ARGS {
        return;
    }
    let _ = Command::new(program)
        .args(rest)
        .arg(payload)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

pub fn deliver(title: &str, body: &str) -> Result<()> {
    let backend = detect_backend();
    let mut tty = OpenOptions::new().write(true).open("/dev/tty").ok();
    deliver_with(
        &backend,
        title,
        body,
        tty.as_mut().map(|tty| tty as &mut dyn Write),
        || native_notification(title, body),
    )
}

fn deliver_with(
    backend: &str,
    title: &str,
    body: &str,
    tty: Option<&mut dyn Write>,
    native_notification: impl FnOnce() -> Result<()>,
) -> Result<()> {
    if let (Some(bytes), Some(tty)) = (terminal_sequence(backend, title, body), tty)
        && tty.write_all(&bytes).and_then(|_| tty.flush()).is_ok()
        && terminal_sequence_includes_notification(backend)
    {
        return Ok(());
    }
    native_notification()
}

pub fn detect_backend() -> String {
    backend_for(
        std::env::var("TERM_PROGRAM").ok().as_deref(),
        std::env::var_os("KITTY_WINDOW_ID").is_some(),
    )
}

pub fn backend_for(term_program: Option<&str>, kitty: bool) -> String {
    if kitty {
        return "kitty".to_owned();
    }
    let term = term_program.unwrap_or_default().to_ascii_lowercase();
    if term.contains("ghostty") {
        "ghostty".to_owned()
    } else if term.contains("iterm") {
        "iterm2".to_owned()
    } else if term.contains("wezterm") {
        "wezterm".to_owned()
    } else if term.contains("apple_terminal") {
        "terminal.app".to_owned()
    } else {
        "native".to_owned()
    }
}

pub fn terminal_sequence(backend: &str, title: &str, body: &str) -> Option<Vec<u8>> {
    let title = sanitize(title);
    let body = sanitize(body);
    match backend {
        "ghostty" => Some(format!("\x07\x1b]777;notify;{title};{body}\x1b\\").into_bytes()),
        "iterm2" | "wezterm" => Some(format!("\x1b]9;{title}: {body}\x07").into_bytes()),
        "kitty" => Some(
            format!("\x1b]99;i=codexify:d=0;{title}\x1b\\\x1b]99;i=codexify:p=body;{body}\x1b\\")
                .into_bytes(),
        ),
        _ => Some(b"\x07".to_vec()),
    }
}

fn terminal_sequence_includes_notification(backend: &str) -> bool {
    matches!(backend, "iterm2" | "wezterm" | "kitty")
}

fn sanitize(value: &str) -> String {
    value
        .chars()
        .filter(|character| !character.is_control())
        .collect()
}

fn native_notification(title: &str, body: &str) -> Result<()> {
    if cfg!(target_os = "macos") {
        let (program, args) = native_command_spec("macos", false, title, body);
        let status = Command::new(program).args(args).status()?;
        if status.success() {
            return Ok(());
        }
    }
    if is_wsl() && command::find("powershell.exe").is_some() {
        let (program, args) = native_command_spec("linux", true, title, body);
        let status = Command::new(program).args(args).status()?;
        if status.success() {
            return Ok(());
        }
    }
    if let Some(notify_send) = command::find("notify-send") {
        let (_, args) = native_command_spec("linux", false, title, body);
        let status = Command::new(notify_send).args(args).status()?;
        if status.success() {
            return Ok(());
        }
    }
    bail!("no supported notification backend is available")
}

pub fn native_command_spec(
    platform: &str,
    wsl: bool,
    title: &str,
    body: &str,
) -> (String, Vec<String>) {
    if platform == "macos" {
        let script = format!(
            "display notification {} with title {}",
            apple_script_string(body),
            apple_script_string(title)
        );
        return ("osascript".to_owned(), vec!["-e".to_owned(), script]);
    }
    if wsl {
        let escaped_body = powershell_text(body);
        let escaped_title = powershell_text(title);
        let script = format!(
            "[void][System.Reflection.Assembly]::LoadWithPartialName('System.Windows.Forms'); [System.Windows.Forms.MessageBox]::Show('{escaped_body}','{escaped_title}')"
        );
        return (
            "powershell.exe".to_owned(),
            vec![
                "-NoProfile".to_owned(),
                "-NonInteractive".to_owned(),
                "-Command".to_owned(),
                script,
            ],
        );
    }
    (
        "notify-send".to_owned(),
        // A message may start with a dash: a Markdown list does.
        vec!["--".to_owned(), title.to_owned(), body.to_owned()],
    )
}

/// For a string between apostrophes. PowerShell takes the curly quotes for one too.
fn powershell_text(value: &str) -> String {
    let mut result = String::with_capacity(value.len());
    for character in value.chars() {
        result.push(character);
        if matches!(character, '\'' | '\u{2018}'..='\u{201b}') {
            result.push(character);
        }
    }
    result
}

fn apple_script_string(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

fn is_wsl() -> bool {
    std::env::var_os("WSL_DISTRO_NAME").is_some()
        || fs::read_to_string("/proc/version")
            .is_ok_and(|value| value.to_ascii_lowercase().contains("microsoft"))
}

fn build_hook_document(paths: &Paths, executable: &std::path::Path) -> Result<Value> {
    let mut root: Value = match read_or_empty(&paths.hooks())?.trim() {
        "" => json!({"hooks": {}}),
        raw => serde_json::from_str(raw)
            .with_context(|| format!("failed to parse {}", paths.hooks().display()))?,
    };
    remove_owned_from_json(&mut root);
    let events = root
        .as_object_mut()
        .context("hooks.json root must be an object")?
        .entry("hooks")
        .or_insert_with(|| json!({}));
    let permission = events
        .as_object_mut()
        .context("hooks must be an object")?
        .entry("PermissionRequest")
        .or_insert_with(|| json!([]));
    let array = permission
        .as_array_mut()
        .context("hooks.PermissionRequest must be an array")?;
    let executable_string = executable.to_string_lossy();
    let quoted = shell_words::quote(executable_string.as_ref());
    array.push(json!({
        "matcher": "*",
        "hooks": [{
            "type": "command",
            "command": format!("{quoted} notify emit --source hook"),
            "async": true,
            "timeout": 5,
            "statusMessage": STATUS_MESSAGE
        }]
    }));
    Ok(root)
}

fn write_hook_document(paths: &Paths, root: &Value) -> Result<()> {
    let mut bytes = serde_json::to_vec_pretty(root)?;
    bytes.push(b'\n');
    atomic_write(&paths.hooks(), &bytes, &paths.state)
}

pub fn remove_hook(paths: &Paths) -> Result<()> {
    let raw = read_or_empty(&paths.hooks())?;
    if raw.trim().is_empty() {
        return Ok(());
    }
    let mut root: Value = serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse {}", paths.hooks().display()))?;
    if !remove_owned_from_json(&mut root) {
        return Ok(());
    }
    let mut bytes = serde_json::to_vec_pretty(&root)?;
    bytes.push(b'\n');
    atomic_write(&paths.hooks(), &bytes, &paths.state)
}

pub(crate) fn remove_owned_from_json(root: &mut Value) -> bool {
    hooks::remove_owned(root, "PermissionRequest", STATUS_MESSAGE, HOOK_ARGS)
}

fn has_owned_hook(paths: &Paths) -> Result<bool> {
    let raw = read_or_empty(&paths.hooks())?;
    if raw.trim().is_empty() {
        return Ok(false);
    }
    let root: Value = serde_json::from_str(&raw)?;
    Ok(root
        .pointer("/hooks/PermissionRequest")
        .and_then(Value::as_array)
        .is_some_and(|groups| {
            groups.iter().any(|group| {
                group
                    .get("hooks")
                    .and_then(Value::as_array)
                    .is_some_and(|handlers| {
                        handlers
                            .iter()
                            .any(|handler| hooks::is_owned(handler, STATUS_MESSAGE, HOOK_ARGS))
                    })
            })
        }))
}

#[cfg(test)]
mod tests {
    use anyhow::Result;
    use std::cell::Cell;
    use std::io::{self, Write};

    use super::{
        backend_for, deliver_with, native_command_spec, terminal_sequence,
        terminal_sequence_includes_notification,
    };

    struct FailingWriter;

    impl Write for FailingWriter {
        fn write(&mut self, _buffer: &[u8]) -> io::Result<usize> {
            Err(io::Error::other("terminal disconnected"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn osc9_sequences_are_exact() {
        let expected = b"\x1b]9;Codex: Done\x07".to_vec();
        for backend in ["iterm2", "wezterm"] {
            assert_eq!(
                terminal_sequence(backend, "Codex", "Done"),
                Some(expected.clone())
            );
        }
    }

    #[test]
    fn ghostty_sequence_marks_the_tab_and_sends_a_desktop_notification() {
        // FR-002 Ghostty needs an independent BEL for tab attention; a BEL used
        // only as an OSC terminator does not ring the terminal bell.
        assert_eq!(
            terminal_sequence("ghostty", "Codex", "Done"),
            Some(b"\x07\x1b]777;notify;Codex;Done\x1b\\".to_vec())
        );
    }

    #[test]
    fn native_backends_still_receive_an_attention_bell() {
        // FR-002 PermissionRequest hooks may run without TERM_PROGRAM, but the
        // terminal must still receive BEL so its application badge is updated.
        for backend in ["native", "terminal.app"] {
            assert_eq!(
                terminal_sequence(backend, "Codex", "Done"),
                Some(b"\x07".to_vec())
            );
            assert!(!terminal_sequence_includes_notification(backend));
        }
    }

    #[test]
    fn terminal_protocols_do_not_duplicate_native_notifications() {
        // FR-002 These protocols already carry the desktop notification; only
        // BEL-only backends need the native notification fallback as well.
        for backend in ["iterm2", "wezterm", "kitty"] {
            assert!(terminal_sequence_includes_notification(backend));
        }
        assert!(!terminal_sequence_includes_notification("ghostty"));
    }

    #[test]
    fn native_backend_writes_bell_and_keeps_native_notification() -> Result<()> {
        // FR-002 A native fallback must both mark the terminal application and
        // preserve the desktop notification that alerted the user before.
        let mut tty = Vec::new();
        let native_calls = Cell::new(0);
        deliver_with("native", "Codex", "Done", Some(&mut tty), || {
            native_calls.set(native_calls.get() + 1);
            Ok(())
        })?;
        assert_eq!(tty, b"\x07");
        assert_eq!(native_calls.get(), 1);
        Ok(())
    }

    #[test]
    fn failed_terminal_write_falls_back_to_native_notification() -> Result<()> {
        // FR-002 A disappearing TTY must not suppress the native notification.
        let mut tty = FailingWriter;
        let native_calls = Cell::new(0);
        deliver_with("ghostty", "Codex", "Done", Some(&mut tty), || {
            native_calls.set(native_calls.get() + 1);
            Ok(())
        })?;
        assert_eq!(native_calls.get(), 1);
        Ok(())
    }

    #[test]
    fn ghostty_keeps_a_native_fallback_after_writing_osc777() -> Result<()> {
        // FR-002 Ghostty can accept OSC 777 without displaying a banner, so a
        // successful terminal write must not suppress the native fallback.
        let mut tty = Vec::new();
        let native_calls = Cell::new(0);
        deliver_with("ghostty", "Codex", "Done", Some(&mut tty), || {
            native_calls.set(native_calls.get() + 1);
            Ok(())
        })?;
        assert_eq!(tty, b"\x07\x1b]777;notify;Codex;Done\x1b\\");
        assert_eq!(native_calls.get(), 1);
        Ok(())
    }

    #[test]
    fn kitty_sequence_is_exact() {
        assert_eq!(
            terminal_sequence("kitty", "Codex", "Done"),
            Some(
                b"\x1b]99;i=codexify:d=0;Codex\x1b\\\x1b]99;i=codexify:p=body;Done\x1b\\".to_vec()
            )
        );
    }

    #[test]
    fn message_text_cannot_carry_terminal_controls() {
        // FR-002 the body quotes the model: ESC and BEL are not the only ways
        // out of a sequence, C1 controls (U+009C, U+009B) end or start one too.
        assert_eq!(
            terminal_sequence("wezterm", "Codex", "a\u{9c}\u{9b}31m\u{1b}[2J\tb\u{7f}é"),
            Some("\x1b]9;Codex: a31m[2Jbé\x07".as_bytes().to_vec())
        );
    }

    #[test]
    fn backend_detection_is_deterministic() {
        assert_eq!(backend_for(Some("ghostty"), false), "ghostty");
        assert_eq!(backend_for(Some("iTerm.app"), false), "iterm2");
        assert_eq!(backend_for(Some("WezTerm"), false), "wezterm");
        assert_eq!(backend_for(Some("Apple_Terminal"), false), "terminal.app");
        assert_eq!(backend_for(Some("anything"), true), "kitty");
    }

    #[test]
    fn a_curly_quote_does_not_end_a_powershell_string() {
        // FR-002 PowerShell reads each of these as an apostrophe, so what followed
        // one in a message of the model was run as a command.
        for quote in ['\'', '\u{2018}', '\u{2019}', '\u{201a}', '\u{201b}'] {
            let message = format!("It{quote}s done");
            let (_, args) = native_command_spec("linux", true, "Codex", &message);
            let doubled = format!("('It{quote}{quote}s done','Codex')");
            assert!(args[3].contains(&doubled), "{}", args[3]);
        }
    }

    #[test]
    fn os_backend_commands_are_exact() {
        assert_eq!(
            native_command_spec("macos", false, "Codex", "It's done"),
            (
                "osascript".to_owned(),
                vec![
                    "-e".to_owned(),
                    "display notification \"It's done\" with title \"Codex\"".to_owned()
                ]
            )
        );
        assert_eq!(
            native_command_spec("linux", false, "Codex", "- Done"),
            (
                "notify-send".to_owned(),
                vec!["--".to_owned(), "Codex".to_owned(), "- Done".to_owned()]
            )
        );
        let wsl = native_command_spec("linux", true, "Codex", "It's done");
        assert_eq!(wsl.0, "powershell.exe");
        assert_eq!(&wsl.1[..3], ["-NoProfile", "-NonInteractive", "-Command"]);
        assert!(wsl.1[3].contains("It''s done"));
    }
}
