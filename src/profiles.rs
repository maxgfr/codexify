use crate::codex_config;
use crate::fsutil::{atomic_write, ensure_replaceable, read_or_empty};
use crate::models::{self, Catalog, Selector, Source};
use crate::paths::Paths;
use crate::state::ManagedState;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::OsString;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Profile {
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct ProfileFile {
    #[serde(default)]
    pub profiles: BTreeMap<String, Profile>,
    // Track the last shipped values, not just the preset names. Manual edits
    // detach a preset automatically; an explicit profile add also detaches it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    managed_defaults: Option<BTreeMap<String, Profile>>,
}

impl ProfileFile {
    pub fn defaults() -> Self {
        let profiles = BTreeMap::from([
            (
                "balanced".to_owned(),
                Profile {
                    model: models::BALANCED_SELECTOR.to_owned(),
                    effort: Some("high".to_owned()),
                },
            ),
            (
                "fast".to_owned(),
                Profile {
                    model: models::BALANCED_SELECTOR.to_owned(),
                    effort: Some("medium".to_owned()),
                },
            ),
            (
                "quality".to_owned(),
                Profile {
                    model: models::QUALITY_SELECTOR.to_owned(),
                    effort: Some("xhigh".to_owned()),
                },
            ),
        ]);
        Self {
            managed_defaults: Some(profiles.clone()),
            profiles,
        }
    }

    pub fn load(paths: &Paths) -> Result<Self> {
        let raw = read_or_empty(&paths.profiles())?;
        if raw.trim().is_empty() {
            let defaults = Self::defaults();
            defaults.save(paths)?;
            return Ok(defaults);
        }
        let mut file: Self = toml::from_str(&raw).context("failed to parse profiles.toml")?;
        let before = file.clone();
        file.refresh_defaults();
        if file != before {
            file.save(paths)?;
        }
        Ok(file)
    }

    pub fn save(&self, paths: &Paths) -> Result<()> {
        let raw = read_or_empty(&paths.profiles())?;
        let mut doc = raw.parse::<toml_edit::DocumentMut>()?;
        let previous: Self = toml::from_str(&raw)?;
        if self.profiles != previous.profiles {
            for name in previous.profiles.keys() {
                if !self.profiles.contains_key(name)
                    && let Some(table) = doc
                        .get_mut("profiles")
                        .and_then(toml_edit::Item::as_table_like_mut)
                {
                    table.remove(name);
                }
            }
            for (name, profile) in &self.profiles {
                if previous.profiles.get(name) != Some(profile) {
                    let item = &mut doc["profiles"][name];
                    codex_config::replace_value(
                        &mut item["model"],
                        codex_config::string_item(&profile.model),
                    );
                    if let Some(effort) = &profile.effort {
                        codex_config::replace_value(
                            &mut item["effort"],
                            codex_config::string_item(effort),
                        );
                    } else if let Some(table) = item.as_table_like_mut() {
                        table.remove("effort");
                    }
                }
            }
            // A deliberately empty profiles table must survive a reload.
            if doc.get("profiles").is_none() {
                doc["profiles"] = toml_edit::Item::Table(toml_edit::Table::new());
            }
        }
        if self.managed_defaults != previous.managed_defaults {
            let mut table = toml_edit::Table::new();
            if let Some(defaults) = &self.managed_defaults {
                for (name, profile) in defaults {
                    let mut entry = toml_edit::Table::new();
                    entry["model"] = codex_config::string_item(&profile.model);
                    if let Some(effort) = &profile.effort {
                        entry["effort"] = codex_config::string_item(effort);
                    }
                    table[name] = toml_edit::Item::Table(entry);
                }
            }
            doc["managed_defaults"] = toml_edit::Item::Table(table);
        }
        atomic_write(&paths.profiles(), doc.to_string().as_bytes(), &paths.state)
    }

    fn refresh_defaults(&mut self) {
        let current = Self::defaults().profiles;
        let managed = self.managed_defaults.take().unwrap_or_else(|| {
            // Files from releases predating management metadata: migrate only
            // exact values shipped by Codexify, never arbitrary custom values.
            self.profiles
                .iter()
                .filter(|(name, profile)| {
                    current.get(*name) == Some(*profile) || is_legacy_default(name, profile)
                })
                .map(|(name, profile)| (name.clone(), profile.clone()))
                .collect()
        });
        let mut updated = BTreeMap::new();
        for (name, baseline) in managed {
            if self.profiles.get(&name) == Some(&baseline)
                && let Some(default) = current.get(&name)
            {
                self.profiles.insert(name.clone(), default.clone());
                updated.insert(name, default.clone());
            }
        }
        self.managed_defaults = Some(updated);
    }

    fn detach(&mut self, name: &str) {
        if let Some(managed) = &mut self.managed_defaults {
            managed.remove(name);
        }
    }
}

fn is_legacy_default(name: &str, profile: &Profile) -> bool {
    matches!(
        (name, profile.model.as_str(), profile.effort.as_deref()),
        (
            "quality",
            "gpt-5.6" | "gpt-5.6-terra" | "gpt-6-luna",
            Some("xhigh")
        ) | ("quality", "gpt-6.2-astra", Some("xhigh"))
            | ("balanced", "gpt-5.6" | "gpt-6-luna", Some("medium"))
            | ("balanced", "gpt-6.2-sol", Some("high"))
            | ("fast", "gpt-5.6-luna", Some("medium"))
            | ("fast", "gpt-6-luna", Some("low"))
            | ("fast", "gpt-6.2-sol", Some("medium"))
    )
}

pub fn use_target(paths: &Paths, target: &str, effort: Option<&str>) -> Result<()> {
    validate_model(target)?;
    if let Some(value) = effort {
        validate_effort(value)?;
    }
    let profiles = ProfileFile::load(paths)?;
    let selected = profiles.profiles.get(target);
    let model = selected.map_or(target, |profile| profile.model.as_str());
    let effort = effort.or_else(|| selected.and_then(|profile| profile.effort.as_deref()));
    let resolved = resolve_for_use(paths, model, effort)?;
    let model = resolved.model.as_str();
    let effort = resolved.effort.as_deref();

    let mut state = ManagedState::load(paths)?;
    let mut doc = codex_config::load(paths)?;
    codex_config::capture_key(&doc, "model", &mut state.model);
    codex_config::capture_key(&doc, "model_reasoning_effort", &mut state.effort);
    ensure_replaceable(&paths.config())?;
    state.save(paths)?;
    codex_config::replace_value(&mut doc["model"], codex_config::string_item(model));
    if let Some(value) = effort {
        codex_config::replace_value(
            &mut doc["model_reasoning_effort"],
            codex_config::string_item(value),
        );
    } else {
        doc.remove("model_reasoning_effort");
    }
    codex_config::save(paths, &doc)?;
    println!(
        "Using {model}{}",
        effort
            .map(|v| format!(" with {v} effort"))
            .unwrap_or_default()
    );
    Ok(())
}

pub fn use_profile(paths: &Paths, name: &str) -> Result<()> {
    let profiles = ProfileFile::load(paths)?;
    if !profiles.profiles.contains_key(name) {
        bail!("unknown profile '{name}'");
    }
    use_target(paths, name, None)
}

pub fn reset(paths: &Paths) -> Result<()> {
    let mut state = ManagedState::load(paths)?;
    if !state.model.captured && !state.effort.captured {
        println!("No managed model configuration to restore.");
        return Ok(());
    }
    let mut doc = codex_config::load(paths)?;
    codex_config::restore_key(&mut doc, "model", &mut state.model)?;
    codex_config::restore_key(&mut doc, "model_reasoning_effort", &mut state.effort)?;
    codex_config::save(paths, &doc)?;
    state.save(paths)?;
    println!("Restored Codex's native model configuration.");
    Ok(())
}

pub fn list(paths: &Paths) -> Result<()> {
    let profiles = ProfileFile::load(paths)?;
    let catalog = catalog_for_display(
        paths,
        profiles
            .profiles
            .values()
            .any(|profile| Selector::parse(&profile.model).is_some()),
    );
    for (name, profile) in profiles.profiles {
        let resolved = resolve_for_display(&profile, catalog.as_ref());
        println!(
            "{name}\t{}\t{}",
            resolved.model,
            resolved.effort.as_deref().unwrap_or("native")
        );
    }
    Ok(())
}

pub fn show(paths: &Paths, name: &str) -> Result<()> {
    let profiles = ProfileFile::load(paths)?;
    let profile = profiles
        .profiles
        .get(name)
        .with_context(|| format!("unknown profile '{name}'"))?;
    let catalog = catalog_for_display(paths, Selector::parse(&profile.model).is_some());
    let resolved = resolve_for_display(profile, catalog.as_ref());
    println!("name = {name}");
    println!("model = {}", resolved.model);
    println!(
        "effort = {}",
        resolved.effort.as_deref().unwrap_or("native")
    );
    if Selector::parse(&profile.model).is_some() {
        println!("selector = {}", profile.model);
        println!(
            "requested_effort = {}",
            profile.effort.as_deref().unwrap_or("native")
        );
        println!(
            "source = {}",
            catalog
                .as_ref()
                .map_or("unresolved", |catalog| catalog.source.as_str())
        );
    }
    Ok(())
}

pub fn add(paths: &Paths, name: &str, model: &str, effort: Option<&str>) -> Result<()> {
    validate_name(name, "profile")?;
    validate_model(model)?;
    if let Some(value) = effort {
        validate_effort(value)?;
    }
    let mut profiles = ProfileFile::load(paths)?;
    profiles.detach(name);
    profiles.profiles.insert(
        name.to_owned(),
        Profile {
            model: model.to_owned(),
            effort: effort.map(str::to_owned),
        },
    );
    profiles.save(paths)?;
    println!("Saved profile '{name}'.");
    Ok(())
}

pub fn remove(paths: &Paths, name: &str) -> Result<()> {
    let mut profiles = ProfileFile::load(paths)?;
    if profiles.profiles.remove(name).is_none() {
        bail!("unknown profile '{name}'");
    }
    profiles.detach(name);
    profiles.save(paths)?;
    println!("Removed profile '{name}'.");
    Ok(())
}

pub fn reset_profile(paths: &Paths, name: &str) -> Result<()> {
    let default = ProfileFile::defaults()
        .profiles
        .remove(name)
        .with_context(|| format!("'{name}' is not a built-in preset"))?;
    let mut profiles = ProfileFile::load(paths)?;
    profiles.profiles.insert(name.to_owned(), default.clone());
    profiles
        .managed_defaults
        .get_or_insert_with(BTreeMap::new)
        .insert(name.to_owned(), default);
    profiles.save(paths)?;
    println!("Restored managed default preset '{name}'.");
    Ok(())
}

/// Resolve and launch a profile for this invocation only. Config overrides
/// apply to both interactive and non-interactive Codex commands.
pub fn run_profile(paths: &Paths, name: &str, args: &[OsString]) -> Result<i32> {
    let profiles = ProfileFile::load(paths)?;
    let profile = profiles
        .profiles
        .get(name)
        .with_context(|| format!("unknown profile '{name}'"))?;
    let resolved = resolve_for_use(paths, &profile.model, profile.effort.as_deref())?;
    let mut forwarded = vec![
        OsString::from("-c"),
        OsString::from(format!(
            "model={}",
            toml_edit::Value::from(resolved.model.as_str())
        )),
    ];
    if let Some(effort) = &resolved.effort {
        forwarded.push("-c".into());
        forwarded.push(
            format!(
                "model_reasoning_effort={}",
                toml_edit::Value::from(effort.as_str())
            )
            .into(),
        );
    }
    forwarded.extend_from_slice(args);
    crate::launcher::run(paths, &forwarded, None)
}

fn resolve_for_use(paths: &Paths, model: &str, effort: Option<&str>) -> Result<Profile> {
    validate_model(model)?;
    if let Some(effort) = effort {
        validate_effort(effort)?;
    }
    if let Some(selector) = Selector::parse(model) {
        let catalog = Catalog::load(paths)
            .context("automatic model selection requires a Codex catalog; try 'codexify models refresh' or choose a model explicitly")?;
        if catalog.source == Source::Bundled {
            eprintln!("warning: using the bundled catalog; account availability is unverified");
        }
        let resolved = catalog.resolve(selector, effort);
        if resolved.effort.as_deref() != effort {
            eprintln!(
                "warning: requested reasoning effort '{}' unavailable; using '{}'",
                effort.unwrap_or("native"),
                resolved.effort.as_deref().unwrap_or("native")
            );
        }
        Ok(Profile {
            model: resolved.model,
            effort: resolved.effort,
        })
    } else {
        Ok(Profile {
            model: model.to_owned(),
            effort: effort.map(str::to_owned),
        })
    }
}

fn catalog_for_display(paths: &Paths, needed: bool) -> Option<Catalog> {
    if !needed {
        return None;
    }
    match Catalog::load(paths) {
        Ok(catalog) => {
            if catalog.source == Source::Bundled {
                eprintln!("warning: using the bundled catalog; account availability is unverified");
            }
            Some(catalog)
        }
        Err(_) => {
            eprintln!("warning: automatic models unresolved; run 'codexify models refresh'");
            None
        }
    }
}

fn resolve_for_display(profile: &Profile, catalog: Option<&Catalog>) -> Profile {
    if let (Some(selector), Some(catalog)) = (Selector::parse(&profile.model), catalog) {
        let resolved = catalog.resolve(selector, profile.effort.as_deref());
        Profile {
            model: resolved.model,
            effort: resolved.effort,
        }
    } else {
        profile.clone()
    }
}

fn validate_model(value: &str) -> Result<()> {
    if Selector::parse(value).is_none() && !models::valid_slug(value) {
        bail!(
            "invalid model or selector '{value}' (automatic selectors: auto:quality, auto:balanced, auto:recommended, auto:family:<name>)"
        );
    }
    Ok(())
}

fn validate_name(value: &str, label: &str) -> Result<()> {
    if value.is_empty()
        || !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        bail!("invalid {label} '{value}'");
    }
    Ok(())
}

fn validate_effort(value: &str) -> Result<()> {
    if !matches!(
        value,
        "minimal" | "low" | "medium" | "high" | "xhigh" | "max" | "ultra"
    ) {
        bail!(
            "invalid effort '{value}' (expected minimal, low, medium, high, xhigh, max, or ultra)"
        );
    }
    Ok(())
}
