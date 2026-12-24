use crate::codex_config;
use crate::command;
use crate::exclusions::{
    Exclusions, Files, Protection, RULE_FILE, Rules, directories, identity, path_from_git,
    read_rule_file, same_file, topmost,
};
use crate::fsutil::{
    atomic_write, atomic_write_through, backup_before_write, read_or_empty, temporary_name,
};
use crate::git::Git;
use crate::hooks;
use crate::notify;
use crate::paths::Paths;
use crate::state::{ManagedState, Restoring};
use anyhow::{Context, Result, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use walkdir::WalkDir;

const BACKUP_HOOK_STATUS: &str = "Codexify config backup";
const BACKUP_HOOK_ARGS: &[&str] = &["backup", "push", "--quiet", "--timeout", "5"];
const GIST_EXECUTABLES: &str = "codexify-executables.json";
const GIST_EMPTY_FILES: &str = "codexify-empty-files.json";
const HOME_TOKEN: &[u8] = b"$CODEXIFY_HOME$";
const ESCAPE_TOKEN: &[u8] = b"$CODEXIFY_ESCAPE$";

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    Repo,
    Gist,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum RestoreMode {
    Mirror,
    Additive,
}

impl RestoreMode {
    pub(crate) fn describe(&self) -> &'static str {
        match self {
            Self::Mirror => "mirror: files that the backup does not hold are deleted",
            Self::Additive => "additive: nothing is deleted",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct BackupConfig {
    pub backend: Backend,
    pub target: String,
    #[serde(default = "default_mode")]
    pub mode: RestoreMode,
}

fn default_mode() -> RestoreMode {
    RestoreMode::Mirror
}

const INTERRUPTED: &str = "a restore was interrupted, so this configuration is a mix of two; run \
     'codexify backup pull' again to finish it";

/// How the last push went. Automation is silent, so this is where it speaks.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct PushOutcome {
    #[serde(default)]
    pub last_push: Option<u64>,
    #[serde(default)]
    pub last_failure: Option<PushFailure>,
    /// What the last push left out because git ignores it.
    #[serde(default)]
    pub left_out: Vec<String>,
    /// Ignored files that an earlier push had published: the remote's history
    /// keeps them, so this is only cleared by configuring a backup again.
    #[serde(default)]
    pub exposed: BTreeSet<String>,
    #[serde(default)]
    pub gist: GistHistory,
}

/// What is known of the earlier versions of a gist. Each is a request of its own,
/// so it is made once.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct GistHistory {
    /// Every name in them
    #[serde(default)]
    names: BTreeSet<String>,
    /// The versions up to this one are in `names` or in `unchecked`
    #[serde(default)]
    seen: Option<String>,
    #[serde(default)]
    unchecked: Vec<String>,
    /// There are versions that could not even be listed
    #[serde(default)]
    unlisted: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PushFailure {
    pub at: u64,
    pub reason: String,
}

impl PushOutcome {
    pub fn load(paths: &Paths) -> Self {
        fs::read(paths.backup_outcome())
            .ok()
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .unwrap_or_default()
    }

    /// Best effort: failing to note an outcome must not change it.
    fn record(paths: &Paths, failure: Option<String>) {
        Self::update(paths, |outcome| match failure {
            None => {
                outcome.last_push = Some(now());
                outcome.last_failure = None;
            }
            Some(reason) => outcome.last_failure = Some(PushFailure { at: now(), reason }),
        });
    }

    fn update(paths: &Paths, change: impl FnOnce(&mut Self)) {
        let mut outcome = Self::load(paths);
        change(&mut outcome);
        let _ = tempfile::NamedTempFile::new_in(&paths.state)
            .ok()
            .and_then(|mut temp| {
                serde_json::to_writer(&mut temp, &outcome).ok()?;
                temp.persist(paths.backup_outcome()).ok()
            });
    }

    fn print_ignored(&self, target: &str) {
        if self.gist.unlisted || !self.gist.unchecked.is_empty() {
            println!(
                "Not checked for ignored files: {} of this gist. 'codexify backup push' checks \
                 them when GitHub answers.",
                if self.gist.unlisted {
                    "earlier versions".to_owned()
                } else {
                    format!("{} earlier version(s)", self.gist.unchecked.len())
                }
            );
        }
        if !self.left_out.is_empty() {
            println!("Not backed up, because git ignores it; it stays on this machine:");
            print_list(&self.left_out);
            println!("To back one up, un-ignore it in the .gitignore next to it.");
        }
        if !self.exposed.is_empty() {
            println!("WARNING: ignored files were published by an earlier backup:");
            print_list(&self.exposed);
            println!(
                "A push removes them from the current version, but not from the history of {}.",
                target_label(target)
            );
            println!(
                "Change every secret they hold. To erase them, delete that repository or gist and \
                 run 'codexify backup init' with a new one, which also ends this message."
            );
        }
    }
}

/// Ten names for a message.
fn some_of(names: &[String]) -> String {
    let more = names.len().saturating_sub(10);
    let mut result = names[..names.len() - more].join(", ");
    if more > 0 {
        result.push_str(&format!(" and {more} more"));
    }
    result
}

fn print_list<'a>(files: impl IntoIterator<Item = &'a String>) {
    let mut files = files.into_iter();
    for file in files.by_ref().take(10) {
        println!("  {file}");
    }
    let more = files.count();
    if more > 0 {
        println!("  and {more} more");
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

fn ago(at: u64) -> String {
    let (count, unit) = match now().saturating_sub(at) {
        0..60 => return "just now".to_owned(),
        seconds @ 60..3600 => (seconds / 60, "minute"),
        seconds @ 3600..86400 => (seconds / 3600, "hour"),
        seconds => (seconds / 86400, "day"),
    };
    format!("{count} {unit}{} ago", if count == 1 { "" } else { "s" })
}

struct BackupLock {
    _file: fs::File,
}

impl Drop for BackupLock {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            // Release explicitly, even if a freshly forked child still holds
            // an inherited descriptor until exec closes it.
            unsafe { libc::flock(self._file.as_raw_fd(), libc::LOCK_UN) };
        }
    }
}

fn backup_lock(paths: &Paths) -> Result<BackupLock> {
    fs::create_dir_all(&paths.state)?;
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(paths.state.join("backup.lock"))?;
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        // An advisory lock is released even if a bounded backup is killed.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(std::io::Error::last_os_error())
                .context("could not acquire backup lock (another backup may be running)");
        }
    }
    Ok(BackupLock { _file: file })
}

/// The lock, as soon as the operation that holds it is over.
fn backup_lock_within(paths: &Paths, limit: Duration) -> Result<BackupLock> {
    let start = Instant::now();
    loop {
        match backup_lock(paths) {
            Err(_) if start.elapsed() < limit => {
                std::thread::sleep(Duration::from_millis(50));
            }
            result => return result,
        }
    }
}

impl BackupConfig {
    pub fn load(paths: &Paths) -> Result<Self> {
        let raw = read_or_empty(&paths.backup_config())?;
        if raw.trim().is_empty() {
            bail!("backup is not configured; run 'codexify backup init repo|gist TARGET'");
        }
        toml::from_str(&raw).map_err(|_| anyhow::anyhow!("failed to parse backup.toml"))
    }

    pub fn save(&self, paths: &Paths) -> Result<()> {
        atomic_write(
            &paths.backup_config(),
            toml::to_string_pretty(self)?.as_bytes(),
            &paths.state,
        )
    }
}

pub fn init(paths: &Paths, backend: &str, target: &str, additive: bool) -> Result<()> {
    let backend = match backend {
        "repo" => Backend::Repo,
        "gist" => Backend::Gist,
        _ => bail!("backup backend must be 'repo' or 'gist'"),
    };
    if target.trim().is_empty() {
        bail!("backup target cannot be empty");
    }
    // After a push that is about to finish, which would report its success, or a
    // restore, for the new target
    let _lock = backup_lock_within(paths, Duration::from_secs(15))?;
    let target = if backend == Backend::Gist && target == "new" {
        create_secret_gist()?
    } else {
        target.to_owned()
    };
    let config = BackupConfig {
        backend,
        target,
        mode: if additive {
            RestoreMode::Additive
        } else {
            RestoreMode::Mirror
        },
    };
    config.save(paths)?;
    // This configuration is what the new backup starts from
    if let Some(restoring) = ManagedState::load(paths)?.restoring {
        finish_restore(paths, &restoring)?;
    }
    PushOutcome::update(paths, |outcome| *outcome = PushOutcome::default());
    println!("Backup configured ({}).", backend_name(&config.backend));
    Ok(())
}

pub fn status(paths: &Paths) -> Result<()> {
    let state = ManagedState::load(paths)?;
    match BackupConfig::load(paths) {
        Ok(config) => {
            println!("backend = {:?}", config.backend);
            println!("target = {}", target_label(&config.target));
            println!("mode = {:?}", config.mode);
            let outcome = PushOutcome::load(paths);
            println!(
                "last_push = {}",
                outcome.last_push.map_or_else(|| "never".to_owned(), ago)
            );
            if let Some(failure) = &outcome.last_failure {
                println!("last_failure = {} ({})", ago(failure.at), failure.reason);
            }
            outcome.print_ignored(&config.target);
        }
        Err(_) => println!("not configured"),
    }
    if let Some(restoring) = &state.restoring {
        println!("{INTERRUPTED} ({})", restoring.mode.describe());
    }
    println!("auto = {}", state.backup_auto);
    println!("hooks = {}", state.backup_hooks);
    Ok(())
}

fn backend_name(backend: &Backend) -> &'static str {
    match backend {
        Backend::Repo => "repo",
        Backend::Gist => "gist",
    }
}

fn target_label(target: &str) -> String {
    // Do not print userinfo or query credentials from an HTTP(S) Git URL.
    if let Some((scheme, rest)) = target.split_once("://") {
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        let authority = authority.rsplit('@').next().unwrap_or_default();
        let path = path.split(['?', '#']).next().unwrap_or_default();
        format!("{scheme}://{authority}/{path}")
    } else {
        target.to_owned()
    }
}

pub fn set_auto(paths: &Paths, enabled: bool) -> Result<()> {
    if enabled {
        let _ = BackupConfig::load(paths)?;
    }
    let mut state = ManagedState::load(paths)?;
    state.backup_auto = enabled;
    state.save(paths)?;
    println!(
        "Automatic launch-time backup {}.",
        if enabled { "enabled" } else { "disabled" }
    );
    Ok(())
}

pub fn set_hooks(paths: &Paths, executable: &Path, enabled: bool) -> Result<()> {
    if enabled {
        let _ = BackupConfig::load(paths)?;
        install_backup_hook(paths, executable)?;
    } else {
        remove_backup_hook(paths)?;
    }
    let mut state = ManagedState::load(paths)?;
    state.backup_hooks = enabled;
    state.save(paths)?;
    println!(
        "Backup hook {}.",
        if enabled { "enabled" } else { "disabled" }
    );
    Ok(())
}

pub fn off(paths: &Paths) -> Result<()> {
    set_auto(paths, false)?;
    let executable = std::env::current_exe()?;
    set_hooks(paths, &executable, false)?;
    println!("Backup automation is off; remote data was not changed.");
    Ok(())
}

pub fn push(paths: &Paths, quiet: bool, timeout_seconds: Option<u64>) -> Result<()> {
    if let Some(seconds) = timeout_seconds {
        arm_timeout(paths, seconds)?;
    }
    // The lock first, as `init` may be changing the target
    BackupConfig::load(paths)?;
    let _lock = backup_lock(paths)?;
    let config = BackupConfig::load(paths)?;
    let result = push_snapshot(paths, &config, timeout_seconds.is_some());
    // Or the watchdog could still report this push for the next target
    *FINISHED.lock().unwrap_or_else(PoisonError::into_inner) = true;
    PushOutcome::record(paths, result.as_ref().err().map(ToString::to_string));
    if !quiet {
        PushOutcome::load(paths).print_ignored(&config.target);
    }
    result?;
    if !quiet {
        println!("Backup pushed.");
    }
    Ok(())
}

fn push_snapshot(paths: &Paths, config: &BackupConfig, bounded: bool) -> Result<()> {
    if ManagedState::load(paths)?.restoring.is_some() {
        bail!("{INTERRUPTED}. Nothing was pushed");
    }
    let temp = tempfile::tempdir()?;
    let snapshot = temp.path().join("codex");
    let source = Source::read(paths)?;
    source.copy_to(&snapshot)?;
    PushOutcome::update(paths, |outcome| {
        outcome.left_out = topmost(&source.files, &source.excluded);
    });
    if source.files.is_empty() {
        bail!("no allow-listed files to back up; remote data was not changed");
    }
    if source.files.len() == source.excluded.len() {
        bail!(
            "git ignores every allow-listed file, so there is nothing to back up; remote data was \
             not changed. 'codexify backup status' names them"
        );
    }
    let secrets = source.unmentioned_secrets()?;
    if !secrets.is_empty() {
        for file in &secrets {
            eprintln!("{}: a name for secrets", file.display());
        }
        bail!(
            "backup blocked because no ignore rule mentions files that usually hold secrets: {}. \
             Add them to a .gitignore to keep them on this machine, or take each one back by its \
             name there, such as '!.env', to publish it",
            some_of(
                &secrets
                    .iter()
                    .map(|file| file.to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
            )
        );
    }
    let findings = scan_secrets(&snapshot)?;
    if !findings.is_empty() {
        for finding in findings {
            eprintln!(
                "{}:{}: {}",
                finding.file.display(),
                finding.line,
                finding.kind
            );
        }
        bail!("backup blocked because potential secrets were detected");
    }
    match config.backend {
        Backend::Repo => push_repo(&source, config, &snapshot, bounded),
        Backend::Gist => push_gist(&source, config, &snapshot, bounded),
    }
}

/// The allow-listed files of the Codex home, and those that git excludes.
struct Source<'a> {
    paths: &'a Paths,
    files: BTreeSet<PathBuf>,
    folders: BTreeSet<PathBuf>,
    exclusions: Exclusions,
    excluded: BTreeSet<PathBuf>,
}

impl<'a> Source<'a> {
    fn read(paths: &'a Paths) -> Result<Self> {
        let (files, folders) = allowed_entries(&paths.codex)?;
        let exclusions = Exclusions::new(paths, &files)?;
        let excluded = exclusions.now(&files, &Rules::new())?;
        Ok(Self {
            paths,
            files,
            folders,
            exclusions,
            excluded,
        })
    }

    /// The files to publish whose name says that they hold secrets. An ignore rule
    /// keeps them here, but nothing tells whether one is missing, so the user has to
    /// say it.
    fn unmentioned_secrets(&self) -> Result<BTreeSet<PathBuf>> {
        let mut names = BTreeSet::new();
        for file in self.files.difference(&self.excluded) {
            let name = file.file_name().unwrap_or_default().to_string_lossy();
            if is_name_for_secrets(&name) && !is_public_pem(&fs::read(self.paths.codex.join(file))?)
            {
                names.insert(file.clone());
            }
        }
        if !names.is_empty() {
            for file in self.exclusions.named_back(&names)? {
                names.remove(&file);
            }
        }
        Ok(names)
    }

    /// Copy what gets published, in its portable form.
    fn copy_to(&self, target: &Path) -> Result<()> {
        let paths = self.paths;
        fs::create_dir_all(target)?;
        for relative in self.files.difference(&self.excluded) {
            let source = paths.codex.join(relative);
            let mut bytes = fs::read(&source)?;
            if relative == Path::new("config.toml") {
                bytes = portable_config(paths, &bytes)?;
            } else if relative == Path::new("hooks.json") {
                bytes = portable_hooks(paths, &bytes)?;
            } else {
                bytes = encode_portable(&bytes, paths.home.to_string_lossy().as_bytes());
            }
            check_codex_file(relative, &bytes)?;
            let destination = write_new(target, relative, &bytes)?;
            if command::is_executable(&source) {
                make_executable(&destination)?;
            }
        }
        // `A/x` and `a/y` end up in one folder there, under one of its names
        let copied: BTreeSet<_> = allowed_files(target)?.into_iter().collect();
        if let Some(lost) = self
            .files
            .difference(&self.excluded)
            .find(|file| !copied.contains(*file))
        {
            bail!(one_file(lost, Path::new("a similar name"), target));
        }
        Ok(())
    }

    /// Note which files of the remote, or of its history, are excluded here. They
    /// need not exist on this machine any more. `remote_rules` gives the
    /// `.gitignore` of a directory that only the remote has.
    fn record_exposed(
        &self,
        published: impl Iterator<Item = String>,
        remote_rules: impl Fn(&Path) -> Result<Option<Vec<u8>>>,
    ) -> Result<()> {
        let (here, names): (BTreeSet<_>, BTreeSet<_>) = published
            .filter_map(|name| safe_relative(&name).ok())
            .filter(|name| !name.iter().any(|part| part.eq_ignore_ascii_case(".git")))
            .partition(|name| self.files.contains(name));
        let mut rules = Rules::new();
        for directory in directories(&names) {
            if !self.paths.codex.join(&directory).is_dir()
                && let Some(content) = remote_rules(&directory)?
            {
                rules.insert(directory, content);
            }
        }
        // On their own, or a `!` there would hide what is excluded here
        let mut exposed = self.exclusions.now(&names, &Rules::new())?;
        exposed.extend(self.exclusions.with(&names, &rules)?);
        exposed.extend(here.intersection(&self.excluded).cloned());
        if !exposed.is_empty() {
            PushOutcome::update(self.paths, |outcome| {
                outcome.exposed.extend(
                    exposed
                        .iter()
                        .map(|name| name.to_string_lossy().into_owned()),
                );
            });
        }
        Ok(())
    }
}

pub fn pull(paths: &Paths, yes: bool, additive_override: bool) -> Result<()> {
    BackupConfig::load(paths)?;
    let _lock = backup_lock(paths)?;
    let mut config = BackupConfig::load(paths)?;
    let interrupted = ManagedState::load(paths)?.restoring;
    if let Some(interrupted) = &interrupted {
        config.mode = interrupted.mode.clone();
    }
    if additive_override {
        config.mode = RestoreMode::Additive;
    }
    if interrupted.is_some() {
        println!(
            "Finishing the interrupted restore ({}).",
            config.mode.describe()
        );
    }
    let temp = tempfile::tempdir()?;
    let snapshot = temp.path().join("codex");
    let only_named = match config.backend {
        Backend::Repo => pull_repo(paths, &config, &snapshot)?,
        Backend::Gist => {
            pull_gist(&config, &snapshot)?;
            Vec::new()
        }
    };
    restore_snapshot(paths, &snapshot, &only_named, config.mode, yes)?;
    println!("Backup restored. Local Codexify hooks were reattached when enabled.");
    Ok(())
}

/// Copy what gets published to `target`, and name what git ignores instead.
pub fn collect_snapshot(paths: &Paths, target: &Path) -> Result<Vec<String>> {
    let source = Source::read(paths)?;
    source.copy_to(target)?;
    Ok(topmost(&source.files, &source.excluded))
}

/// Let everyone who may read the file run it, as `chmod +x` does.
fn make_executable(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(path)?.permissions().mode();
        fs::set_permissions(path, fs::Permissions::from_mode(mode | (mode & 0o444) >> 2))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn portable_config(paths: &Paths, bytes: &[u8]) -> Result<Vec<u8>> {
    let raw = String::from_utf8(bytes.to_vec()).context("config.toml is not UTF-8")?;
    let mut doc = codex_config::parse(&raw, "config.toml")?;
    let mut state = ManagedState::load(paths)?;
    notify::restore_config(&mut doc, &mut state)?;
    Ok(encode_portable(
        doc.to_string().as_bytes(),
        paths.home.to_string_lossy().as_bytes(),
    ))
}

fn portable_hooks(paths: &Paths, bytes: &[u8]) -> Result<Vec<u8>> {
    let mut value: Value = serde_json::from_slice(bytes)
        .map_err(|_| anyhow::anyhow!("invalid hooks.json; backup aborted"))?;
    strip_codexify_handlers(&mut value);
    let mut result = serde_json::to_vec_pretty(&value)?;
    result.push(b'\n');
    Ok(encode_portable(
        &result,
        paths.home.to_string_lossy().as_bytes(),
    ))
}

pub fn allowed_files(root: &Path) -> Result<Vec<PathBuf>> {
    Ok(allowed_entries(root)?.0.into_iter().collect())
}

/// The files that a backup may hold, and the folders where one can be.
fn allowed_entries(root: &Path) -> Result<(BTreeSet<PathBuf>, BTreeSet<PathBuf>)> {
    let mut result = BTreeSet::new();
    let mut folders = BTreeSet::from([PathBuf::new()]);
    for name in ["AGENTS.md", "config.toml", "hooks.json"] {
        if root
            .join(name)
            .symlink_metadata()
            .is_ok_and(|meta| meta.is_file())
        {
            result.insert(PathBuf::from(name));
        }
    }
    if root.is_dir() {
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            let name = entry.file_name();
            if entry.file_type()?.is_file() && name.to_string_lossy().ends_with(".config.toml") {
                result.insert(PathBuf::from(name));
            }
        }
    }
    for directory in ["hooks", "rules", "skills"] {
        let base = root.join(directory);
        if !base.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
            continue;
        }
        let entries = WalkDir::new(&base)
            .follow_links(false)
            .into_iter()
            .filter_entry(|entry| {
                // A checkout's own history (stored as an empty submodule by the
                // backup repository), installed dependencies, and the skills Codex
                // ships and updates itself.
                let name = entry.file_name();
                // `.GIT` is one too on a file system that ignores case.
                !name.eq_ignore_ascii_case(".git")
                    && name != "node_modules"
                    && entry.path() != root.join("skills/.system")
            });
        for entry in entries {
            let entry = entry?;
            let path = entry.path().strip_prefix(root)?.to_path_buf();
            if entry.file_type().is_file() {
                result.insert(path);
            } else if entry.file_type().is_dir() {
                folders.insert(path);
            }
        }
    }
    Ok((result, folders))
}

/// What Codex could not start with. Only its own files, which are at the top: one
/// in a skill may be a template, or anything else.
fn check_codex_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let name = path.to_string_lossy();
    if path.components().count() != 1 {
        return Ok(());
    }
    if name == "config.toml" || name.ends_with(".config.toml") {
        let raw = std::str::from_utf8(bytes).with_context(|| format!("{name} is not UTF-8"))?;
        if let Err(error) = codex_config::parse(raw, &name) {
            bail!("{error}, so nothing was changed");
        }
    } else if name == "hooks.json" && !serde_json::from_slice(bytes).is_ok_and(takes_hooks) {
        bail!("hooks.json is not valid, so nothing was changed");
    }
    Ok(())
}

/// Whether the handlers of Codexify can be added to this `hooks.json`.
fn takes_hooks(root: Value) -> bool {
    let events = match root.as_object().map(|root| root.get("hooks")) {
        Some(None) => return true,
        Some(Some(events)) => events.as_object(),
        None => None,
    };
    events.is_some_and(|events| {
        ["Stop", "PermissionRequest"]
            .iter()
            .all(|event| events.get(*event).is_none_or(Value::is_array))
    })
}

/// Whether a file with this name holds secrets by convention. The scan reads the
/// content, and a password alone on a line has no shape.
fn is_name_for_secrets(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    let is_model = || {
        name.split('.')
            .any(|part| matches!(part, "example" | "sample" | "template"))
    };
    let is_environment = name.starts_with(".env.") || name.ends_with(".env") || name == ".envrc";
    let extension = name.rsplit_once('.').map(|(_, extension)| extension);
    is_environment && !is_model()
        || matches!(
            extension,
            Some("pem" | "key" | "p12" | "pfx" | "ppk" | "jks" | "keystore" | "kdbx")
        )
        || matches!(
            &*name,
            "id_rsa"
                | "id_dsa"
                | "id_ecdsa"
                | "id_ecdsa_sk"
                | "id_ed25519"
                | "id_ed25519_sk"
                | ".netrc"
                | "_netrc"
                | ".pgpass"
                | ".htpasswd"
                | ".git-credentials"
        )
}

/// A certificate or a public key, which has the extensions of a private one.
fn is_public_pem(content: &[u8]) -> bool {
    let content = String::from_utf8_lossy(content);
    content.trim_start().starts_with("-----BEGIN ") && !content.contains("PRIVATE KEY")
}

#[derive(Clone, Debug)]
pub struct SecretFinding {
    pub file: PathBuf,
    pub line: usize,
    pub kind: &'static str,
}

pub fn scan_secrets(root: &Path) -> Result<Vec<SecretFinding>> {
    let patterns = [
        // Not the end of a word: "risk-assessment-and-mitigation"
        (
            Regex::new(r"(?:^|[^A-Za-z0-9])sk-[A-Za-z0-9_-]{20,}")?,
            "OpenAI API key",
        ),
        (Regex::new(r"hf_[A-Za-z0-9]{30,}")?, "Hugging Face token"),
        (
            Regex::new(r"gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}")?,
            "GitHub token",
        ),
        (Regex::new(r"glpat-[A-Za-z0-9_-]{20,}")?, "GitLab token"),
        (
            Regex::new(r"xox[abeoprs]-[A-Za-z0-9-]{10,}")?,
            "Slack token",
        ),
        (Regex::new(r"AIza[A-Za-z0-9_-]{35}")?, "Google API key"),
        (Regex::new(r"npm_[A-Za-z0-9]{36}")?, "npm token"),
        (Regex::new(r"AKIA[0-9A-Z]{16}")?, "AWS access key"),
        (
            Regex::new(r"-----BEGIN (?:[A-Z]+ )*PRIVATE KEY(?: BLOCK)?-----")?,
            "private key",
        ),
        // Headers and arguments of MCP servers. The digit tells a value from
        // prose such as "Bearer authentication-required" and from placeholders.
        (
            Regex::new(
                r"(?i)\bbearer\s+[A-Za-z_./+=-]*[0-9][A-Za-z0-9_./+=-]{15,}|\bbearer\s+[A-Za-z0-9_./+=-]{15,}[0-9]",
            )?,
            "bearer token",
        ),
        (
            Regex::new(
                r#"(?i)["']--?[a-z-]*(?:api-?key|token|secret|password)["']\s*,\s*["'][A-Za-z0-9_./+=-]*[0-9][A-Za-z0-9_./+=-]*["']"#,
            )?,
            "credential argument",
        ),
    ];
    let assignments = Assignments::new()?;
    let url_passwords = UrlPasswords::new()?;
    let mut findings = Vec::new();
    for entry in WalkDir::new(root).follow_links(false) {
        let entry = entry?;
        if !entry.file_type().is_file() {
            continue;
        }
        let bytes = fs::read(entry.path())?;
        let text = String::from_utf8_lossy(&bytes);
        for (index, line) in text.lines().enumerate() {
            for (regex, kind) in &patterns {
                if regex.is_match(line) {
                    findings.push(SecretFinding {
                        file: entry.path().strip_prefix(root)?.to_path_buf(),
                        line: index + 1,
                        kind,
                    });
                }
            }
            if assignments.found_in(line) {
                findings.push(SecretFinding {
                    file: entry.path().strip_prefix(root)?.to_path_buf(),
                    line: index + 1,
                    kind: "credential assignment",
                });
            }
            if url_passwords.found_in(line) {
                findings.push(SecretFinding {
                    file: entry.path().strip_prefix(root)?.to_path_buf(),
                    line: index + 1,
                    kind: "password in a URL",
                });
            }
        }
    }
    Ok(findings)
}

/// `password = "..."` and the like. Sixteen characters of the alphabet of tokens
/// are taken for a value, whatever comes next. One with other characters looks
/// the same as code, a path or a type, so it needs more: quotes or the place of
/// an environment variable, and a digit or a mark that those do not hold.
struct Assignments {
    plain: Regex,
    quoted: Regex,
    variable: Regex,
    reference: Regex,
    mark: Regex,
    bound: Regex,
    placeholder: Placeholder,
}

impl Assignments {
    fn new() -> Result<Self> {
        const NAME: &str = r#"(?i:api[_-]?key|token|secret|password)"#;
        Ok(Self {
            plain: Regex::new(&format!(
                r#"{NAME}['"]?\s*[=:]\s*['"]?([A-Za-z0-9_./+=-]{{16,}})([^\s'"`,;)>}}\]]*)"#
            ))?,
            quoted: Regex::new(&format!(
                r#"{NAME}['"]?\s*[=:]\s*(?:"([^\s"]{{16,}})"|'([^\s']{{16,}})')"#
            ))?,
            variable: Regex::new(
                r#"^\s*(?:export\s+)?[A-Z0-9_]*(?:API_?KEY|TOKEN|SECRET|PASSWORD)=([^\s"'`(){}<>\[\]]{16,})\s*$"#,
            )?,
            // An interpolation, a URL or the name of a secret elsewhere, a path,
            // a selector, an anchor in a document, an address, a pattern
            reference: Regex::new(concat!(
                r"^\$|\$[({]|\$[A-Z_]{3}|\{\{|%[({]|<[^>]*>|^[a-z][a-z0-9+.-]*:|^[@#/.~*^\[(]|",
                r"^[\w./-]*[./][\w./-]*#|^[\w.+-]+@[\w-]+(?:\.[\w-]+)+$|",
                r"\[[^\]]*\]|\([^)]*\)|\\[dswb]|\{[0-9,]+\}",
            ))?,
            mark: Regex::new(r"[0-9]|[A-Za-z][!^~]+[A-Za-z]|^[!&]")?,
            // `:has-password="!form.password.value"` in a template. The value alone
            // could be a password, so it takes the mark of an expression before it.
            bound: Regex::new(
                r#"(?:^|\s)(?:[:@]|v-)[\w:.@-]*=(?:"!+[A-Za-z_$][\w$.?]*"|'!+[A-Za-z_$][\w$.?]*')"#,
            )?,
            placeholder: Placeholder::new()?,
        })
    }

    fn found_in(&self, line: &str) -> bool {
        self.plain
            .captures_iter(line)
            .any(|parts| !parts[2].is_empty() || !self.placeholder.is_match(&parts[1]))
            || self
                .quoted
                .captures_iter(&self.bound.replace_all(line, " "))
                .chain(self.variable.captures_iter(line))
                .filter_map(|parts| parts.iter().skip(1).flatten().next())
                .map(|value| value.as_str())
                .any(|value| {
                    self.mark.is_match(value)
                        && !self.reference.is_match(value)
                        && !self.placeholder.is_match(value)
                })
    }
}

/// A value that says itself that it is none: "YOUR_GITHUB_TOKEN". All of it has
/// to, as a passphrase may hold any word, "example" included. So it is made of the
/// words of such texts, one of which gives it away, or it is "your", what the
/// credential is for, and what it is.
struct Placeholder {
    telling: Regex,
    words: Regex,
    yours: Regex,
}

impl Placeholder {
    fn new() -> Result<Self> {
        const KIND: &str = "token|key|secret|password|passphrase|credentials?|value|id";
        Ok(Self {
            telling: Regex::new(concat!(
                r"(?i)(?:^|[-_.])(?:your|placeholder|redacted|example|change[-_]?(?:me|this|it)|",
                r"replace[-_]?(?:me|this|it|with)|(?:insert|enter|paste|put)[-_].*[-_]here|",
                r"x{4,})(?:$|[-_.])|^[xX*._-]+$",
            ))?,
            words: Regex::new(&format!(
                r"(?i)^(?:(?:{KIND}|your|my|the|an?|this|it|me|with|in|here|goes|please|{}|{}|{})(?:[-_.]+|$))+$|^[xX*._-]+$",
                "placeholder|redacted|example|sample|dummy|fake|test|real|actual|own|new|x{4,}",
                "(?:change|replace)(?:me|this|it)?|insert|enter|paste|put|add|set|fill",
                "api|apikey|access|auth|bearer|client|user|account|private|public|secure|strong",
            ))?,
            yours: Regex::new(&format!(
                r"(?i)^(?:(?:replace[-_]with|insert|enter|paste|put)[-_])?your(?:[-_.][a-z]+){{0,3}}[-_.](?:{KIND})(?:[-_](?:goes[-_])?here)?$",
            ))?,
        })
    }

    fn is_match(&self, value: &str) -> bool {
        self.telling.is_match(value) && self.words.is_match(value) || self.yours.is_match(value)
    }
}

/// `scheme://user:password@host`, as in `DATABASE_URL`. Documentation is full of
/// them, so three kinds pass: a variable or a placeholder, a stand-in word such
/// as "password", and a server on this machine or on example.com. A variable for
/// the server alone does not make the password one.
struct UrlPasswords {
    placeholder: Placeholder,
    url: Regex,
    stand_in: Regex,
    harmless_host: Regex,
}

impl UrlPasswords {
    fn new() -> Result<Self> {
        Ok(Self {
            placeholder: Placeholder::new()?,
            url: Regex::new(
                r#"[A-Za-z][A-Za-z0-9+.-]*://[^\s/@:"'`<>\[\]]*:([^\s/@"'`<>]+)@([^\s/"'`<>]+)"#,
            )?,
            stand_in: Regex::new(concat!(
                r"(?i)^(?:\$[({a-z_].*|\{.*|%[({s].*|\*+|x+|\.+|…|",
                r"(?:(?:your|my|the|some|db)[-_]?)?(?:password|passwd|passw|pass|pwd|pw|secret|token|key)|",
                r"change[-_]?(?:me|it)|example|placeholder|redacted|user|username|postgres|root|admin|guest|test)$",
            ))?,
            harmless_host: Regex::new(concat!(
                r"(?i)^(?:localhost|127\.[0-9.]+|0\.0\.0\.0|(?:[a-z0-9-]+\.)*example(?:\.[a-z]+)?|",
                r"host|hostname|sha256)(?::[^:]*)?(?:[?#,].*)?$",
            ))?,
        })
    }

    fn found_in(&self, line: &str) -> bool {
        self.url.captures_iter(line).any(|parts| {
            !self.stand_in.is_match(&parts[1])
                && !self.placeholder.is_match(&parts[1])
                && !self.harmless_host.is_match(&parts[2])
        })
    }
}

fn push_repo(source: &Source, config: &BackupConfig, snapshot: &Path, bounded: bool) -> Result<()> {
    let git = prepare_repo(source.paths, &config.target, true, bounded)?;
    let destination = git.work().join("codex");
    if git.succeeds(&["rev-parse", "--verify", "--quiet", "HEAD"])? {
        // Every name in the history, then the current ones, for what came in
        // with a merge
        let mut published = git.bytes(&[
            "log",
            "--format=",
            "--name-only",
            "--no-renames",
            "-z",
            "HEAD",
            "--",
            "codex",
        ])?;
        published.push(0);
        published.extend(git.bytes(&["ls-files", "-z", "--", "codex"])?);
        source.record_exposed(
            published.split(|byte| *byte == 0).filter_map(|name| {
                Some(
                    String::from_utf8_lossy(name)
                        .strip_prefix("codex/")?
                        .to_owned(),
                )
            }),
            |directory| read_rule_file(&destination.join(directory).join(RULE_FILE)),
        )?;
    }
    if destination.exists() {
        fs::remove_dir_all(&destination)?;
    }
    copy_tree(snapshot, &destination)?;
    // From an empty index, so that a name has the case it has here, and git's
    // rules apply to the files the remote has already. Never `--force`: an ignore
    // rule may be all that stands between a .env and the remote.
    let unstage = |path| {
        git.run(&[
            "rm",
            "-r",
            "--cached",
            "--quiet",
            "--ignore-unmatch",
            "--",
            path,
        ])
    };
    unstage("codex")?;
    // The rules of the Codex home are not backed up, but one of them may take
    // back a global one
    let home_rules = destination.join(RULE_FILE);
    let own_rules = source.paths.codex.join(RULE_FILE);
    if !own_rules.is_symlink()
        && let Some(rules) = read_rule_file(&own_rules)?
    {
        fs::write(&home_rules, rules)?;
    }
    git.run(&["add", "--all"])?;
    if home_rules.exists() {
        unstage("codex/.gitignore")?;
        fs::remove_file(&home_rules)?;
    }
    let unfaithful = unfaithful_in_index(&git, snapshot)?;
    if !unfaithful.is_empty() {
        bail!(
            "git did not take {} as in this configuration, so the backup would not be complete and \
             nothing was pushed: {}. An ignore rule about a folder named 'codex' is the usual \
             cause: anchor it to its own repository, or un-ignore these files",
            if unfaithful.len() == 1 {
                "a file"
            } else {
                "some files"
            },
            some_of(&unfaithful)
        );
    }
    if !git.succeeds(&["diff", "--cached", "--quiet"])? {
        git.commit("chore: update Codex backup")?;
    }
    // The remote's state plus at most this commit: see `prepare_repo`
    git.transfer(&["push", "origin", "HEAD"])
}

/// The files that are not staged as the snapshot has them.
fn unfaithful_in_index(git: &Git, snapshot: &Path) -> Result<Vec<String>> {
    let mut wrong = BTreeSet::new();
    // The mode and the object, by the file a name leads to: git may spell an
    // accented one differently
    let mut staged = BTreeMap::new();
    for entry in git
        .bytes(&["ls-files", "--stage", "-z", "--", "codex"])?
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
    {
        // "MODE OBJECT STAGE\tcodex/NAME"
        let tab = entry.iter().position(|byte| *byte == b'\t');
        let (fields, name) = entry.split_at(tab.context("git ls-files gave an unknown entry")?);
        let fields = String::from_utf8_lossy(fields).into_owned();
        let name = path_from_git(&name[1..])?
            .strip_prefix("codex")?
            .to_path_buf();
        match fs::canonicalize(snapshot.join(&name)) {
            Ok(file) => {
                staged.insert(file, fields);
            }
            Err(_) => {
                wrong.insert(name.to_string_lossy().into_owned());
            }
        }
    }
    let files = allowed_files(snapshot)?;
    // Few enough for the length of a command line
    for files in files.chunks(200) {
        let args = ["hash-object", "--no-filters", "--"];
        let mut command = git.command(&args);
        command.args(files.iter().map(|file| snapshot.join(file)));
        let objects = command::checked_output(command, &args)?;
        let mut objects = objects.lines();
        for file in files {
            let object = objects.next().context("git hash-object gave no name")?;
            let mode = if cfg!(unix) && command::is_executable(&snapshot.join(file)) {
                "100755"
            } else {
                "100644"
            };
            let found = staged.get(&fs::canonicalize(snapshot.join(file))?);
            if found != Some(&format!("{mode} {object} 0")) {
                wrong.insert(file.to_string_lossy().into_owned());
            }
        }
    }
    Ok(wrong.into_iter().collect())
}

/// Make the snapshot, and give the directories that the backup has only a name
/// for: 0.4.0 recorded a skill that is a checkout as a submodule.
fn pull_repo(paths: &Paths, config: &BackupConfig, snapshot: &Path) -> Result<Vec<PathBuf>> {
    let git = prepare_repo(paths, &config.target, false, false)?;
    let source = git.work().join("codex");
    if !source
        .symlink_metadata()
        .is_ok_and(|metadata| metadata.is_dir())
    {
        bail!("remote repository does not contain a codex/ snapshot");
    }
    copy_tree(&source, snapshot)?;
    let entries = git.bytes(&["ls-files", "--stage", "-z", "--", "."])?;
    let names = |mode: &'static [u8]| {
        entries
            .split(|byte| *byte == 0)
            .filter(move |entry| entry.starts_with(mode))
            .filter_map(|entry| entry.splitn(2, |byte| *byte == b'\t').nth(1))
            .filter_map(|name| path_from_git(name).ok())
            .filter_map(|name| Some(name.strip_prefix("codex").ok()?.to_path_buf()))
    };
    // Regular files, and no submodule
    refuse_names_that_meet(&source, names(b"100"))?;
    Ok(names(b"160").collect())
}

fn one_file(one: &Path, other: &Path, root: &Path) -> String {
    format!(
        "two files would be one in {}, so nothing was changed: {} and {}. Rename one of them \
         where it comes from, or use a folder that tells such names apart",
        root.display(),
        one.display(),
        other.display()
    )
}

/// Create a file in a tree that is being made, where each name must be new.
fn write_new(root: &Path, relative: &Path, bytes: &[u8]) -> Result<PathBuf> {
    let path = root.join(relative);
    let folder = path.parent().context("a file needs a folder")?;
    let error = match fs::create_dir_all(folder).and_then(|()| fs::File::create_new(&path)) {
        Ok(mut file) => {
            file.write_all(bytes)?;
            return Ok(path);
        }
        Err(error) => error,
    };
    // Its place may be taken, or a file may be where it needs a folder
    let taken = path
        .ancestors()
        .find(|place| place.symlink_metadata().is_ok())
        .filter(|place| *place == path || place.is_file());
    if let Some(place) = taken {
        let other = WalkDir::new(root)
            .into_iter()
            .flatten()
            .find(|entry| same_file(entry.path(), place))
            .and_then(|entry| Some(entry.path().strip_prefix(root).ok()?.to_path_buf()))
            .unwrap_or_default();
        bail!(one_file(&other, relative, root))
    }
    Err(error).with_context(|| format!("cannot create {}", path.display()))
}

/// Two names of the backup may be one file here, such as `File` and `file` on
/// macOS. One would be lost, and then disappear from the backup too. So would
/// `File` next to `file/data`: git leaves only the last one it wrote.
fn refuse_names_that_meet(root: &Path, names: impl Iterator<Item = PathBuf>) -> Result<()> {
    let names: Vec<_> = names.collect();
    let mut files = BTreeMap::new();
    for name in &names {
        let path = root.join(name);
        if !path.symlink_metadata().is_ok_and(|meta| meta.is_file()) {
            let lower = |name: &Path| PathBuf::from(name.to_string_lossy().to_lowercase());
            let other = names.iter().find(|other| {
                let (one, other) = (lower(name), lower(other));
                one != other && (one.starts_with(&other) || other.starts_with(&one))
            });
            let other = other.map_or(Path::new("a similar name"), PathBuf::as_path);
            bail!(one_file(name, other, root));
        }
        if let Some(other) = files.insert(fs::canonicalize(&path)?, name.clone())
            && other != *name
        {
            bail!(one_file(&other, name, root));
        }
    }
    Ok(())
}

/// Bring the cache to the state of the remote, whatever an earlier run left in
/// it: the watchdog may have killed that one at any point. A push never builds
/// on a commit that did not get out, which may hold a file excluded since.
fn prepare_repo(paths: &Paths, target: &str, for_push: bool, bounded: bool) -> Result<Git> {
    let program = command::find("git").context("git was not found in PATH")?;
    let git = Git::new(program.clone(), paths.state.join("backup-repo"), bounded);
    if git.work().join(".git").is_dir() && synchronize_cache(&git, target, for_push)? {
        return Ok(git);
    }
    // Next to the other one, which a machine that is offline still needs
    let clone = Git::new(program, paths.state.join("backup-repo.new"), bounded);
    fs::create_dir_all(&paths.state)?;
    if clone.work().exists() {
        fs::remove_dir_all(clone.work())?;
    }
    let work = clone.work().to_string_lossy().into_owned();
    clone.transfer(&["clone", "--no-checkout", "--", target, &work])?;
    keep_bytes_and_privacy(clone.work())?;
    if clone.succeeds(&["rev-parse", "--verify", "--quiet", "HEAD"])? {
        clone.run(&["reset", "--hard", "--quiet"])?;
    }
    if git.work().exists() {
        fs::remove_dir_all(git.work())?;
    }
    fs::rename(clone.work(), git.work())?;
    Ok(git)
}

/// Whether the cache could be brought to the state of the remote. If not, it is
/// for another remote, the remote has no such branch any more, or an earlier run
/// was killed while it made it: a new clone answers all of these.
fn synchronize_cache(git: &Git, target: &str, for_push: bool) -> Result<bool> {
    remove_stale_locks(&git.work().join(".git"));
    if !git
        .output(&["remote", "get-url", "origin"])
        .is_ok_and(|remote| remote == target)
    {
        return Ok(false);
    }
    keep_bytes_and_privacy(git.work())?;
    let Ok(branch) = git.output(&["symbolic-ref", "--short", "HEAD"]) else {
        return Ok(false);
    };
    let remote_ref = format!("refs/remotes/origin/{branch}");
    let has_commits = git.succeeds(&["rev-parse", "--verify", "--quiet", "HEAD"])?;
    // The next push takes a new snapshot, so a commit that never got out is
    // worth nothing to it. A restore must not guess.
    let must_keep = || -> Result<bool> {
        Ok(!for_push
            && has_commits
            && !git.succeeds(&["merge-base", "--is-ancestor", "HEAD", &remote_ref])?)
    };
    if let Err(error) = git.transfer(&["fetch", "--prune", "origin"]) {
        return if must_keep()? { Err(error) } else { Ok(false) };
    }
    if git.succeeds(&["show-ref", "--verify", "--quiet", &remote_ref])? {
        if must_keep()? {
            bail!("local backup cache has unpushed commits; push before restoring");
        }
        return Ok(git
            .run(&["reset", "--hard", "--quiet", &remote_ref])
            .and_then(|()| git.run(&["clean", "-ffdxq"]))
            .is_ok());
    }
    if !for_push && has_commits {
        bail!("remote backup branch is missing; cannot safely synchronize the cache");
    }
    Ok(false)
}

/// The cache is read by nobody but Codexify, and a `.gitattributes` in a skill
/// must not convert line endings or call a filter: this file outranks it.
fn keep_bytes_and_privacy(work: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(work, fs::Permissions::from_mode(0o700))?;
    }
    let info = work.join(".git/info");
    fs::create_dir_all(&info)?;
    fs::write(
        info.join("attributes"),
        "* -text -eol -filter -ident -working-tree-encoding\n",
    )?;
    Ok(())
}

/// The backup lock is held, so no Git process of ours is alive to own these.
fn remove_stale_locks(git_directory: &Path) {
    if cfg!(not(unix)) {
        return;
    }
    for entry in WalkDir::new(git_directory)
        .into_iter()
        .filter_entry(|entry| entry.file_name() != "objects")
        .flatten()
    {
        if entry.file_type().is_file() && entry.path().extension().is_some_and(|ext| ext == "lock")
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// The names in every version of the gist that could be read. An automatic push
/// has a few seconds and makes no request for this: what it leaves is reported,
/// and the next push by hand goes on with it.
fn names_in_history(
    paths: &Paths,
    gh: &Path,
    target: &str,
    gist: &Value,
    manifest: &BTreeMap<String, String>,
    bounded: bool,
) -> BTreeSet<String> {
    const PAGE: usize = 100;
    const VERSIONS_PER_PUSH: usize = 100;
    let request = |path: &str| -> Result<Value> {
        let path = format!("gists/{target}/{path}");
        Ok(serde_json::from_str(&command::output(
            gh,
            &["api", &path],
            None,
        )?)?)
    };
    let versions = |list: &Value| -> Option<Vec<String>> {
        list.as_array()?
            .iter()
            .map(|entry| Some(entry.get("version")?.as_str()?.to_owned()))
            .collect()
    };
    let mut history = PushOutcome::load(paths).gist;
    history.names.extend(manifest.values().cloned());
    // The newest first. That one is `gist` itself.
    let mut listed = gist.get("history").and_then(&versions).unwrap_or_default();
    let current = listed.first().cloned();
    let mut end = listed
        .iter()
        .position(|version| Some(version) == history.seen.as_ref());
    if end.is_none() && !bounded {
        let mut all = Vec::new();
        for page in 1.. {
            let Some(mut more) = request(&format!("commits?per_page={PAGE}&page={page}"))
                .ok()
                .and_then(|list| versions(&list))
            else {
                break;
            };
            let last = more.len() < PAGE;
            all.append(&mut more);
            end = all
                .iter()
                .position(|version| Some(version) == history.seen.as_ref())
                .or(last.then_some(all.len()));
            if end.is_some() {
                listed = all;
                break;
            }
        }
    }
    history.unlisted = end.is_none() || listed.is_empty();
    if let Some(end) = end
        && let Some(newest) = listed.first()
    {
        history.seen = Some(newest.clone());
        let mut unchecked = listed[..end].to_vec();
        unchecked.retain(|version| Some(version) != current.as_ref());
        unchecked.append(&mut history.unchecked);
        history.unchecked = unchecked;
    }
    let budget = if bounded { 0 } else { VERSIONS_PER_PUSH };
    for _ in 0..budget.min(history.unchecked.len()) {
        let names = request(&history.unchecked[0]).and_then(|gist| manifest_of(&gist));
        let Ok(names) = names else { break };
        history.names.extend(names.into_values());
        history.unchecked.remove(0);
    }
    PushOutcome::update(paths, |outcome| outcome.gist = history.clone());
    history.names
}

/// Flat name to path. Empty when a version of the gist has none.
fn manifest_of(gist: &Value) -> Result<BTreeMap<String, String>> {
    match gist.pointer("/files/codexify-manifest.json") {
        Some(file) => Ok(serde_json::from_str(&gist_file_content(file)?)?),
        None => Ok(BTreeMap::new()),
    }
}

fn push_gist(source: &Source, config: &BackupConfig, snapshot: &Path, bounded: bool) -> Result<()> {
    let gh = command::find("gh").context("gh was not found in PATH")?;
    let mut files = Map::new();
    let mut manifest = BTreeMap::new();
    let mut executables = Vec::new();
    let mut empty_files = Vec::new();
    for entry in WalkDir::new(snapshot) {
        let entry = entry?;
        if !entry.file_type().is_file() {
            continue;
        }
        let relative = manifest_name(entry.path().strip_prefix(snapshot)?)?;
        let flat = flatten_name(&relative);
        if command::is_executable(entry.path()) {
            executables.push(relative.clone());
        }
        let content = fs::read(entry.path())?;
        if content.is_empty() {
            empty_files.push(relative);
            continue;
        }
        manifest.insert(flat.clone(), relative);
        files.insert(flat, json!({"content": hex_encode(&content)}));
    }
    files.insert(
        "codexify-manifest.json".to_owned(),
        json!({"content": serde_json::to_string_pretty(&manifest)?}),
    );
    let existing = command::output(&gh, &["api", &format!("gists/{}", config.target)], None)?;
    let existing: Value = serde_json::from_str(&existing)?;
    if existing.get("public").and_then(Value::as_bool) != Some(false) {
        bail!("backup requires a secret gist");
    }
    // A gist has no file modes and takes no empty file. Kept out of the
    // manifest, which older versions read as a list of files.
    for (name, list) in [
        (GIST_EXECUTABLES, executables),
        (GIST_EMPTY_FILES, empty_files),
    ] {
        if !list.is_empty() {
            let content = serde_json::to_string_pretty(&list)?;
            files.insert(name.to_owned(), json!({"content": content}));
        } else if existing["files"].get(name).is_some() {
            files.insert(name.to_owned(), Value::Null);
        }
    }
    let old_manifest = manifest_of(&existing)?;
    let published = names_in_history(
        source.paths,
        &gh,
        &config.target,
        &existing,
        &old_manifest,
        bounded,
    );
    source.record_exposed(published.into_iter(), |directory| {
        let path = manifest_name(&directory.join(RULE_FILE))?;
        old_manifest
            .iter()
            .find(|(_, relative)| **relative == path)
            .and_then(|(flat, _)| existing["files"].get(flat))
            .map(|file| hex_decode(&gist_file_content(file)?))
            .transpose()
    })?;
    for old_name in old_manifest.keys() {
        if !files.contains_key(old_name) {
            files.insert(old_name.clone(), Value::Null);
        }
    }
    let body = json!({"description": "Codex configuration backup by Codexify", "files": files});
    gh_api_input(
        &gh,
        &["--method", "PATCH", &format!("gists/{}", config.target)],
        &body,
    )?;
    Ok(())
}

fn pull_gist(config: &BackupConfig, snapshot: &Path) -> Result<()> {
    let gh = command::find("gh").context("gh was not found in PATH")?;
    let output = command::output(&gh, &["api", &format!("gists/{}", config.target)], None)?;
    let root: Value = serde_json::from_str(&output)?;
    let files = root
        .get("files")
        .and_then(Value::as_object)
        .context("gist has no files")?;
    let manifest_file = files
        .get("codexify-manifest.json")
        .context("gist does not contain codexify-manifest.json")?;
    let manifest: BTreeMap<String, String> =
        serde_json::from_str(&gist_file_content(manifest_file)?)?;
    let list = |name: &str| -> Result<BTreeSet<String>> {
        match files.get(name) {
            Some(file) => Ok(serde_json::from_str(&gist_file_content(file)?)?),
            None => Ok(BTreeSet::new()),
        }
    };
    let executables = list(GIST_EXECUTABLES)?;
    // An older version leaves the list as it was: what has a content since is
    // in the manifest.
    let mut empty_files = list(GIST_EMPTY_FILES)?;
    for relative in manifest.values() {
        empty_files.remove(relative);
    }
    let with_content = manifest
        .iter()
        .map(|(flat, relative)| (relative, Some(flat)));
    let without = empty_files.iter().map(|relative| (relative, None));
    for (relative, flat) in with_content.chain(without) {
        let safe = safe_relative(relative)?;
        let content = match flat {
            Some(flat) => {
                let file = files
                    .get(flat)
                    .with_context(|| format!("gist file '{flat}' is missing"))?;
                hex_decode(&gist_file_content(file)?)?
            }
            None => Vec::new(),
        };
        let target = write_new(snapshot, &safe, &content)?;
        if executables.contains(relative) {
            make_executable(&target)?;
        }
    }
    Ok(())
}

fn create_secret_gist() -> Result<String> {
    let gh = command::find("gh").context("gh was not found in PATH")?;
    let temp = tempfile::tempdir()?;
    let placeholder = temp.path().join("codexify-manifest.json");
    fs::write(&placeholder, "{}\n")?;
    let output = Command::new(gh)
        .args(["gist", "create", "--desc", "Codex config backup"])
        .arg(&placeholder)
        .output()?;
    if !output.status.success() {
        bail!(
            "gh gist create exited with {}",
            command::exit_code(output.status)
        );
    }
    let url = String::from_utf8_lossy(&output.stdout);
    url.trim()
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .context("gh did not return a gist id")
}

fn gist_file_content(file: &Value) -> Result<String> {
    if !file
        .get("truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return file
            .get("content")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .context("gist file has no content");
    }
    let url = file
        .get("raw_url")
        .and_then(Value::as_str)
        .context("truncated gist file has no raw_url")?;
    let curl = command::find("curl").context("curl is required for a truncated gist file")?;
    command::output(&curl, &["--fail", "--location", url], None)
}

fn gh_api_input(gh: &Path, args: &[&str], body: &Value) -> Result<()> {
    let mut child = Command::new(gh)
        .arg("api")
        .args(args)
        .arg("--input")
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    child
        .stdin
        .take()
        .context("failed to open gh stdin")?
        .write_all(serde_json::to_string(body)?.as_bytes())?;
    let status = child.wait()?;
    if !status.success() {
        bail!("gh api exited with {}", command::exit_code(status));
    }
    Ok(())
}

/// What a restore does to the files of this machine.
struct RestorePlan {
    write: Vec<PathBuf>,
    delete: Vec<PathBuf>,
    /// Files with ignore rules that stay as they are although the backup has
    /// other ones, or none.
    kept_rules: BTreeSet<PathBuf>,
    /// `.gitignore` files of the backup that would take back a rule from here
    refused_rules: Vec<PathBuf>,
    /// What git excludes, before or after
    excluded: BTreeSet<String>,
    before: Before,
}

/// What a restore may not change.
struct Before {
    excluded: BTreeSet<PathBuf>,
    protection: Protection,
}

impl Before {
    /// Whether it is still so. The plan sees to it, and this asks git again once
    /// the files are there, for whatever way a file has to matter that the plan
    /// does not know. `changed` are the files that were replaced or deleted: git
    /// may exclude none of them now.
    fn check(&self, paths: &Paths, changed: &BTreeSet<PathBuf>) -> Result<()> {
        let (files, folders) = allowed_entries(&paths.codex)?;
        let exclusions = Exclusions::new(paths, &files)?;
        let protection = exclusions.protection(&folders)?;
        if let Some((place, kind)) = self
            .protection
            .iter()
            .find(|(source, content)| {
                !content.is_empty() && protection.get(*source) != Some(*content)
            })
            .map(|(source, _)| source)
        {
            bail!(
                "it would change what git ignores on this machine ({kind} of '{}')",
                place.display()
            );
        }
        let excluded = exclusions.now(&self.excluded, &Rules::new())?;
        if let Some(file) = self.excluded.difference(&excluded).next() {
            bail!("git would no longer ignore {}", file.display());
        }
        if let Some(file) = exclusions.now(changed, &Rules::new())?.first() {
            bail!(
                "git ignores {} by the rules of the backup, so it has to stay as it is; move it \
                 out of the Codex home and run this again",
                file.display()
            );
        }
        Ok(())
    }
}

/// Files that git excludes, by the rules here or by the restored ones, are not
/// touched: no backup holds them. Nor are the files those rules are in, whatever
/// they protect today. So a restore can only add rules, and it adds none that
/// takes an exclusion back. Everything is compared as the file system does it, as
/// `File` in the backup and `file` here may be one file.
fn plan_restore(
    paths: &Paths,
    snapshot: &Path,
    mode: &RestoreMode,
    interrupted: Option<&Restoring>,
) -> Result<RestorePlan> {
    let backup: BTreeSet<_> = allowed_files(snapshot)?.into_iter().collect();
    if backup.is_empty() {
        bail!("backup has no allow-listed files; local data was not changed");
    }
    let source = Source::read(paths)?;
    let rule_files = source
        .exclusions
        .rule_files(&source.files, &source.folders)?;
    let mut excluded = source.excluded.clone();
    // The rules may be half there
    if let Some(interrupted) = interrupted {
        excluded.extend(
            source
                .files
                .iter()
                .filter(|file| interrupted.excluded.contains(&*file.to_string_lossy()))
                .cloned(),
        );
    }
    let mut here = BTreeMap::new();
    for file in &backup {
        here.insert(file, local_spellings(&paths.codex, &source.files, file));
    }

    // The new `.gitignore` files, by directory as it is spelled here
    let local_directories = directories(&source.files);
    let spelled_here = |directory: &Path| {
        if local_directories.contains(directory) {
            return directory.to_path_buf();
        }
        let path = paths.codex.join(directory);
        local_directories
            .iter()
            .find(|local| same_file(&paths.codex.join(local), &path))
            .cloned()
            .unwrap_or_else(|| directory.to_path_buf())
    };
    // Even one that is a link stays
    let is_here = |file: &Path| paths.codex.join(file).symlink_metadata().is_ok();
    let mut added = Rules::new();
    let mut added_files = BTreeMap::new();
    for file in &backup {
        if source.exclusions.is_rule_file(file) && !is_here(file) {
            let directory = spelled_here(file.parent().unwrap_or(Path::new("")));
            let content = fs::read(snapshot.join(file))?;
            let content = decode_portable(&content, paths.home.to_string_lossy().as_bytes());
            added.insert(directory.clone(), content);
            added_files.insert(directory, file.clone());
        }
    }
    // And the other files that git will read rules from
    let awaited = source.exclusions.awaited(&backup, &source.folders)?;
    let mut coming = Files::new();
    for (file, place) in &awaited {
        let content = fs::read(snapshot.join(file))?;
        let content = decode_portable(&content, paths.home.to_string_lossy().as_bytes());
        coming.insert(place.clone(), content);
    }
    let once_there = if awaited.is_empty() {
        None
    } else {
        Some(Exclusions::once(paths, &source.files, coming)?)
    };
    let mut refused_rules = Vec::new();
    let excluded_after = loop {
        let after = if let Some(exclusions) = &once_there {
            exclusions.with(&source.files, &added)?
        } else if added.is_empty() {
            source.excluded.clone()
        } else {
            source.exclusions.with(&source.files, &added)?
        };
        let exposed: Vec<_> = excluded.difference(&after).collect();
        // All the rules that apply to a file are above it. Once none is added
        // there, it is excluded as before.
        let taking_back: Vec<_> = added
            .keys()
            .filter(|directory| exposed.iter().any(|file| file.starts_with(directory)))
            .cloned()
            .collect();
        if taking_back.is_empty() {
            // Only after an interruption, when the backup changed since
            let lost: Vec<_> = exposed
                .into_iter()
                .filter(|file| !source.excluded.contains(*file))
                .map(|file| file.to_string_lossy())
                .collect();
            if !lost.is_empty() {
                bail!(
                    "a restore was interrupted, and git no longer ignores these files, so nothing \
                     was changed: {}. Add a rule for them to a .gitignore, or move them out of \
                     the Codex home, and run this again",
                    lost.join(", ")
                );
            }
            break after;
        }
        for directory in taking_back {
            added.remove(&directory);
            refused_rules.extend(added_files.remove(&directory));
        }
    };
    let untouched = |file: &PathBuf| {
        excluded.contains(file) || excluded_after.contains(file) || rule_files.contains(file)
    };

    let mut write: Vec<_> = backup
        .iter()
        .filter(|file| {
            let kept_rule = source.exclusions.is_rule_file(file) && is_here(file);
            !kept_rule && !refused_rules.contains(file) && !here[file].iter().any(untouched)
        })
        .cloned()
        .collect();
    // Rules first, so that a restore cut short has the files they protect
    write.sort_by_key(|file| !source.exclusions.is_rule_file(file) && !awaited.contains_key(file));
    let restored: BTreeSet<_> = here.values().flatten().collect();
    let mut delete = Vec::new();
    let mut kept_rules = BTreeSet::new();
    if *mode == RestoreMode::Mirror {
        for file in source.files.iter().filter(|file| !restored.contains(file)) {
            if !untouched(file) {
                delete.push(file.clone());
            } else if rule_files.contains(file) && !excluded.contains(file) {
                kept_rules.insert(file.clone());
            }
        }
    }
    for file in &backup {
        let is_rules = source.exclusions.is_rule_file(file) && is_here(file)
            || here[file].iter().any(|local| rule_files.contains(local));
        if is_rules && !here[file].iter().any(|local| excluded.contains(local)) {
            let content = fs::read(snapshot.join(file))?;
            let content = decode_portable(&content, paths.home.to_string_lossy().as_bytes());
            if fs::read(paths.codex.join(file)).ok() != Some(content) {
                kept_rules.insert(file.clone());
            }
        }
    }
    Ok(RestorePlan {
        write,
        delete,
        kept_rules,
        refused_rules,
        excluded: excluded
            .union(&excluded_after)
            .map(|file| file.to_string_lossy().into_owned())
            .collect(),
        before: Before {
            protection: source.exclusions.protection(&source.folders)?,
            excluded,
        },
    })
}

/// The local files that `file` leads to: itself, or the same under a name that
/// differs in case or Unicode form.
fn local_spellings(root: &Path, local: &BTreeSet<PathBuf>, file: &Path) -> Vec<PathBuf> {
    if let Some(same) = local.get(file) {
        return vec![same.clone()];
    }
    let path = root.join(file);
    if path.symlink_metadata().is_err() {
        return Vec::new();
    }
    local
        .iter()
        .filter(|name| same_file(&root.join(name), &path))
        .cloned()
        .collect()
}

/// What `plan` does to the files as they are now, for the user to confirm.
fn restore_diff(paths: &Paths, snapshot: &Path, plan: &RestorePlan) -> Result<Vec<String>> {
    let mut changes = Vec::new();
    for path in &plan.write {
        ensure_restore_target(&paths.codex, path)?;
        let source = fs::read(snapshot.join(path))?;
        let portable = decode_portable(&source, paths.home.to_string_lossy().as_bytes());
        check_codex_file(path, &portable).context("the backup cannot be restored")?;
        let current = fs::read(paths.codex.join(path)).ok();
        if current.as_deref() != Some(&portable) || lacks_executable_bit(paths, snapshot, path) {
            changes.push(format!(
                "{} {}",
                if current.is_some() { "M" } else { "A" },
                path.display()
            ));
        }
    }
    for path in &plan.delete {
        changes.push(format!("D {}", path.display()));
    }
    Ok(changes)
}

/// `only_named` are the directories of the backup whose files it does not have.
fn restore_snapshot(
    paths: &Paths,
    snapshot: &Path,
    only_named: &[PathBuf],
    mode: RestoreMode,
    yes: bool,
) -> Result<()> {
    let mut state = ManagedState::load(paths)?;
    if let Some(interrupted) = &state.restoring {
        remove_temporary_files(paths, interrupted)?;
    }
    let mut plan = plan_restore(paths, snapshot, &mode, state.restoring.as_ref())?;
    let unknown: BTreeSet<_> = only_named
        .iter()
        .filter(|directory| plan.delete.iter().any(|file| file.starts_with(directory)))
        .map(|directory| directory.to_string_lossy().into_owned())
        .collect();
    if !unknown.is_empty() {
        println!("Left as they are, because the backup has their names but not their files:");
        print_list(&unknown);
        plan.delete.retain(|file| {
            !only_named
                .iter()
                .any(|directory| file.starts_with(directory))
        });
    }
    let changes = restore_diff(paths, snapshot, &plan)?;
    if !plan.kept_rules.is_empty() {
        println!("Left as they are, because they tell git what to ignore on this machine:");
        print_list(
            &plan
                .kept_rules
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
        );
        println!("To take one from the backup, or to be rid of it, delete it here first.");
    }
    if !plan.refused_rules.is_empty() {
        println!("Not restored, because files on this machine would no longer be ignored by git:");
        for path in &plan.refused_rules {
            println!("  {}", path.display());
        }
    }
    if changes.is_empty() && state.restoring.is_none() {
        println!("Backup is already in sync.");
        return Ok(());
    }
    if changes.is_empty() {
        println!("The interrupted restore had no file left to change.");
    } else {
        println!("Restore diff:");
        for change in &changes {
            println!("  {change}");
        }
        if !yes && !confirm()? {
            bail!("restore cancelled");
        }
        // The answer may have taken a while
        if !yes {
            if restore_diff(paths, snapshot, &plan)? != changes {
                bail!(
                    "the configuration changed while this waited for an answer, so nothing was \
                     restored; run this again"
                );
            }
            state = ManagedState::load(paths)?;
        }
    }
    // What is detached below has to be readable, or this would stop half way
    if state.notifications_enabled {
        codex_config::load(paths)?;
    }
    if state.notifications_enabled || state.backup_hooks {
        let hooks = read_or_empty(&paths.hooks())?;
        if !hooks.trim().is_empty() {
            serde_json::from_str::<Value>(&hooks).context("failed to parse hooks.json")?;
        }
    }
    // From here on, a run that is cut short is taken up by the next one
    let interrupted = state.restoring.take();
    let goes_on = interrupted.is_some();
    let mut earlier = BTreeMap::new();
    if let Some(interrupted) = &interrupted {
        for (file, copy) in &interrupted.copies {
            let (file, copy) = (safe_relative(file)?, safe_relative(copy)?);
            if paths.restore_copies().join(&copy).is_file()
                && is_as_restored(paths, snapshot, &file)?
            {
                earlier.insert(file, copy);
            }
        }
    } else {
        // Of a run that was killed when it had finished
        remove_copies(paths)?;
    }
    let changed: BTreeSet<_> = plan.write.iter().chain(&plan.delete).cloned().collect();
    let changed: Vec<_> = changed.into_iter().chain(earlier.keys().cloned()).collect();
    let temporary = temporary_files(paths, &changed)?;
    let copies = temporary
        .iter()
        .map(|(file, temporary)| (file, copy_name(temporary)))
        // The first one is the user's file
        .chain(earlier.iter().map(|(file, copy)| (file, copy.as_path())))
        .filter_map(|(file, copy)| Some((file.to_str()?.to_owned(), copy.to_str()?.to_owned())))
        .collect();
    let restoring = Restoring {
        mode,
        temporary: temporary.values().cloned().collect(),
        notifications: state.notifications_enabled
            || interrupted.is_some_and(|earlier| earlier.notifications),
        excluded: plan.excluded.clone(),
        copies,
    };
    let mut journal = Journal::new(paths, &temporary)?;
    state.restoring = Some(restoring.clone());
    state.save(paths)?;
    // What was detached may not fit what was restored
    let done = apply(paths, snapshot, &plan, &state, &mut journal)
        .and_then(|()| give_back(paths, &earlier, &temporary))
        .and_then(|()| finish_restore(paths, &restoring));
    let Err(reason) = done else {
        return Ok(());
    };
    // An earlier run that was cut short is still not finished
    let undone = journal.undo().and_then(|()| {
        if goes_on {
            Ok(())
        } else {
            finish_restore(paths, &restoring)
        }
    });
    Err(match undone {
        Ok(()) => reason.context("the restore was undone, and nothing is changed"),
        Err(error) => reason.context(format!(
            "the restore stopped half way and could not be undone ({error:#}). Once that is \
             fixed, run 'codexify backup pull' again to finish it"
        )),
    })
}

/// Do what `plan` says. Whatever goes wrong, the caller has `journal` to undo it.
fn apply(
    paths: &Paths,
    snapshot: &Path,
    plan: &RestorePlan,
    state: &ManagedState,
    journal: &mut Journal,
) -> Result<()> {
    if state.notifications_enabled {
        notify::detach(paths)?;
    }
    if state.backup_hooks {
        remove_backup_hook(paths)?;
    }
    let mut written: BTreeMap<_, &PathBuf> = BTreeMap::new();
    for path in &plan.write {
        let target = paths.codex.join(path);
        // Only the file system of the target knows which names are one
        if let Some(other) = identity(&target).and_then(|file| written.get(&file)) {
            bail!(one_file(other, path, &paths.codex));
        }
        journal.note(path)?;
        let bytes = fs::read(snapshot.join(path))?;
        let restored = decode_portable(&bytes, paths.home.to_string_lossy().as_bytes());
        let temporary = paths.codex.join(&journal.temporary[path]);
        atomic_write_through(&target, &restored, &paths.state, Some(&temporary))?;
        if lacks_executable_bit(paths, snapshot, path) {
            make_executable(&target)?;
        }
        written.extend(identity(&target).map(|file| (file, path)));
    }
    for path in &plan.delete {
        let target = paths.codex.join(path);
        journal.note(path)?;
        backup_before_write(&target, &paths.state)?;
        fs::remove_file(&target).with_context(|| format!("cannot delete {}", target.display()))?;
    }
    plan.before.check(paths, &journal.changed())
}

/// Whether `file` is gone, or what the backup says: not changed by the user since
/// a restore was killed.
fn is_as_restored(paths: &Paths, snapshot: &Path, file: &Path) -> Result<bool> {
    let here = paths.codex.join(file);
    if here.symlink_metadata().is_err() {
        return Ok(true);
    }
    let Ok(content) = fs::read(snapshot.join(file)) else {
        return Ok(false);
    };
    let content = decode_portable(&content, paths.home.to_string_lossy().as_bytes());
    Ok(here.is_file() && fs::read(here)? == content)
}

/// Give back the files that an earlier run replaced or deleted, and that git
/// excludes by the rules that are here now. It was killed before it could ask, and
/// this run does not see that they were there.
fn give_back(
    paths: &Paths,
    earlier: &BTreeMap<PathBuf, PathBuf>,
    temporary: &BTreeMap<PathBuf, String>,
) -> Result<()> {
    if earlier.is_empty() {
        return Ok(());
    }
    let (files, _) = allowed_entries(&paths.codex)?;
    let names = earlier.keys().cloned().collect();
    let excluded = Exclusions::new(paths, &files)?.now(&names, &Rules::new())?;
    for file in &excluded {
        ensure_restore_target(&paths.codex, file)?;
        let copy = paths.restore_copies().join(&earlier[file]);
        put_copy_back(paths, &copy, file, &temporary[file])?;
    }
    if !excluded.is_empty() {
        println!("Given back as they were, because git ignores them by the restored rules:");
        for file in &excluded {
            println!("  {}", file.display());
        }
    }
    Ok(())
}

fn put_copy_back(paths: &Paths, copy: &Path, path: &Path, temporary: &str) -> Result<()> {
    let file = paths.codex.join(path);
    let temporary = paths.codex.join(temporary);
    atomic_write_through(&file, &fs::read(copy)?, &paths.state, Some(&temporary))?;
    let permissions = fs::metadata(copy)?.permissions();
    if fs::metadata(&file)?.permissions() != permissions {
        fs::set_permissions(&file, permissions)?;
    }
    Ok(())
}

/// The name of the copy of a file, which is that of its temporary file: no other
/// run has the same.
fn copy_name(temporary: &str) -> &Path {
    let path = Path::new(temporary);
    path.file_name().map_or(path, Path::new)
}

fn remove_copies(paths: &Paths) -> Result<()> {
    let folder = paths.restore_copies();
    if folder.symlink_metadata().is_ok() {
        fs::remove_dir_all(&folder)
            .with_context(|| format!("cannot delete {}", folder.display()))?;
    }
    Ok(())
}

/// The files as they were before a restore, to put them back.
struct Journal<'a> {
    paths: &'a Paths,
    temporary: &'a BTreeMap<PathBuf, String>,
    /// In order, and whether there was a file
    noted: Vec<(PathBuf, bool)>,
    /// Those that were not there
    folders: BTreeSet<PathBuf>,
}

impl<'a> Journal<'a> {
    fn new(paths: &'a Paths, temporary: &'a BTreeMap<PathBuf, String>) -> Result<Self> {
        let copies = paths.restore_copies();
        fs::create_dir_all(&copies)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&copies, fs::Permissions::from_mode(0o700))?;
        }
        Ok(Self {
            paths,
            temporary,
            noted: Vec::new(),
            folders: BTreeSet::new(),
        })
    }

    fn copy(&self, path: &Path) -> PathBuf {
        let name = copy_name(&self.temporary[path]);
        self.paths.restore_copies().join(name)
    }

    fn note(&mut self, path: &Path) -> Result<()> {
        let file = self.paths.codex.join(path);
        let exists = file.is_file();
        if exists {
            // Whole or not there, for a run that is killed
            let copy = self.copy(path);
            let part = copy.with_extension("part");
            fs::copy(&file, &part)?;
            fs::rename(&part, &copy)?;
        }
        let missing = file.ancestors().skip(1).take_while(|it| !it.exists());
        self.folders.extend(missing.map(Path::to_path_buf));
        self.noted.push((path.to_path_buf(), exists));
        Ok(())
    }

    /// The files that were there and are not the same any more.
    fn changed(&self) -> BTreeSet<PathBuf> {
        self.noted
            .iter()
            .filter(|(path, existed)| {
                *existed
                    && fs::read(self.paths.codex.join(path)).ok() != fs::read(self.copy(path)).ok()
            })
            .map(|(path, _)| path.clone())
            .collect()
    }

    /// As much as can be, whatever goes wrong with one file.
    fn undo(&self) -> Result<()> {
        let mut result = Ok(());
        for (path, existed) in self.noted.iter().rev() {
            result = result.and(self.put_back(path, *existed));
        }
        // Those that hold something else stay
        for folder in self.folders.iter().rev() {
            let _ = fs::remove_dir(folder);
        }
        result
    }

    fn put_back(&self, path: &Path, existed: bool) -> Result<()> {
        let file = self.paths.codex.join(path);
        if !existed {
            if file.is_file() {
                fs::remove_file(&file)?;
            }
            return Ok(());
        }
        put_copy_back(self.paths, &self.copy(path), path, &self.temporary[path])
    }
}

/// Attach what a restore detached, and forget about it.
fn finish_restore(paths: &Paths, restoring: &Restoring) -> Result<()> {
    remove_temporary_files(paths, restoring)?;
    let executable = std::env::current_exe()?;
    if restoring.notifications {
        notify::on(paths, &executable)?;
    }
    if ManagedState::load(paths)?.backup_hooks {
        install_backup_hook(paths, &executable)?;
    }
    let mut state = ManagedState::load(paths)?;
    state.restoring = None;
    state.save(paths)?;
    // Whatever is left goes with the next restore
    let _ = remove_copies(paths);
    Ok(())
}

/// A name for each of `files` while it is written, in the Codex home. They are
/// noted before any is made, so that a restore that is killed leaves nothing
/// unknown behind.
fn temporary_files(paths: &Paths, files: &[PathBuf]) -> Result<BTreeMap<PathBuf, String>> {
    let name = temporary_name()?;
    files
        .iter()
        .enumerate()
        .map(|(index, file)| {
            // Next to the file, or above if that cannot be noted as text
            let temporary = file
                .ancestors()
                .skip(1)
                .find_map(|directory| {
                    directory
                        .join(format!("{name}-{index}"))
                        .to_str()
                        .map(str::to_owned)
                })
                .context("no place for a temporary file")?;
            if paths.codex.join(&temporary).symlink_metadata().is_ok() {
                bail!("a temporary file is in the way: {temporary}");
            }
            Ok((file.clone(), temporary))
        })
        .collect()
}

/// Those that a killed restore left, and no other file, whatever its name.
fn remove_temporary_files(paths: &Paths, restoring: &Restoring) -> Result<()> {
    for name in &restoring.temporary {
        let file = paths.codex.join(safe_relative(name)?);
        if file.symlink_metadata().is_ok_and(|meta| meta.is_file()) {
            fs::remove_file(&file)
                .with_context(|| format!("cannot delete the temporary file {}", file.display()))?;
        }
    }
    Ok(())
}

/// Never the other way around: backups from older versions lost the bit.
fn lacks_executable_bit(paths: &Paths, snapshot: &Path, path: &Path) -> bool {
    command::is_executable(&snapshot.join(path)) && !command::is_executable(&paths.codex.join(path))
}

fn confirm() -> Result<bool> {
    print!("Apply this restore? [y/N] ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

fn copy_tree(source: &Path, target: &Path) -> Result<()> {
    for entry in WalkDir::new(source).follow_links(false) {
        let entry = entry?;
        let relative = entry.path().strip_prefix(source)?;
        let destination = target.join(relative);
        if entry.file_type().is_dir() {
            fs::create_dir_all(&destination)?;
        } else if entry.file_type().is_file() {
            write_new(target, relative, &fs::read(entry.path())?)?;
            fs::set_permissions(&destination, entry.metadata()?.permissions())?;
        }
    }
    Ok(())
}

/// A path as every system writes it in a manifest. A `\` in a name is a letter
/// like any other, except on Windows, which has none.
fn manifest_name(relative: &Path) -> Result<String> {
    let parts: Option<Vec<_>> = relative.iter().map(|part| part.to_str()).collect();
    let parts = parts.with_context(|| {
        format!(
            "a gist cannot hold a name that is not valid Unicode, so nothing was pushed: {}. \
             Rename it, or use a repository",
            relative.display()
        )
    })?;
    Ok(parts.join("/"))
}

fn flatten_name(relative: &str) -> String {
    format!("codexify-{}", hex_encode(relative.as_bytes()))
}

/// Whether `input` begins with the home as a whole, and not with a longer name:
/// `/home/ann` is not in `/home/anna`.
fn is_home(input: &[u8], home: &[u8]) -> bool {
    let continues = |byte: &u8| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-');
    !matches!(home, b"" | b"/")
        && input
            .strip_prefix(home)
            .is_some_and(|rest| home.ends_with(b"/") || !rest.first().is_some_and(continues))
}

fn encode_portable(input: &[u8], home: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(input.len());
    let mut index = 0;
    while index < input.len() {
        if input[index..].starts_with(ESCAPE_TOKEN) {
            output.extend_from_slice(ESCAPE_TOKEN);
            output.push(b'E');
            index += ESCAPE_TOKEN.len();
        } else if input[index..].starts_with(HOME_TOKEN) {
            output.extend_from_slice(ESCAPE_TOKEN);
            output.push(b'H');
            index += HOME_TOKEN.len();
        } else if is_home(&input[index..], home) {
            output.extend_from_slice(HOME_TOKEN);
            index += home.len();
        } else {
            output.push(input[index]);
            index += 1;
        }
    }
    output
}

fn decode_portable(input: &[u8], home: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(input.len());
    let mut index = 0;
    while index < input.len() {
        if input[index..].starts_with(ESCAPE_TOKEN)
            && input.get(index + ESCAPE_TOKEN.len()) == Some(&b'E')
        {
            output.extend_from_slice(ESCAPE_TOKEN);
            index += ESCAPE_TOKEN.len() + 1;
        } else if input[index..].starts_with(ESCAPE_TOKEN)
            && input.get(index + ESCAPE_TOKEN.len()) == Some(&b'H')
        {
            output.extend_from_slice(HOME_TOKEN);
            index += ESCAPE_TOKEN.len() + 1;
        } else if input[index..].starts_with(HOME_TOKEN) {
            output.extend_from_slice(home);
            index += HOME_TOKEN.len();
        } else {
            output.push(input[index]);
            index += 1;
        }
    }
    output
}

fn hex_encode(input: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(input.len() * 2);
    for byte in input {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

fn hex_decode(input: &str) -> Result<Vec<u8>> {
    let (pairs, remainder) = input.as_bytes().as_chunks::<2>();
    if !remainder.is_empty() {
        bail!("invalid hex-encoded gist content");
    }
    pairs
        .iter()
        .map(|pair| {
            let high = (pair[0] as char)
                .to_digit(16)
                .context("invalid hex-encoded gist content")?;
            let low = (pair[1] as char)
                .to_digit(16)
                .context("invalid hex-encoded gist content")?;
            Ok(((high << 4) | low) as u8)
        })
        .collect()
}

/// Whether the push of this process is over, and only its report is left.
static FINISHED: Mutex<bool> = Mutex::new(false);

fn arm_timeout(paths: &Paths, seconds: u64) -> Result<()> {
    if seconds == 0 {
        bail!("backup timeout must be at least one second");
    }
    #[cfg(unix)]
    {
        // Isolate the backup and every subprocess it spawns so the watchdog can
        // terminate the entire bounded operation without touching Codex.
        let result = unsafe { libc::setpgid(0, 0) };
        if result != 0 {
            return Err(std::io::Error::last_os_error())
                .context("failed to isolate backup process");
        }
        let paths = paths.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(seconds));
            let reason = format!("timed out after {seconds} seconds");
            // Held until the end, which the push then waits for
            let finished = FINISHED.lock().unwrap_or_else(PoisonError::into_inner);
            if *finished {
                return;
            }
            PushOutcome::record(&paths, Some(reason));
            unsafe {
                libc::kill(0, libc::SIGKILL);
            }
        });
    }
    #[cfg(not(unix))]
    {
        let _ = paths;
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(seconds));
            std::process::exit(124);
        });
    }
    Ok(())
}

fn safe_relative(value: &str) -> Result<PathBuf> {
    if cfg!(windows) && value.contains('\\') {
        bail!("the backup has a file that cannot exist on Windows: {value}");
    }
    let path = PathBuf::from(value);
    if value.is_empty()
        || path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        bail!("unsafe path in backup manifest: {value}");
    }
    Ok(path)
}

fn ensure_restore_target(root: &Path, relative: &Path) -> Result<()> {
    let mut target = root.to_path_buf();
    let mut components = relative.components().peekable();
    while let Some(component) = components.next() {
        target.push(component);
        match target.symlink_metadata() {
            Ok(metadata) if metadata.is_symlink() => {
                bail!(
                    "restore would replace or traverse a symbolic link: {}",
                    relative.display()
                );
            }
            Ok(metadata)
                if (components.peek().is_some() && !metadata.is_dir())
                    || (components.peek().is_none() && !metadata.is_file()) =>
            {
                bail!(
                    "restore target has an incompatible file type: {}",
                    relative.display()
                );
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn strip_codexify_handlers(root: &mut Value) {
    notify::remove_owned_from_json(root);
    remove_backup_handler(root);
}

fn install_backup_hook(paths: &Paths, executable: &Path) -> Result<()> {
    if !executable.is_absolute() || executable.to_string_lossy().contains('~') {
        bail!("Codexify backup callbacks require an absolute binary path without a tilde");
    }
    let raw = read_or_empty(&paths.hooks())?;
    let mut root: Value = if raw.trim().is_empty() {
        json!({"hooks": {}})
    } else {
        serde_json::from_str(&raw)?
    };
    remove_backup_handler(&mut root);
    let events = root
        .as_object_mut()
        .context("hooks.json root must be an object")?
        .entry("hooks")
        .or_insert_with(|| json!({}));
    let stop = events
        .as_object_mut()
        .context("hooks must be an object")?
        .entry("Stop")
        .or_insert_with(|| json!([]));
    let executable_string = executable.to_string_lossy();
    let quoted = shell_words::quote(executable_string.as_ref());
    stop.as_array_mut()
        .context("hooks.Stop must be an array")?
        .push(json!({
            "hooks": [{
                "type": "command",
            "command": format!("{quoted} backup push --quiet --timeout 5"),
                "async": true,
                "timeout": 5,
                "statusMessage": BACKUP_HOOK_STATUS
            }]
        }));
    write_hooks(paths, &root)
}

fn remove_backup_hook(paths: &Paths) -> Result<()> {
    let raw = read_or_empty(&paths.hooks())?;
    if raw.trim().is_empty() {
        return Ok(());
    }
    let mut root: Value = serde_json::from_str(&raw)?;
    if remove_backup_handler(&mut root) {
        write_hooks(paths, &root)?;
    }
    Ok(())
}

fn remove_backup_handler(root: &mut Value) -> bool {
    hooks::remove_owned(root, "Stop", BACKUP_HOOK_STATUS, BACKUP_HOOK_ARGS)
}

fn write_hooks(paths: &Paths, root: &Value) -> Result<()> {
    let mut bytes = serde_json::to_vec_pretty(root)?;
    bytes.push(b'\n');
    atomic_write(&paths.hooks(), &bytes, &paths.state)
}

#[cfg(test)]
mod tests {
    use super::{
        allowed_files, decode_portable, encode_portable, flatten_name, hex_decode, hex_encode,
        scan_secrets,
    };
    use std::fs;

    #[test]
    fn allowlist_excludes_sensitive_runtime_data() {
        let temp = tempfile::tempdir().unwrap();
        for name in [
            "AGENTS.md",
            "config.toml",
            "hooks.json",
            "work.config.toml",
            "auth.json",
            "history.jsonl",
            "state.sqlite",
        ] {
            fs::write(temp.path().join(name), "x").unwrap();
        }
        fs::create_dir(temp.path().join("skills")).unwrap();
        fs::write(temp.path().join("skills/demo.md"), "ok").unwrap();
        let files = allowed_files(temp.path()).unwrap();
        let names: Vec<_> = files
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        assert_eq!(
            names,
            [
                "AGENTS.md",
                "config.toml",
                "hooks.json",
                "skills/demo.md",
                "work.config.toml"
            ]
        );
    }

    #[test]
    fn secret_scan_reports_location_and_type() {
        // FR-006 detection must not silently skip non-UTF-8 assets.
        let temp = tempfile::tempdir().unwrap();
        fs::write(
            temp.path().join("config.toml"),
            concat!("token = \"ghp_", "abcdefghijklmnopqrstuvwxyz123456\"\n"),
        )
        .unwrap();
        let mut data = b"\xff\x00\n".to_vec();
        data.extend_from_slice(b"token = \"fake-test-token-value123\"\n");
        fs::write(temp.path().join("asset.bin"), data).unwrap();
        let findings = scan_secrets(temp.path()).unwrap();
        assert!(
            findings
                .iter()
                .any(|finding| finding.line == 1 && finding.kind == "GitHub token")
        );
        assert!(findings.iter().any(|finding| {
            finding.file == std::path::Path::new("asset.bin")
                && finding.line == 2
                && finding.kind == "credential assignment"
        }));
    }

    #[test]
    fn secret_scan_knows_the_shapes_codex_configuration_uses() {
        // FR-006 MCP servers take credentials as headers and as arguments.
        for line in [
            concat!(
                r#"http_headers = { Authorization = "Bearer "#,
                r#"abcdefghij0123456789" }"#
            ),
            r#"args = ["-y", "server", "--api-key", "abcdefghij0123456789"]"#,
            concat!("see github_pat_", "11ABCDEFG0abcdefghijkl_mnopqrstuvwxyz"),
            concat!("glpat-", "abcdefghij0123456789"),
            // In two parts: whole, it looks real enough for GitHub to refuse the push
            concat!("hf_", "abcdefghijklmnopqrstuvwxyzABCDEFGH"),
            concat!("OPENAI=sk-proj-", "abcdefghij0123456789"),
            concat!("xoxb-", "1234567890-abcdefghijkl"),
            concat!("-----BEGIN ENCRYPTED ", "PRIVATE KEY-----"),
        ] {
            let temp = tempfile::tempdir().unwrap();
            fs::write(temp.path().join("config.toml"), line).unwrap();
            assert_eq!(scan_secrets(temp.path()).unwrap().len(), 1, "{line}");
        }
        let temp = tempfile::tempdir().unwrap();
        fs::write(
            temp.path().join("config.toml"),
            "bearer_token_env_var = \"GITHUB_TOKEN_FOR_CODEX\"\nUse the \"token\", \"password\" fields. Bearer tokens expire.\nskills/risk-assessment-and-mitigation/SKILL.md\n",
        )
        .unwrap();
        assert!(scan_secrets(temp.path()).unwrap().is_empty());
    }

    #[test]
    fn secret_scan_tells_a_literal_password_from_a_placeholder() {
        // FR-006 A miss publishes a secret, and a false alarm stops the backup.
        let scan = |line: &str| {
            let temp = tempfile::tempdir().unwrap();
            fs::write(temp.path().join("AGENTS.md"), line).unwrap();
            scan_secrets(temp.path()).unwrap()
        };
        for line in [
            r#"PASSWORD = "synthetic!pass-word-value""#,
            r#"PASSWORD = "Synth3tic!pass&word""#,
            "PASSWORD=synthetic!pass-word-value",
            "export DB_PASSWORD=Synth3tic!pass#word",
            r#"{"password": "Synth3tic#pass$word"}"#,
            "secret = '1234567890:synthetic-value'",
            // What was found before still is
            "password = synthetic-literal-value",
            "token = \"fake-test-token-value123\"",
            "token = \"your-token-is-fake-test-value123\"",
            "api_key: abcdefghijklmnop!rest",
            // A mark in front, and a word of placeholders in a passphrase
            concat!(r#"PASSWORD="!synthetic"#, r#"-password""#),
            concat!(r#"PASSWORD="correct-horse"#, r#"-battery-example""#),
            concat!("password: correct-horse", "-battery-example"),
            concat!(r#"password = "!Synth3tic"#, r#".passw0rd""#),
            concat!(r#"PASSWORD="!correct"#, r#".horse.battery""#),
            concat!(r#"password = "example-horse"#, r#"-battery-staple""#),
            concat!(r#"password = "change-me-horse"#, r#"-battery""#),
            concat!(r#"token = "insert-coin-and"#, r#"-play-here""#),
            concat!(r#"token = "correct-xxxx"#, r#"-horse-battery""#),
        ] {
            let findings = scan(line);
            assert_eq!(findings.len(), 1, "{line}");
            assert_eq!(findings[0].kind, "credential assignment", "{line}");
        }
        for line in [
            r#"GITHUB_TOKEN = "YOUR_GITHUB_TOKEN""#,
            "GITHUB_TOKEN=your-github-token-here",
            r#"api_key: "REPLACE_WITH_YOUR_API_KEY""#,
            r#"token = "xxxxxxxxxxxxxxxxxxxxxxxx""#,
            r#"password = "change-me-change-me""#,
            r#"secret = "INSERT_THE_SECRET_HERE""#,
            r#"token = "example-api-token-value""#,
            r#"token = "PASTE_YOUR_SLACK_BOT_TOKEN_HERE""#,
            r#"<input :has-password="!form.password.value">"#,
            r#"<input v-bind:token='!state.currentToken'>"#,
            r#"password = "<a password of 16 characters>""#,
            r#"password = "<your-password-1234>""#,
            r#"password = "${DB_PASSWORD_2:-unset}""#,
            "PASSWORD=$(pass show db/prod2)",
            "PASSWORD=${DB_PASSWORD_2:-unset}",
            // Code, types and documents
            "token = get_token(arguments.file2)",
            "token: string|undefined|null,",
            "  password: z.string().min(8).max(100),",
            "token: this.state!.currentToken2,",
            r#""token": "https://login.example.com/oauth2/token""#,
            r##""password": "#/definitions/password2""##,
            r#""token": "docs/auth.md#token-2""#,
            r#""secret": "arn:aws:secretsmanager:eu-west-1:123456789012:secret:db""#,
            r#""secret": "op://vault2/database/password""#,
            r#""token": "^[A-Za-z0-9]{32,64}$""#,
            r#""password": "someone2@mail.example.com""#,
            r#""token": "@scope/package-name2""#,
            r#""password": "The password, 16 characters or more""#,
            "password: 'input[type=password][tabindex=1]'",
            "?token=abc123&user=someone&page=1234",
        ] {
            assert!(scan(line).is_empty(), "{line}");
        }
    }

    #[test]
    fn secret_scan_finds_a_password_in_a_url() {
        // FR-006 A connection string has no shape of its own, only its place.
        let scan = |line: &str| {
            let temp = tempfile::tempdir().unwrap();
            fs::write(temp.path().join("AGENTS.md"), line).unwrap();
            scan_secrets(temp.path()).unwrap()
        };
        for line in [
            concat!(
                "DATABASE_URL=postgres://app:",
                "hunter2horse@db.internal:5432/prod"
            ),
            concat!(
                r#"args = ["postgresql://app:"#,
                r#"p%40ssw0rd@10.0.0.5/prod"]"#
            ),
            concat!(
                "mongodb+srv://app:",
                "Tr0ub4dor@cluster0.abcde.mongodb.net/?retryWrites=true"
            ),
            concat!("redis://:", "hunter2horse@cache.internal:6379"),
            concat!(
                "git clone https://bob:",
                "hunter2horse@git.internal/repo.git"
            ),
            concat!(
                "postgres://user:",
                "password@localhost/dev postgres://app:",
                "hunter2horse@db.internal/prod"
            ),
            // The server is a variable, the password is not
            concat!("postgres://app:", "hunter2horse@${DB_HOST}:5432/prod"),
            concat!("postgres://app:", "hunter2horse@$DB_HOST/prod"),
            concat!("postgres://app:", "hunter2horse@{host}/prod"),
        ] {
            let findings = scan(line);
            assert_eq!(findings.len(), 1, "{line}");
            assert_eq!(findings[0].kind, "password in a URL");
        }
        for line in [
            "postgres://app:${DB_PASSWORD}@db.internal/prod",
            "postgres://app:$DB_PASSWORD@db.internal/prod",
            "postgres://app:$(cat pw)@db.internal/prod",
            "postgres://app:{password}@db.internal/prod",
            "postgres://app:%s@db.internal/prod",
            "postgres://app:<password>@db.internal/prod",
            "postgres://app:***@db.internal/prod",
            concat!("postgres://user:", "password@db.internal/prod"),
            "postgres://user:your-password@db.internal/prod",
            concat!("postgres://app:", "hunter2horse@localhost:5432/dev"),
            concat!("postgres://app:", "hunter2horse@127.0.0.1/dev"),
            concat!("https://bob:", "hunter2horse@example.com/"),
            concat!("https://bob:", "hunter2horse@db.example.com:8080/"),
            "postgres://app:${DB_PASSWORD}@${DB_HOST}:5432/prod",
            concat!("postgres://user:", "password@${DB_HOST}:5432/prod"),
            "postgres://app:YOUR_DB_PASSWORD@db.internal/prod",
            "postgres://{user}:{password}@{host}/prod",
            "docker://registry.internal:5000/image@sha256:abcdef",
            "see https://internal.dev:8080/users/@me and ssh://git@github.com/x/y",
        ] {
            assert!(scan(line).is_empty(), "{line}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn concurrent_backups_do_not_share_the_worktree() {
        // FR-006 launch-time and Stop-hook backups must not race each other.
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let paths = crate::paths::Paths {
            home: root.to_path_buf(),
            codex: root.join("codex"),
            state: root.join("state"),
        };
        let lock = super::backup_lock(&paths).unwrap();
        assert!(super::backup_lock(&paths).is_err());
        drop(lock);
        assert!(super::backup_lock(&paths).is_ok());
    }

    #[test]
    fn portability_transform_is_binary_safe_and_escapes_literal_tokens() {
        let home = b"/home/tester";
        let input = b"\xff/home/tester/bin $CODEXIFY_HOME$ $CODEXIFY_ESCAPE$E\x00";
        let encoded = encode_portable(input, home);
        assert!(
            encoded
                .windows(b"$CODEXIFY_HOME$".len())
                .any(|v| v == b"$CODEXIFY_HOME$")
        );
        assert_eq!(decode_portable(&encoded, home), input);
    }

    #[test]
    fn only_a_whole_home_path_is_made_portable() {
        // FR-006 `/home/anna` was restored as `/home/boba` under `/home/bob`.
        let home = b"/home/ann";
        for path in [
            "/home/anna/x",
            "/home/ann-old/x",
            "/home/ann_2",
            "/home/ann2",
        ] {
            assert_eq!(encode_portable(path.as_bytes(), home), path.as_bytes());
        }
        for (path, moved) in [
            (
                "PATH=/home/ann/bin:/home/ann",
                "PATH=/home/bob/bin:/home/bob",
            ),
            ("-I/home/ann/x, /home/ann.", "-I/home/bob/x, /home/bob."),
        ] {
            let encoded = encode_portable(path.as_bytes(), home);
            assert_eq!(decode_portable(&encoded, b"/home/bob"), moved.as_bytes());
        }
        // With a slash at its end the home is whole already, and `/` alone is in
        // every path and URL
        let encoded = encode_portable(b"/home/ann/x", b"/home/ann/");
        assert_eq!(decode_portable(&encoded, b"/home/ann/"), b"/home/ann/x");
        assert_eq!(encode_portable(b"https://a.b/c", b"/"), b"https://a.b/c");
    }

    #[test]
    fn gist_names_and_contents_are_injective_and_binary_safe() {
        assert_ne!(flatten_name("skills/a_/b"), flatten_name("skills/a/_b"));
        let bytes = b"\x00\xffbinary";
        assert_eq!(hex_decode(&hex_encode(bytes)).unwrap(), bytes);
    }
}
