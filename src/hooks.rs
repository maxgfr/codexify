use crate::command;
use serde_json::Value;

pub fn is_owned(handler: &Value, status: &str, args: &[&str]) -> bool {
    handler.get("type").and_then(Value::as_str) == Some("command")
        && handler.get("statusMessage").and_then(Value::as_str) == Some(status)
        && handler
            .get("command")
            .and_then(Value::as_str)
            .and_then(|line| shell_words::split(line).ok())
            .is_some_and(|words| {
                words.split_first().is_some_and(|(program, rest)| {
                    command::is_codexify_binary(program) && rest == args
                })
            })
}

pub fn remove_owned(root: &mut Value, event: &str, status: &str, args: &[&str]) -> bool {
    let Some(groups) = root
        .get_mut("hooks")
        .and_then(Value::as_object_mut)
        .and_then(|events| events.get_mut(event))
        .and_then(Value::as_array_mut)
    else {
        return false;
    };
    let mut changed = false;
    groups.retain_mut(|group| {
        let Some(handlers) = group.get_mut("hooks").and_then(Value::as_array_mut) else {
            return true;
        };
        let before = handlers.len();
        handlers.retain(|handler| !is_owned(handler, status, args));
        let removed = handlers.len() != before;
        changed |= removed;
        // Preserve unrelated empty groups and all surviving user handlers.
        !removed || !handlers.is_empty()
    });
    changed
}
