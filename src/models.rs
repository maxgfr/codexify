//! Read the native Codex catalog without inspecting authentication or prompts.
use crate::{codex_config, command, fsutil, paths::Paths};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const MAX_CATALOG_BYTES: u64 = 16 * 1024 * 1024;
const EFFORTS: &[&str] = &["minimal", "low", "medium", "high", "xhigh", "max", "ultra"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Selector<'a> {
    Quality,
    Balanced,
    Recommended,
    Family(&'a str),
}

pub const QUALITY_SELECTOR: &str = "auto:quality";
pub const BALANCED_SELECTOR: &str = "auto:balanced";

impl<'a> Selector<'a> {
    pub fn parse(value: &'a str) -> Option<Self> {
        match value {
            QUALITY_SELECTOR => Some(Self::Quality),
            BALANCED_SELECTOR => Some(Self::Balanced),
            "auto:recommended" => Some(Self::Recommended),
            _ => value
                .strip_prefix("auto:family:")
                .filter(|family| {
                    !family.is_empty()
                        && family
                            .chars()
                            .all(|character| character.is_ascii_alphanumeric())
                })
                .map(Self::Family),
        }
    }

    fn preferred_family(self) -> Option<&'a str> {
        match self {
            Self::Quality => Some("astra"),
            Self::Balanced => Some("sol"),
            Self::Recommended => None,
            Self::Family(family) => Some(family),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Effort {
    effort: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Upgrade {
    model: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Model {
    slug: String,
    visibility: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    priority: Option<i64>,
    #[serde(default)]
    supported_reasoning_levels: Vec<Effort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    default_reasoning_level: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    upgrade: Option<Upgrade>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    input_modalities: Option<Vec<String>>,
}

#[derive(Deserialize, Serialize)]
struct CatalogData {
    models: Vec<Model>,
}

#[derive(Deserialize, Serialize)]
struct RefreshCache {
    provider: String,
    catalog: CatalogData,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Configured,
    NativeCache,
    Refreshed,
    Bundled,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Configured => "configured catalog",
            Self::NativeCache => "Codex cache",
            Self::Refreshed => "Codexify refreshed catalog",
            Self::Bundled => "bundled Codex catalog (account availability unverified)",
        }
    }
}

pub struct Catalog {
    data: CatalogData,
    pub source: Source,
}

pub struct Resolved {
    pub model: String,
    pub effort: Option<String>,
}

struct Settings {
    provider: String,
    catalog: Option<PathBuf>,
}

impl Settings {
    fn load(paths: &Paths) -> Result<Self> {
        let doc = codex_config::load(paths).map_err(|_| {
            anyhow::anyhow!("could not read Codex configuration for model discovery")
        })?;
        let provider = doc
            .get("model_provider")
            .and_then(toml_edit::Item::as_str)
            .unwrap_or("openai")
            .to_owned();
        let catalog = doc
            .get("model_catalog_json")
            .and_then(toml_edit::Item::as_str)
            .map(|value| {
                if let Some(rest) = value.strip_prefix("~/") {
                    paths.home.join(rest)
                } else {
                    // User config paths are relative to the global Codex directory.
                    paths.codex.join(value)
                }
            });
        Ok(Self { provider, catalog })
    }
}

impl Catalog {
    pub fn load(paths: &Paths) -> Result<Self> {
        let settings = Settings::load(paths)?;
        if let Some(path) = &settings.catalog {
            return Self::read(path, Source::Configured)
                .context("configured model catalog is unavailable or invalid");
        }

        let native = paths.codex.join("models_cache.json");
        let refreshed = paths.state.join("models.json");
        let refresh_data = read_limited(&refreshed)
            .ok()
            .and_then(|raw| serde_json::from_slice::<RefreshCache>(&raw).ok())
            .filter(|cache| cache.provider == settings.provider)
            .and_then(|cache| Self::from_data(cache.catalog, Source::Refreshed).ok());

        // The native cache is only a safe default for the native provider.
        // A newer explicit refresh takes precedence until Codex updates its own cache.
        if settings.provider == "openai" {
            let use_refresh = refresh_data.is_some()
                && fs::metadata(&refreshed)
                    .and_then(|meta| meta.modified())
                    .ok()
                    > fs::metadata(&native).and_then(|meta| meta.modified()).ok();
            if use_refresh && let Some(catalog) = refresh_data {
                return Ok(catalog);
            }
            if let Ok(catalog) = Self::read(&native, Source::NativeCache) {
                return Ok(catalog);
            }
            if let Some(catalog) = refresh_data {
                return Ok(catalog);
            }
            let bytes = query_codex(paths, true, Duration::from_secs(3))?;
            return Self::decode(&bytes, Source::Bundled);
        }
        refresh_data
            .context("no catalog for the configured provider; run 'codexify models refresh'")
    }

    pub fn refresh(paths: &Paths) -> Result<Self> {
        let settings = Settings::load(paths)?;
        if let Some(path) = &settings.catalog {
            return Self::read(path, Source::Configured)
                .context("configured model catalog is unavailable or invalid");
        }
        let bytes = query_codex(paths, false, Duration::from_secs(10))?;
        let catalog = Self::decode(&bytes, Source::Refreshed)?;
        // Persist only picker-visible metadata, never the raw catalog or auth identity.
        let cache = RefreshCache {
            provider: settings.provider,
            catalog: CatalogData {
                models: catalog.data.models.clone(),
            },
        };
        fsutil::atomic_write(
            &paths.state.join("models.json"),
            &serde_json::to_vec_pretty(&cache)?,
            &paths.state,
        )?;
        Ok(catalog)
    }

    fn read(path: &Path, source: Source) -> Result<Self> {
        Self::decode(&read_limited(path)?, source)
    }

    fn decode(raw: &[u8], source: Source) -> Result<Self> {
        let data = serde_json::from_slice::<CatalogData>(raw)
            .map_err(|_| anyhow::anyhow!("Codex model catalog is invalid or unsupported"))?;
        Self::from_data(data, source)
    }

    fn from_data(mut data: CatalogData, source: Source) -> Result<Self> {
        data.models.retain(|model| {
            model.visibility == "list"
                && valid_slug(&model.slug)
                && model
                    .input_modalities
                    .as_ref()
                    .is_none_or(|modalities| modalities.iter().any(|kind| kind == "text"))
        });
        for model in &mut data.models {
            model
                .supported_reasoning_levels
                .retain(|level| EFFORTS.contains(&level.effort.as_str()));
            model.default_reasoning_level = model
                .default_reasoning_level
                .take()
                .filter(|level| EFFORTS.contains(&level.as_str()));
            model.upgrade = model
                .upgrade
                .take()
                .filter(|upgrade| valid_slug(&upgrade.model));
        }
        // Stable sort preserves Codex's order when priority is absent or equal.
        data.models
            .sort_by_key(|model| model.priority.unwrap_or(i64::MAX));
        if data.models.is_empty() {
            bail!("no picker-visible text models found in the Codex catalog");
        }
        Ok(Self { data, source })
    }

    pub fn resolve(&self, selector: Selector<'_>, desired: Option<&str>) -> Resolved {
        let current: Vec<&Model> = self
            .data
            .models
            .iter()
            .filter(|model| {
                model.upgrade.as_ref().is_none_or(|upgrade| {
                    !self
                        .data
                        .models
                        .iter()
                        .any(|candidate| candidate.slug == upgrade.model)
                })
            })
            .collect();
        let eligible: Vec<&Model> = if current.is_empty() {
            self.data.models.iter().collect()
        } else {
            current
        };
        let model = selector
            .preferred_family()
            .and_then(|family| {
                eligible.iter().copied().find(|model| {
                    model
                        .slug
                        .split(['-', '_', '.', '/', ':'])
                        .any(|part| part.eq_ignore_ascii_case(family))
                })
            })
            .unwrap_or(eligible[0]);
        let effort = desired.and_then(|requested| compatible_effort(model, requested));
        Resolved {
            model: model.slug.clone(),
            effort,
        }
    }

    pub fn print(&self) {
        println!("source = {}", self.source.as_str());
        println!("MODEL\tREASONING EFFORTS");
        for model in &self.data.models {
            let efforts = model
                .supported_reasoning_levels
                .iter()
                .map(|value| value.effort.as_str())
                .filter(|value| EFFORTS.contains(value))
                .collect::<Vec<_>>()
                .join(", ");
            println!(
                "{}\t{}",
                model.slug,
                if efforts.is_empty() {
                    "native"
                } else {
                    &efforts
                }
            );
        }
    }
}

fn compatible_effort(model: &Model, requested: &str) -> Option<String> {
    let wanted = EFFORTS.iter().position(|effort| *effort == requested)?;
    let supported = |effort: &&str| {
        model
            .supported_reasoning_levels
            .iter()
            .any(|level| level.effort == *effort)
            || (model.supported_reasoning_levels.is_empty()
                && model.default_reasoning_level.as_deref() == Some(*effort))
    };
    // Never silently increase reasoning cost. If there is no lower supported
    // effort, defer to the model's own default (no explicit override).
    EFFORTS[..=wanted]
        .iter()
        .rev()
        .find(|effort| supported(effort))
        .map(|effort| (*effort).to_owned())
}

pub fn valid_slug(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('-')
        && !value.starts_with("auto:")
        && value.chars().all(|character| {
            character.is_ascii_alphanumeric()
                || matches!(character, '-' | '_' | '.' | '/' | ':' | '@')
        })
}

fn read_limited(path: &Path) -> Result<Vec<u8>> {
    if !fs::metadata(path)?.is_file() {
        bail!("model catalog must be a regular file");
    }
    read_stream(File::open(path)?)
}

fn read_stream(file: File) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(MAX_CATALOG_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_CATALOG_BYTES {
        bail!("model catalog exceeds the supported size");
    }
    Ok(bytes)
}

// A failed read or timeout must never leave an auxiliary Codex process running.
struct DiscoveryChild(Child);

impl Drop for DiscoveryChild {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(Some(_))) {
            return;
        }
        #[cfg(unix)]
        unsafe {
            libc::kill(-(self.0.id() as i32), libc::SIGKILL);
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn query_codex(paths: &Paths, bundled: bool, timeout: Duration) -> Result<Vec<u8>> {
    let codex = command::find("codex")
        .context("codex was not found in PATH; install Codex or specify an explicit model")?;
    let mut output = tempfile::tempfile()?;
    let working = tempfile::tempdir()?;
    let mut process = Command::new(codex);
    process.args(["debug", "models"]);
    if bundled {
        process.arg("--bundled");
    }
    process
        .env("CODEX_HOME", std::path::absolute(&paths.codex)?)
        .current_dir(working.path())
        .stdin(Stdio::null())
        .stdout(output.try_clone()?)
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        process.process_group(0);
    }
    let mut child = DiscoveryChild(
        process
            .spawn()
            .context("could not launch Codex model discovery")?,
    );
    let start = Instant::now();
    loop {
        if let Some(status) = child.0.try_wait()? {
            if !status.success() {
                bail!(
                    "Codex model discovery failed; use 'codexify models refresh' or an explicit model"
                );
            }
            break;
        }
        if start.elapsed() >= timeout || output.metadata()?.len() > MAX_CATALOG_BYTES {
            bail!("Codex model discovery exceeded its time or size limit");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    output.seek(SeekFrom::Start(0))?;
    read_stream(output)
}

pub fn list(paths: &Paths) -> Result<()> {
    Catalog::load(paths)?.print();
    Ok(())
}

pub fn refresh(paths: &Paths) -> Result<()> {
    Catalog::refresh(paths)?.print();
    Ok(())
}
