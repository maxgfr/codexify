use crate::backup::RestoreMode;
use crate::fsutil::{atomic_write, read_or_empty};
use crate::paths::Paths;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct ManagedState {
    #[serde(default)]
    pub model: OriginalToml,
    #[serde(default)]
    pub effort: OriginalToml,
    #[serde(default)]
    pub notify: OriginalToml,
    #[serde(default)]
    pub tui_notifications: OriginalToml,
    #[serde(default)]
    pub tui_notification_method: OriginalToml,
    #[serde(default)]
    pub tui_notification_condition: OriginalToml,
    #[serde(default)]
    pub tui_table_existed: bool,
    #[serde(default)]
    pub notifications_enabled: bool,
    #[serde(default)]
    pub caffeine_mode: Option<String>,
    #[serde(default)]
    pub backup_auto: bool,
    #[serde(default)]
    pub backup_hooks: bool,
    /// Set while a restore replaces files; still there when it was interrupted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restoring: Option<Restoring>,
}

/// What an interrupted restore must know to finish.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Restoring {
    /// The next run goes on in this mode, whatever it is asked otherwise. One
    /// that is not known deletes nothing.
    #[serde(default = "additive")]
    pub mode: RestoreMode,
    /// The files it writes to before it moves them in place, in the Codex home
    #[serde(default)]
    pub temporary: Vec<String>,
    /// Notifications were on, and are detached meanwhile
    #[serde(default)]
    pub notifications: bool,
    /// Files that git excluded, which a half replaced `.gitignore` may not say
    #[serde(default)]
    pub excluded: BTreeSet<String>,
    /// The files it replaces or deletes, and the names of their copies: git may
    /// exclude one by the rules that are restored
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub copies: BTreeMap<String, String>,
}

fn additive() -> RestoreMode {
    RestoreMode::Additive
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct OriginalToml {
    pub captured: bool,
    pub value: Option<String>,
    /// Comments and blank lines above the key, which go away with it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_prefix: Option<String>,
}

impl ManagedState {
    pub fn load(paths: &Paths) -> Result<Self> {
        let raw = read_or_empty(&paths.state_file())?;
        if raw.is_empty() {
            return Ok(Self::default());
        }
        serde_json::from_str(&raw).context("failed to parse Codexify state")
    }

    pub fn save(&self, paths: &Paths) -> Result<()> {
        let mut bytes = serde_json::to_vec_pretty(self)?;
        bytes.push(b'\n');
        atomic_write(&paths.state_file(), &bytes, &paths.state)
    }
}

#[cfg(test)]
mod tests {
    use super::ManagedState;

    #[test]
    fn state_from_before_tui_backend_management_remains_readable() {
        let state: ManagedState = serde_json::from_str(
            r#"{
                "tui_notifications": {"captured": true, "value": "[\"agent-turn-complete\"]"},
                "notifications_enabled": true
            }"#,
        )
        .unwrap();

        assert!(!state.tui_notification_method.captured);
        assert!(!state.tui_notification_condition.captured);
        assert!(state.notifications_enabled);
    }
}
