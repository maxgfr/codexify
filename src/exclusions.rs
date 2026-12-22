//! What the user's git excludes from the Codex home. Push, restore and the
//! report of what was published before all ask here, so they cannot disagree.
//!
//! A `.env` or a data folder was kept out of git on purpose. A file counts as
//! excluded when any repository that can see it says so:
//!
//! - the Codex home taken as a repository of its own: its `.gitignore`, the ones
//!   below it, and the user's global rules;
//! - the checkout that holds the Codex home, when `~/.codex` is linked into one:
//!   the `.gitignore` files above it, `.git/info/exclude` and the
//!   `core.excludesFile` of that checkout;
//! - a skill that is a checkout: its `.git/info/exclude` and `core.excludesFile`.
//!
//! Git gives each answer itself, by walking a tree of empty files that has the
//! same names and rules. No index is there to interfere, and a name is compared
//! as git compares it, whatever its case or Unicode form. When git cannot
//! answer, neither can Codexify, and the operation stops.

use crate::command;
use crate::git::Git;
use crate::paths::Paths;
use anyhow::{Context, Result, bail};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;

pub(crate) const RULE_FILE: &str = ".gitignore";

/// The content of the `.gitignore` of each directory that has one.
pub(crate) type Rules = BTreeMap<PathBuf, Vec<u8>>;

pub(crate) struct Exclusions {
    /// `None` when there was nothing to ask about.
    git: Option<Scratch>,
    repositories: Vec<Repository>,
    ignores_case: bool,
}

/// An empty repository, in which the trees are built one after the other.
struct Scratch {
    program: PathBuf,
    directory: tempfile::TempDir,
    ignores_case: bool,
}

#[derive(Default)]
struct Repository {
    /// The part of the Codex home it holds
    below: PathBuf,
    /// Where that part is in the repository
    prefix: PathBuf,
    /// The rules between the top of the repository and that part
    above: Rules,
    /// `.git/info/exclude`
    exclude: Vec<u8>,
    /// The file that `core.excludesFile` names
    excludes_file: Vec<u8>,
}

impl Exclusions {
    /// `local` are the allow-listed files of the Codex home.
    pub(crate) fn new(paths: &Paths, local: &BTreeSet<PathBuf>) -> Result<Self> {
        let ignores_case = local
            .first()
            .is_some_and(|name| ignores_case(&paths.codex, name));
        let mut result = Self {
            git: None,
            repositories: Vec::new(),
            ignores_case,
        };
        if local.is_empty() {
            return Ok(result);
        }
        let program = command::find("git").context(
            "git was not found in PATH; without it Codexify cannot tell which files your ignore \
             rules exclude, so nothing was changed. Install git and run this again",
        )?;
        let scratch = Scratch::new(program.clone(), ignores_case)?;
        let own = Repository {
            // What the user's template for new repositories puts there
            exclude: read_rule_file(&scratch.git_directory().join("info/exclude"))?
                .unwrap_or_default(),
            excludes_file: excludes_file(&scratch.git(scratch.directory.path()), paths)?,
            ..Repository::default()
        };
        let mut others = Vec::new();
        let home = fs::canonicalize(&paths.codex)?;
        for top in home.ancestors() {
            if is_checkout(top)? {
                let prefix = home.strip_prefix(top)?.to_path_buf();
                let mut above = Rules::new();
                for directory in prefix.ancestors().skip(1) {
                    if let Some(rules) = read_rule_file(&top.join(directory).join(RULE_FILE))? {
                        above.insert(directory.to_path_buf(), rules);
                    }
                }
                others.push(Repository {
                    prefix,
                    above,
                    ..Repository::load(&program, paths, top)?
                });
                break;
            }
        }
        for directory in directories(local) {
            if directory != Path::new("") && is_checkout(&paths.codex.join(&directory))? {
                let repository = Repository::load(&program, paths, &paths.codex.join(&directory))?;
                others.push(Repository {
                    below: directory,
                    ..repository
                });
            }
        }
        result.repositories.push(own);
        result.repositories.append(&mut others);
        result.git = Some(scratch);
        Ok(result)
    }

    /// Which of `names` are excluded, given the `.gitignore` files of the Codex
    /// home. The files need not exist, so that what a backup holds, or what a
    /// restore would leave, can be asked about too.
    pub(crate) fn among(
        &self,
        names: &BTreeSet<PathBuf>,
        rules: &Rules,
    ) -> Result<BTreeSet<PathBuf>> {
        let mut excluded = BTreeSet::new();
        let Some(scratch) = &self.git else {
            return Ok(excluded);
        };
        for (index, repository) in self.repositories.iter().enumerate() {
            if index > 0 && !repository.adds_to(&self.repositories[0], rules) {
                continue;
            }
            let mut waiting: Vec<_> = names
                .iter()
                .filter_map(|name| {
                    let below = name.strip_prefix(&repository.below).ok()?;
                    Some((name.clone(), repository.prefix.join(below)))
                })
                .collect();
            while !waiting.is_empty() {
                let count = waiting.len();
                waiting = scratch
                    .walk(repository, waiting, rules, &mut excluded)
                    .context(
                        "git could not tell which files your ignore rules exclude, so nothing was \
                         changed. Check that 'git status' works in a new repository, then run \
                         this again",
                    )?;
                if waiting.len() == count {
                    bail!("cannot lay out the backed up files to read the ignore rules");
                }
            }
        }
        Ok(excluded)
    }

    /// Whether git reads the file at `path` as rules.
    pub(crate) fn is_rule_file(&self, path: &Path) -> bool {
        path.file_name().is_some_and(|name| {
            name == RULE_FILE || self.ignores_case && name.eq_ignore_ascii_case(RULE_FILE)
        })
    }
}

impl Repository {
    /// Whether it can exclude more than `own`, the Codex home on its own. It
    /// cannot when it has no other rules than the `.gitignore` files in it and
    /// the same global ones, with two exceptions: a global rule with a slash is
    /// about the top of each repository, and a `!` above it is not for it.
    fn adds_to(&self, own: &Self, rules: &Rules) -> bool {
        let anchored = |line: &[u8]| {
            let line = line.trim_ascii_end();
            line.strip_suffix(b"/").unwrap_or(line).contains(&b'/')
        };
        !self.above.is_empty()
            || has_rules(&self.exclude)
            || self.excludes_file != own.excludes_file
            || own.excludes_file.split(|byte| *byte == b'\n').any(anchored)
            || own.exclude.contains(&b'!')
            || self.below.ancestors().skip(1).any(|directory| {
                rules
                    .get(directory)
                    .is_some_and(|content| content.contains(&b'!'))
            })
    }

    fn load(program: &Path, paths: &Paths, top: &Path) -> Result<Self> {
        let git = Git::new(program.to_path_buf(), top.to_path_buf(), false).environment(
            // This checkout and no other one
            "GIT_CEILING_DIRECTORIES",
            top.parent().unwrap_or(top),
        );
        let load = || -> Result<Self> {
            let exclude = git.bytes(&["rev-parse", "--git-path", "info/exclude"])?;
            let exclude = path_from_git(exclude.strip_suffix(b"\n").unwrap_or(&exclude))?;
            Ok(Self {
                exclude: read_rule_file(&top.join(exclude))?.unwrap_or_default(),
                excludes_file: excludes_file(&git, paths)?,
                ..Self::default()
            })
        };
        load().with_context(|| {
            format!(
                "git could not read the ignore rules of the checkout {}, so nothing was changed. \
                 Run 'git status' in that folder and fix what it reports, then run this again",
                top.display()
            )
        })
    }
}

impl Scratch {
    fn new(program: PathBuf, ignores_case: bool) -> Result<Self> {
        let scratch = Self {
            program,
            directory: tempfile::tempdir()?,
            ignores_case,
        };
        let tree = tempfile::tempdir_in(scratch.directory.path())?;
        scratch
            .git(tree.path())
            .run(&["init", "--quiet"])
            .context("git could not start, and is needed to read your ignore rules")?;
        fs::create_dir_all(scratch.git_directory().join("info"))?;
        Ok(scratch)
    }

    fn git_directory(&self) -> PathBuf {
        self.directory.path().join("git")
    }

    fn excludes_file(&self) -> PathBuf {
        self.directory.path().join("excludes")
    }

    /// The names in `tree` cannot reach the repository's own files.
    fn git(&self, tree: &Path) -> Git {
        Git::new(self.program.clone(), tree.to_path_buf(), false)
            .environment("GIT_DIR", self.git_directory())
            .environment("GIT_WORK_TREE", tree)
            .setting("core.ignoreCase", self.ignores_case.to_string())
    }

    /// Add those of `names` that are excluded. Returns the ones that have no
    /// place next to the others, such as a file where another one needs a
    /// directory: a remote's history can hold both.
    fn walk(
        &self,
        repository: &Repository,
        names: Vec<(PathBuf, PathBuf)>,
        rules: &Rules,
        excluded: &mut BTreeSet<PathBuf>,
    ) -> Result<Vec<(PathBuf, PathBuf)>> {
        let directory = tempfile::tempdir_in(self.directory.path())?;
        let tree = directory.path();
        let git = self
            .git(tree)
            .setting("core.excludesFile", self.excludes_file().to_string_lossy());
        fs::write(
            self.git_directory().join("info/exclude"),
            &repository.exclude,
        )?;
        fs::write(self.excludes_file(), &repository.excludes_file)?;
        if repository.prefix != Path::new("") {
            fs::create_dir_all(tree.join(&repository.prefix))?;
            self.set_aside_rules_about(&git, tree, repository)?;
        }

        let mut placed = Vec::new();
        let mut waiting = Vec::new();
        for (name, place) in names {
            let path = tree.join(&place);
            let created = path
                .parent()
                .map_or(Ok(()), fs::create_dir_all)
                .and_then(|()| fs::File::create_new(&path));
            match created {
                Ok(_) => placed.push((name, path)),
                Err(error)
                    if matches!(
                        error.kind(),
                        ErrorKind::AlreadyExists
                            | ErrorKind::NotADirectory
                            | ErrorKind::IsADirectory
                    ) =>
                {
                    waiting.push((name, place));
                }
                Err(error) => return Err(error.into()),
            }
        }
        for (directory, content) in rules {
            if let Ok(below) = directory.strip_prefix(&repository.below) {
                let directory = tree.join(&repository.prefix).join(below);
                if directory.is_dir() && !directory.join(RULE_FILE).is_dir() {
                    fs::write(directory.join(RULE_FILE), content)?;
                }
            }
        }

        let listed = git.bytes(&[
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "-z",
        ])?;
        for name in listed.split(|byte| *byte == 0) {
            if !name.is_empty() {
                fs::remove_file(tree.join(path_from_git(name)?))?;
            }
        }
        for (name, path) in placed {
            if !path.try_exists()? {
                excluded.insert(name);
            }
        }
        Ok(waiting)
    }

    /// A checkout may ignore the Codex home as a whole, which would exclude all
    /// of it. The user linked it there and asked for a backup, so each rule that
    /// is about the folder itself, or one above it, is set aside, and the others
    /// are applied.
    fn set_aside_rules_about(&self, git: &Git, tree: &Path, repository: &Repository) -> Result<()> {
        // Git may spell an accented name differently from the file system
        let probe = tree.join(&repository.prefix).join("probe");
        fs::write(&probe, "")?;
        let mut folder = git.bytes(&["ls-files", "--others", "-z"])?;
        fs::remove_file(&probe)?;
        let Some(length) = folder.strip_suffix(b"/probe\0").map(<[u8]>::len) else {
            bail!("git did not list the Codex home in its checkout");
        };
        folder.truncate(length);
        folder.push(0);

        for (directory, content) in &repository.above {
            fs::write(tree.join(directory).join(RULE_FILE), content)?;
        }
        loop {
            let mut child = git
                .command(&["check-ignore", "--no-index", "--verbose", "-z", "--stdin"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()?;
            child
                .stdin
                .take()
                .context("failed to open git stdin")?
                .write_all(&folder)?;
            let output = child.wait_with_output()?;
            match output.status.code() {
                Some(1) => return Ok(()),
                Some(0) => {}
                _ => bail!("git check-ignore failed"),
            }
            let mut fields = output.stdout.split(|byte| *byte == 0);
            let (Some(source), Some(line), Some(pattern)) =
                (fields.next(), fields.next(), fields.next())
            else {
                bail!("git check-ignore gave no rule");
            };
            if pattern.starts_with(b"!") {
                return Ok(());
            }
            let source = tree.join(path_from_git(source)?);
            let line: usize = std::str::from_utf8(line)?.parse()?;
            let content = fs::read(&source)?;
            let mut lines: Vec<_> = content.split(|byte| *byte == b'\n').collect();
            match line.checked_sub(1).and_then(|index| lines.get_mut(index)) {
                Some(rule) if !rule.is_empty() && source.starts_with(self.directory.path()) => {
                    *rule = b"";
                }
                _ => bail!("git check-ignore named a rule that is not there"),
            }
            fs::write(&source, lines.join(&b'\n'))?;
        }
    }
}

/// The `.gitignore` files that apply to `names` below `root`, read the way git
/// opens them: on a file system that ignores case, `.GITIGNORE` is one.
pub(crate) fn read_rules(root: &Path, names: &BTreeSet<PathBuf>) -> Result<Rules> {
    let mut rules = Rules::new();
    for directory in directories(names) {
        if let Some(content) = read_rule_file(&root.join(&directory).join(RULE_FILE))? {
            rules.insert(directory, content);
        }
    }
    Ok(rules)
}

/// `None` when there is no such file. One that is there but cannot be read is
/// an error: what it excludes would be published.
pub(crate) fn read_rule_file(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(content) => Ok(Some(content)),
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::NotFound | ErrorKind::NotADirectory | ErrorKind::IsADirectory
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error).with_context(|| {
            format!(
                "cannot read the ignore rules in {}, so nothing was changed; make it readable and \
                 run this again",
                path.display()
            )
        }),
    }
}

/// Every directory that holds one of `names`, the root (an empty path) included.
pub(crate) fn directories(names: &BTreeSet<PathBuf>) -> BTreeSet<PathBuf> {
    names
        .iter()
        .flat_map(|name| name.ancestors().skip(1))
        .map(Path::to_path_buf)
        .collect()
}

/// `excluded` for display, a directory standing for all it holds.
pub(crate) fn topmost(names: &BTreeSet<PathBuf>, excluded: &BTreeSet<PathBuf>) -> Vec<String> {
    let kept = directories(&names.difference(excluded).cloned().collect());
    excluded
        .iter()
        .map(|name| {
            let mut above: Vec<_> = name.ancestors().collect();
            above.pop();
            above
                .into_iter()
                .rev()
                .find(|directory| !kept.contains(*directory))
                .unwrap_or(name)
                .to_string_lossy()
                .into_owned()
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Whether two paths lead to one file, whatever their spelling.
pub(crate) fn same_file(left: &Path, right: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let identity = |path: &Path| path.metadata().map(|meta| (meta.dev(), meta.ino())).ok();
        identity(left).is_some_and(|left| Some(left) == identity(right))
    }
    #[cfg(not(unix))]
    fs::canonicalize(left).is_ok_and(|left| Some(left) == fs::canonicalize(right).ok())
}

fn ignores_case(root: &Path, existing: &Path) -> bool {
    let Some(name) = existing.iter().next() else {
        return false;
    };
    let swapped: String = name
        .to_string_lossy()
        .chars()
        .map(|letter| {
            if letter.is_ascii_lowercase() {
                letter.to_ascii_uppercase()
            } else {
                letter.to_ascii_lowercase()
            }
        })
        .collect();
    same_file(&root.join(name), &root.join(swapped))
}

/// Whether git would take `directory` for the top of a checkout. A `.git` file
/// that leads nowhere is what a copied submodule leaves: it has no rules.
fn is_checkout(directory: &Path) -> Result<bool> {
    let git = directory.join(".git");
    match fs::metadata(&git) {
        Ok(metadata) if metadata.is_dir() => Ok(git.join("HEAD").symlink_metadata().is_ok()),
        Ok(_) => {
            let content = fs::read(&git)
                .with_context(|| format!("cannot read {}; make it readable", git.display()))?;
            let content = content.trim_ascii_end();
            Ok(match content.strip_prefix(b"gitdir:") {
                Some(target) => directory
                    .join(path_from_git(target.trim_ascii_start())?)
                    .exists(),
                None => false,
            })
        }
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            Ok(false)
        }
        Err(error) => {
            Err(error).with_context(|| format!("cannot read {}; make it readable", git.display()))
        }
    }
}

/// The content of the file that `core.excludesFile` names where `git` runs, or
/// of the one git reads when it names none.
fn excludes_file(git: &Git, paths: &Paths) -> Result<Vec<u8>> {
    let args = ["config", "--type=path", "-z", "--get", "core.excludesFile"];
    let output = git.command(&args).output()?;
    let path = match output.status.code() {
        Some(0) => {
            let value = output.stdout.strip_suffix(b"\0").unwrap_or(&output.stdout);
            if value.is_empty() {
                return Ok(Vec::new());
            }
            git.work().join(path_from_git(value)?)
        }
        // Not set
        Some(1) => std::env::var_os("XDG_CONFIG_HOME")
            .filter(|directory| !directory.is_empty())
            .map_or_else(|| paths.home.join(".config"), PathBuf::from)
            .join("git/ignore"),
        _ => bail!(
            "git could not read its configuration, and is needed to read your ignore rules; run \
             'git config --list' to see why, then run this again"
        ),
    };
    Ok(read_rule_file(&path)?.unwrap_or_default())
}

fn has_rules(content: &[u8]) -> bool {
    content
        .split(|byte| *byte == b'\n')
        .map(<[u8]>::trim_ascii)
        .any(|line| !line.is_empty() && !line.starts_with(b"#"))
}

pub(crate) fn path_from_git(bytes: &[u8]) -> Result<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Ok(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
    }
    #[cfg(not(unix))]
    Ok(PathBuf::from(std::str::from_utf8(bytes)?))
}
