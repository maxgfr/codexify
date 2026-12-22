use crate::command;
use crate::fsutil::{atomic_write, read_or_empty};
use crate::hooks;
use crate::notify;
use crate::paths::Paths;
use crate::state::ManagedState;
use anyhow::{Context, Result, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use walkdir::WalkDir;

const BACKUP_HOOK_STATUS: &str = "Codexify config backup";
const BACKUP_HOOK_ARGS: &[&str] = &["backup", "push", "--quiet", "--timeout", "5"];
const GIST_EXECUTABLES: &str = "codexify-executables.json";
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
        if !self.left_out.is_empty() {
            println!("Not backed up, because a .gitignore excludes it; it stays on this machine:");
            print_list(&self.left_out);
            println!("To back one up, un-ignore it in the .gitignore of that skill.");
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
    PushOutcome::update(paths, |outcome| {
        outcome.left_out.clear();
        outcome.exposed.clear();
    });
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
    let config = BackupConfig::load(paths)?;
    let _lock = backup_lock(paths)?;
    let result = push_snapshot(paths, &config, timeout_seconds.is_some());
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
    let temp = tempfile::tempdir()?;
    let snapshot = temp.path().join("codex");
    let left_out = collect_snapshot(paths, &snapshot)?;
    PushOutcome::update(paths, |outcome| outcome.left_out.clone_from(&left_out));
    if allowed_files(&snapshot)?.is_empty() {
        bail!("no allow-listed files to back up; remote data was not changed");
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
        Backend::Repo => push_repo(paths, config, &snapshot, &left_out, bounded),
        Backend::Gist => push_gist(paths, config, &snapshot, &left_out),
    }
}

/// Note the files of the remote's current version that are ignored here.
fn record_exposed(paths: &Paths, remote: impl Iterator<Item = String>, left_out: &[String]) {
    let exposed: Vec<_> = remote
        .filter(|file| {
            left_out.iter().any(|ignored| {
                file.strip_prefix(ignored.as_str())
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            })
        })
        .collect();
    if !exposed.is_empty() {
        PushOutcome::update(paths, |outcome| outcome.exposed.extend(exposed));
    }
}

pub fn pull(paths: &Paths, yes: bool, additive_override: bool) -> Result<()> {
    let mut config = BackupConfig::load(paths)?;
    let _lock = backup_lock(paths)?;
    if additive_override {
        config.mode = RestoreMode::Additive;
    }
    let temp = tempfile::tempdir()?;
    let snapshot = temp.path().join("codex");
    match config.backend {
        Backend::Repo => pull_repo(paths, &config, &snapshot)?,
        Backend::Gist => pull_gist(&config, &snapshot)?,
    }
    restore_snapshot(paths, &snapshot, config.mode, yes)?;
    println!("Backup restored. Local Codexify hooks were reattached when enabled.");
    Ok(())
}

/// Copy what gets published to `target`, and name what git ignores instead.
pub fn collect_snapshot(paths: &Paths, target: &Path) -> Result<Vec<String>> {
    fs::create_dir_all(target)?;
    let files = allowed_files(&paths.codex)?;
    let ignored = ignored_files(&paths.codex, &files)?;
    for relative in files {
        if ignored.files.contains(&relative) {
            continue;
        }
        let source = paths.codex.join(&relative);
        let destination = target.join(&relative);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut bytes = fs::read(&source)?;
        if relative == Path::new("config.toml") {
            bytes = portable_config(paths, &bytes)?;
        } else if relative == Path::new("hooks.json") {
            bytes = portable_hooks(paths, &bytes)?;
        } else {
            bytes = encode_portable(&bytes, paths.home.to_string_lossy().as_bytes());
        }
        fs::write(&destination, bytes)?;
        if command::is_executable(&source) {
            make_executable(&destination)?;
        }
    }
    Ok(ignored.names)
}

#[derive(Default)]
struct Ignored {
    files: BTreeSet<PathBuf>,
    /// The same for display, a directory standing for all it holds.
    names: Vec<String>,
}

/// Which of `files` git ignores, by the `.gitignore` files among them and the
/// user's global rules. A `.env` or a data folder was kept out of git on
/// purpose: it is never published, and a restore leaves it alone.
///
/// Git walks a copy of the tree with empty files, so that neither the rules of
/// a repository that happens to hold `root` nor the index of a skill's checkout
/// interfere. It is asked to walk rather than given the names because it may
/// spell an accented one differently from the file system.
fn ignored_files(root: &Path, files: &[PathBuf]) -> Result<Ignored> {
    let has_rules = files
        .iter()
        .any(|file| file.file_name().is_some_and(|name| name == ".gitignore"));
    let Some(program) = command::find("git") else {
        if has_rules {
            bail!("git was not found in PATH, and is needed to read .gitignore files");
        }
        return Ok(Ignored::default());
    };
    let temp = tempfile::tempdir()?;
    let git = Git {
        program,
        work: temp.path().to_path_buf(),
        bounded: false,
    };
    git.run(&["init", "--quiet"])?;
    for file in files {
        let copy = temp.path().join(file);
        if let Some(parent) = copy.parent() {
            fs::create_dir_all(parent)?;
        }
        if file.file_name().is_some_and(|name| name == ".gitignore") {
            fs::write(copy, fs::read(root.join(file))?)?;
        } else {
            fs::write(copy, "")?;
        }
    }
    let listed = git.output(&[
        "ls-files",
        "--others",
        "--ignored",
        "--exclude-standard",
        "--directory",
        "-z",
    ])?;
    let mut names: Vec<String> = Vec::new();
    for name in listed.split('\0').filter(|name| !name.is_empty()) {
        let path = temp.path().join(name);
        match name.strip_suffix('/') {
            Some(directory) => {
                fs::remove_dir_all(path)?;
                names.push(directory.to_owned());
            }
            // Git may list a directory and then what is in it
            None if path.exists() => {
                fs::remove_file(path)?;
                names.push(name.to_owned());
            }
            None => {}
        }
    }
    Ok(Ignored {
        files: files
            .iter()
            .filter(|file| !temp.path().join(file).exists())
            .cloned()
            .collect(),
        names,
    })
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
    let mut doc = raw
        .parse::<toml_edit::DocumentMut>()
        .map_err(|_| anyhow::anyhow!("invalid config.toml; backup aborted"))?;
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
    let mut result = BTreeSet::new();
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
                // backup repository), installed dependencies, and the skills
                // Codex ships and updates itself.
                let name = entry.file_name();
                name != ".git"
                    && name != "node_modules"
                    && entry.path() != root.join("skills/.system")
            });
        for entry in entries {
            let entry = entry?;
            if entry.file_type().is_file() {
                result.insert(entry.path().strip_prefix(root)?.to_path_buf());
            }
        }
    }
    Ok(result.into_iter().collect())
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
        (
            Regex::new(
                r#"(?i)(api[_-]?key|token|secret|password)['"]?\s*[=:]\s*['"]?[A-Za-z0-9_./+=-]{16,}"#,
            )?,
            "credential assignment",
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

/// `scheme://user:password@host`, as in `DATABASE_URL`. Documentation is full of
/// them, so three kinds pass: a variable or a placeholder, a stand-in word such
/// as "password", and a server on this machine or on example.com.
struct UrlPasswords {
    url: Regex,
    stand_in: Regex,
    harmless_host: Regex,
}

impl UrlPasswords {
    fn new() -> Result<Self> {
        Ok(Self {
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
                r"host|hostname|sha256|\$[({a-z_].*|\{.*)(?::[^:]*)?(?:[?#,].*)?$",
            ))?,
        })
    }

    fn found_in(&self, line: &str) -> bool {
        self.url.captures_iter(line).any(|parts| {
            !self.stand_in.is_match(&parts[1]) && !self.harmless_host.is_match(&parts[2])
        })
    }
}

/// Git for the backup cache. The snapshot is stored byte for byte, and no
/// setting of the user's own repositories may get in the way: an unattended
/// push cannot answer a passphrase prompt, and their hooks are not about it.
struct Git {
    program: PathBuf,
    work: PathBuf,
    bounded: bool,
}

impl Git {
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(&self.program);
        // After whatever the environment already configures this way
        let first: usize = std::env::var("GIT_CONFIG_COUNT")
            .ok()
            .and_then(|count| count.parse().ok())
            .unwrap_or(0);
        let settings = [
            ("commit.gpgSign", "false"),
            ("push.gpgSign", "false"),
            ("core.hooksPath", "/dev/null"),
            ("core.autocrlf", "false"),
            ("core.safecrlf", "false"),
        ];
        command.env("GIT_CONFIG_COUNT", (first + settings.len()).to_string());
        for (index, (key, value)) in (first..).zip(settings) {
            command
                .env(format!("GIT_CONFIG_KEY_{index}"), key)
                .env(format!("GIT_CONFIG_VALUE_{index}"), value);
        }
        for variable in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_PREFIX"] {
            command.env_remove(variable);
        }
        command.args(args);
        if self.work.is_dir() {
            command.current_dir(&self.work);
        }
        if self.bounded {
            // Git and ssh prompt on /dev/tty, which belongs to Codex by then.
            command.env("GIT_TERMINAL_PROMPT", "0").stdin(Stdio::null());
        }
        command
    }

    fn succeeds(&self, args: &[&str]) -> Result<bool> {
        Ok(self.command(args).output()?.status.success())
    }

    fn output(&self, args: &[&str]) -> Result<String> {
        command::checked_output(self.command(args), args)
    }

    fn run(&self, args: &[&str]) -> Result<()> {
        self.output(args).map(drop)
    }

    /// For the commands that reach the remote.
    fn transfer(&self, args: &[&str]) -> Result<()> {
        let mut command = self.command(args);
        if self.bounded && std::env::var_os("GIT_SSH").is_none() {
            let ssh = std::env::var("GIT_SSH_COMMAND")
                .or_else(|_| self.output(&["config", "core.sshCommand"]))
                .unwrap_or_else(|_| "ssh".to_owned());
            command.env("GIT_SSH_COMMAND", format!("{ssh} -o BatchMode=yes"));
        }
        command::checked_output(command, args).map(drop)
    }

    fn commit(&self, message: &str) -> Result<()> {
        let args = ["commit", "--quiet", "-m", message];
        let mut command = self.command(&args);
        for (role, name, email) in [
            ("GIT_AUTHOR_IDENT", "GIT_AUTHOR_NAME", "GIT_AUTHOR_EMAIL"),
            (
                "GIT_COMMITTER_IDENT",
                "GIT_COMMITTER_NAME",
                "GIT_COMMITTER_EMAIL",
            ),
        ] {
            if !self.succeeds(&["var", role])? {
                command
                    .env(name, "Codexify")
                    .env(email, "codexify@localhost");
            }
        }
        command::checked_output(command, &args).map(drop)
    }
}

fn push_repo(
    paths: &Paths,
    config: &BackupConfig,
    snapshot: &Path,
    left_out: &[String],
    bounded: bool,
) -> Result<()> {
    let git = prepare_repo(paths, &config.target, true, bounded)?;
    if git.succeeds(&["rev-parse", "--verify", "--quiet", "HEAD"])? {
        let published = git.output(&["ls-tree", "-r", "--name-only", "-z", "HEAD:codex"]);
        let published = published.unwrap_or_default();
        record_exposed(paths, published.split('\0').map(str::to_owned), left_out);
    }
    let destination = git.work.join("codex");
    if destination.exists() {
        fs::remove_dir_all(&destination)?;
    }
    copy_tree(snapshot, &destination)?;
    // Never `--force`: an ignore rule may be all that stands between a .env and
    // the remote. The snapshot has none of the ignored files, and names them.
    git.run(&["add", "--all", "codex"])?;
    if !git.succeeds(&["diff", "--cached", "--quiet"])? {
        git.commit("chore: update Codex backup")?;
    }
    // A previous bounded or failed push may already have committed the snapshot.
    // Always retry publishing the committed HEAD, even when the index is clean.
    git.transfer(&["push", "origin", "HEAD"])
}

fn pull_repo(paths: &Paths, config: &BackupConfig, snapshot: &Path) -> Result<()> {
    let git = prepare_repo(paths, &config.target, false, false)?;
    let source = git.work.join("codex");
    if !source
        .symlink_metadata()
        .is_ok_and(|metadata| metadata.is_dir())
    {
        bail!("remote repository does not contain a codex/ snapshot");
    }
    copy_tree(&source, snapshot)
}

/// Bring the cache to the state of the remote, whatever an earlier run left in
/// it: the watchdog may have killed that one at any point.
fn prepare_repo(paths: &Paths, target: &str, for_push: bool, bounded: bool) -> Result<Git> {
    let git = Git {
        program: command::find("git").context("git was not found in PATH")?,
        work: paths.state.join("backup-repo"),
        bounded,
    };
    if git.work.join(".git").is_dir() {
        remove_stale_locks(&git.work.join(".git"));
        if git
            .output(&["remote", "get-url", "origin"])
            .is_ok_and(|remote| remote == target)
        {
            keep_bytes_and_privacy(&git.work)?;
            git.transfer(&["fetch", "--prune", "origin"])?;
            let branch = git.output(&["symbolic-ref", "--short", "HEAD"])?;
            let remote_ref = format!("refs/remotes/origin/{branch}");
            let has_commits = git.succeeds(&["rev-parse", "--verify", "--quiet", "HEAD"])?;
            if git.succeeds(&["show-ref", "--verify", "--quiet", &remote_ref])? {
                // The next push takes a new snapshot, so a commit that never got
                // out is worth nothing to it. A restore must not guess.
                if !for_push
                    && has_commits
                    && !git.succeeds(&["merge-base", "--is-ancestor", "HEAD", &remote_ref])?
                {
                    bail!("local backup cache has unpushed commits; push before restoring");
                }
                git.run(&["reset", "--hard", "--quiet", &remote_ref])?;
                git.run(&["clean", "-ffdxq"])?;
                return Ok(git);
            }
            let remote_refs =
                git.output(&["for-each-ref", "--format=%(refname)", "refs/remotes/origin"])?;
            if for_push && remote_refs.is_empty() {
                return Ok(git);
            }
            if has_commits || remote_refs.is_empty() {
                bail!("remote backup branch is missing; cannot safely synchronize the cache");
            }
            // Killed during the clone, before HEAD followed the remote's branch
        }
        fs::remove_dir_all(&git.work)?;
    }
    fs::create_dir_all(&paths.state)?;
    let work = git.work.to_string_lossy().into_owned();
    git.transfer(&["clone", "--no-checkout", "--", target, &work])?;
    keep_bytes_and_privacy(&git.work)?;
    if git.succeeds(&["rev-parse", "--verify", "--quiet", "HEAD"])? {
        git.run(&["reset", "--hard", "--quiet"])?;
    }
    Ok(git)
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

fn push_gist(
    paths: &Paths,
    config: &BackupConfig,
    snapshot: &Path,
    left_out: &[String],
) -> Result<()> {
    let gh = command::find("gh").context("gh was not found in PATH")?;
    let mut files = Map::new();
    let mut manifest = BTreeMap::new();
    let mut executables = Vec::new();
    for entry in WalkDir::new(snapshot) {
        let entry = entry?;
        if !entry.file_type().is_file() {
            continue;
        }
        let relative = entry
            .path()
            .strip_prefix(snapshot)?
            .to_string_lossy()
            .replace('\\', "/");
        let flat = flatten_name(&relative);
        if command::is_executable(entry.path()) {
            executables.push(relative.clone());
        }
        manifest.insert(flat.clone(), relative);
        files.insert(
            flat,
            json!({"content": hex_encode(&fs::read(entry.path())?)}),
        );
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
    // A gist has no file modes. Kept out of the manifest, which older versions
    // read as a list of files.
    if !executables.is_empty() {
        files.insert(
            GIST_EXECUTABLES.to_owned(),
            json!({"content": serde_json::to_string_pretty(&executables)?}),
        );
    } else if existing["files"].get(GIST_EXECUTABLES).is_some() {
        files.insert(GIST_EXECUTABLES.to_owned(), Value::Null);
    }
    if let Some(manifest_file) = existing.pointer("/files/codexify-manifest.json") {
        let old_manifest: BTreeMap<String, String> =
            serde_json::from_str(&gist_file_content(manifest_file)?)?;
        record_exposed(paths, old_manifest.values().cloned(), left_out);
        for old_name in old_manifest.keys() {
            if !files.contains_key(old_name) {
                files.insert(old_name.clone(), Value::Null);
            }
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
    let executables: BTreeSet<String> = match files.get(GIST_EXECUTABLES) {
        Some(file) => serde_json::from_str(&gist_file_content(file)?)?,
        None => BTreeSet::new(),
    };
    for (flat, relative) in manifest {
        let safe = safe_relative(&relative)?;
        let file = files
            .get(&flat)
            .with_context(|| format!("gist file '{flat}' is missing"))?;
        let content = hex_decode(&gist_file_content(file)?)?;
        let target = snapshot.join(safe);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&target, content)?;
        if executables.contains(&relative) {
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

fn restore_snapshot(paths: &Paths, snapshot: &Path, mode: RestoreMode, yes: bool) -> Result<()> {
    let mut remote: BTreeSet<_> = allowed_files(snapshot)?.into_iter().collect();
    if remote.is_empty() {
        bail!("backup has no allow-listed files; local data was not changed");
    }
    let mut local: BTreeSet<_> = allowed_files(&paths.codex)?.into_iter().collect();
    // Never backed up, so a restore neither deletes nor replaces them
    let files: Vec<_> = local.iter().cloned().collect();
    for file in ignored_files(&paths.codex, &files)?.files {
        local.remove(&file);
        remote.remove(&file);
    }
    let mut changes = Vec::new();
    for path in &remote {
        ensure_restore_target(&paths.codex, path)?;
        let source = fs::read(snapshot.join(path))?;
        let portable = decode_portable(&source, paths.home.to_string_lossy().as_bytes());
        if path == Path::new("config.toml") || path.to_string_lossy().ends_with(".config.toml") {
            let raw = std::str::from_utf8(&portable).context("backup config is not UTF-8")?;
            if raw.parse::<toml_edit::DocumentMut>().is_err() {
                bail!("backup contains invalid TOML: {}", path.display());
            }
        } else if path == Path::new("hooks.json")
            && !serde_json::from_slice::<Value>(&portable).is_ok_and(|root| root.is_object())
        {
            bail!("backup contains invalid hooks.json");
        }
        let current = fs::read(paths.codex.join(path)).ok();
        if current.as_deref() != Some(&portable) || lacks_executable_bit(paths, snapshot, path) {
            changes.push(format!(
                "{} {}",
                if current.is_some() { "M" } else { "A" },
                path.display()
            ));
        }
    }
    if mode == RestoreMode::Mirror {
        for path in local.difference(&remote) {
            changes.push(format!("D {}", path.display()));
        }
    }
    if changes.is_empty() {
        println!("Backup is already in sync.");
        return Ok(());
    }
    println!("Restore diff:");
    for change in &changes {
        println!("  {change}");
    }
    if !yes && !confirm()? {
        bail!("restore cancelled");
    }
    let state = ManagedState::load(paths)?;
    if state.notifications_enabled {
        notify::off(paths)?;
    }
    if state.backup_hooks {
        remove_backup_hook(paths)?;
    }
    for path in &remote {
        let target = paths.codex.join(path);
        let bytes = fs::read(snapshot.join(path))?;
        let restored = decode_portable(&bytes, paths.home.to_string_lossy().as_bytes());
        atomic_write(&target, &restored, &paths.state)?;
        if lacks_executable_bit(paths, snapshot, path) {
            make_executable(&target)?;
        }
    }
    if mode == RestoreMode::Mirror {
        for path in local.difference(&remote) {
            let target = paths.codex.join(path);
            crate::fsutil::backup_before_write(&target, &paths.state)?;
            fs::remove_file(target)?;
        }
    }
    let executable = std::env::current_exe()?;
    if state.notifications_enabled {
        notify::on(paths, &executable)?;
    }
    if state.backup_hooks {
        install_backup_hook(paths, &executable)?;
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
            if let Some(parent) = destination.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(entry.path(), destination)?;
        }
    }
    Ok(())
}

fn flatten_name(relative: &str) -> String {
    format!("codexify-{}", hex_encode(relative.as_bytes()))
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
        } else if !home.is_empty() && input[index..].starts_with(home) {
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
            concat!("postgres://app:", "hunter2horse@${DB_HOST}:5432/prod"),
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
    fn gist_names_and_contents_are_injective_and_binary_safe() {
        assert_ne!(flatten_name("skills/a_/b"), flatten_name("skills/a/_b"));
        let bytes = b"\x00\xffbinary";
        assert_eq!(hex_decode(&hex_encode(bytes)).unwrap(), bytes);
    }
}
