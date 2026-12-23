use crate::fsutil::{atomic_write, read_or_empty};
use crate::paths::Paths;
use crate::state::OriginalToml;
use anyhow::{Result, anyhow, bail};
use toml_edit::{DocumentMut, Item, Value};

pub fn load(paths: &Paths) -> Result<DocumentMut> {
    let raw = read_or_empty(&paths.config())?;
    if raw.trim().is_empty() {
        return Ok(DocumentMut::new());
    }
    parse(&raw, &paths.config().display().to_string())
}

/// The parser's own error repeats the line, which may hold a credential. This one
/// has the number of the line and what is wrong with it.
pub fn parse(raw: &str, name: &str) -> Result<DocumentMut> {
    raw.parse::<DocumentMut>().map_err(|error| {
        let line = error
            .span()
            .and_then(|span| raw.get(..span.start))
            .map(|before| format!(" at line {}", before.matches('\n').count() + 1))
            .unwrap_or_default();
        anyhow!("failed to parse {name}{line}: {}", error.message())
    })
}

/// A value as `capture` keeps it.
pub fn parse_captured(raw: &str) -> Result<DocumentMut> {
    parse(&format!("value ={raw}\n"), "a setting that was kept")
}

pub fn save(paths: &Paths, doc: &DocumentMut) -> Result<()> {
    atomic_write(&paths.config(), doc.to_string().as_bytes(), &paths.state)
}

pub fn capture(item: Option<&Item>, original: &mut OriginalToml) {
    if original.captured {
        return;
    }
    original.captured = true;
    original.value = item.map(ToString::to_string);
}

/// `capture` for a root key that may be removed, so its comments come back too.
pub fn capture_key(doc: &DocumentMut, key: &str, original: &mut OriginalToml) {
    if original.captured {
        return;
    }
    capture(doc.get(key), original);
    original.key_prefix = doc
        .key(key)
        .and_then(|key| key.leaf_decor().prefix()?.as_str())
        .map(str::to_owned);
}

pub fn restore_key(doc: &mut DocumentMut, key: &str, original: &mut OriginalToml) -> Result<()> {
    if !original.captured {
        return Ok(());
    }
    match original.value.take() {
        Some(raw) => {
            let parsed = parse_captured(&raw)?;
            let removed = doc.get(key).is_none();
            doc[key] = parsed["value"].clone();
            if let Some(prefix) = original.key_prefix.take().filter(|_| removed)
                && let Some(mut key) = doc.key_mut(key)
            {
                key.leaf_decor_mut().set_prefix(prefix);
            }
        }
        None => {
            doc.remove(key);
        }
    }
    *original = OriginalToml::default();
    Ok(())
}

pub fn restore_table_key(
    doc: &mut DocumentMut,
    table: &str,
    key: &str,
    original: &mut OriginalToml,
) -> Result<()> {
    if !original.captured {
        return Ok(());
    }
    if let Some(raw) = original.value.take() {
        let parsed = parse_captured(&raw)?;
        doc[table][key] = parsed["value"].clone();
    } else if let Some(target) = doc.get_mut(table).and_then(Item::as_table_like_mut) {
        target.remove(key);
    }
    original.captured = false;
    Ok(())
}

pub fn string_item(value: &str) -> Item {
    Item::Value(Value::from(value))
}

pub fn replace_value(target: &mut Item, mut value: Item) {
    if let (Some(old), Some(new)) = (target.as_value(), value.as_value_mut()) {
        *new.decor_mut() = old.decor().clone();
    }
    *target = value;
}

pub fn ensure_table(doc: &DocumentMut, key: &str) -> Result<()> {
    if doc.get(key).is_some_and(|item| !item.is_table_like()) {
        bail!("Codex config: {key} must be a table");
    }
    Ok(())
}
