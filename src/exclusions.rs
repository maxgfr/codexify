//! What the user's git excludes from the Codex home. Push, restore and the
//! report of what was published before all ask here, so they cannot disagree.
//!
//! A `.env` or a data folder was kept out of git on purpose. A file counts as
//! excluded when any repository that can see it says so:
//!
//! - the Codex home taken as a repository of its own: its `.gitignore`, the ones
//!   below it, and the user's global rules;
//! - every checkout that holds the Codex home, such as dotfiles it is linked into,
//!   and one around that: the `.gitignore` files above it, `.git/info/exclude` and
//!   the `core.excludesFile` of each;
//! - a skill that is a checkout: its `.git/info/exclude` and `core.excludesFile`.
//!
//! Git gives each answer itself, in two ways that are added up. A checkout is
//! asked where it is, with its own configuration. And every repository is laid out
//! again as a tree of empty files with the same names, rules and settings: that
//! one also answers for the Codex home, which need not be a checkout, for rules
//! that a restore would bring, and for a name that git spells in another Unicode
//! form. When git cannot answer, neither can Codexify, and the operation stops.
//!
//! Git disregards a `.gitignore` that is a symbolic link, and older versions did
//! not. What such a file excludes is excluded, but it takes nothing back from the
//! other rules.

use crate::command;
use crate::git::Git;
use crate::paths::Paths;
use anyhow::{Context, Result, bail};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{ErrorKind, Seek, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::rc::Rc;

pub(crate) const RULE_FILE: &str = ".gitignore";

const NO_GIT: &str = "git was not found in PATH; without it Codexify cannot tell which files your \
     ignore rules exclude, so nothing was changed. Install git and run this again";

/// The content of the `.gitignore` of each directory that has one.
pub(crate) type Rules = BTreeMap<PathBuf, Vec<u8>>;

/// The content of files, by where they are.
pub(crate) type Files = BTreeMap<PathBuf, Vec<u8>>;

/// How many links to follow for a file that is not there.
const LINKS: u8 = 8;

pub(crate) struct Exclusions {
    paths: Paths,
    /// Files that a restore is about to add, by where they will be
    coming: Files,
    scratch: Scratch,
    /// The Codex home on its own, then the checkouts that hold it
    around: Vec<Rc<Repository>>,
    /// The checkouts below, by directory. They are looked for where a question is
    /// asked, so that one without any file to back up is not missed.
    below: RefCell<BTreeMap<PathBuf, Option<Rc<Repository>>>>,
    ignores_case: bool,
}

/// An empty repository, in which the trees are built one after the other.
struct Scratch {
    program: PathBuf,
    directory: tempfile::TempDir,
}

#[derive(Default)]
struct Repository {
    /// The checkout, to ask it where it is
    checkout: Option<Git>,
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
    /// `core.ignoreCase`
    ignores_case: bool,
    /// Where the rules and the configuration come from: files, and the folders git
    /// keeps its own in. The `.gitignore` files below are not among them.
    sources: Vec<PathBuf>,
}

/// Everything that decides what is excluded, by where it comes from. While it
/// stays the same, so does the answer about any file, even one that is not there
/// yet.
pub(crate) type Protection = BTreeMap<(PathBuf, &'static str), Vec<u8>>;

impl Exclusions {
    /// `local` are the allow-listed files of the Codex home.
    pub(crate) fn new(paths: &Paths, local: &BTreeSet<PathBuf>) -> Result<Self> {
        Self::once(paths, local, Files::new())
    }

    /// The same once `coming` are there: see `awaited`. Only `with` knows of them,
    /// as `now` also asks git where the files are.
    pub(crate) fn once(paths: &Paths, local: &BTreeSet<PathBuf>, coming: Files) -> Result<Self> {
        let ignores_case = ignores_case(&paths.codex, local.first());
        let home = match fs::canonicalize(&paths.codex) {
            Ok(home) => home,
            Err(error) if error.kind() == ErrorKind::NotFound => paths.codex.clone(),
            Err(error) => return Err(error.into()),
        };
        let program = command::find("git").context(NO_GIT)?;
        let scratch = Scratch::new(program.clone())?;
        // As if it were a repository, a relative `core.excludesFile` included
        let git = scratch.git(scratch.directory.path());
        let configuration = Configuration::read(&git, &paths.codex, paths, &coming)?;
        let own = Repository {
            // What the user's template for new repositories puts there
            exclude: read_rule_file(&scratch.git_directory().join("info/exclude"))?
                .unwrap_or_default(),
            excludes_file: configuration.excludes_file,
            ignores_case,
            sources: configuration.sources,
            ..Repository::default()
        };
        let mut result = Self {
            paths: paths.clone(),
            coming,
            scratch,
            around: vec![Rc::new(own)],
            below: RefCell::default(),
            ignores_case,
        };
        for top in home.ancestors() {
            if git_directory(top)?.is_some() {
                result.add_enclosing(&program, top, home.strip_prefix(top)?)?;
            }
        }
        Ok(result)
    }

    fn add_enclosing(&mut self, program: &Path, top: &Path, prefix: &Path) -> Result<()> {
        let mut repository = Repository::load(program, &self.paths, top, &self.coming)?;
        repository.prefix = prefix.to_path_buf();
        let mut linked = Vec::new();
        for directory in prefix.ancestors().skip(1) {
            let path = top.join(directory).join(RULE_FILE);
            if let Some(content) = read_rule_file(&path)? {
                repository.sources.push(path.clone());
                if path.is_symlink() {
                    linked.push(Repository {
                        prefix: prefix.to_path_buf(),
                        above: Rules::from([(directory.to_path_buf(), content)]),
                        ignores_case: repository.ignores_case,
                        ..Repository::default()
                    });
                } else {
                    repository.above.insert(directory.to_path_buf(), content);
                }
            }
        }
        // Where the checkout ignores the Codex home as a whole, its own answer
        // is the same for every file: see `set_aside_rules_about`
        let folder = BTreeMap::from([(prefix.to_path_buf(), prefix.to_path_buf())]);
        if prefix != Path::new("") && !repository.excluded_in_place(folder)?.is_empty() {
            repository.checkout = None;
        }
        self.around.push(Rc::new(repository));
        self.around.extend(linked.into_iter().map(Rc::new));
        Ok(())
    }

    /// Which of `names` are excluded as things are. The files need not exist, so
    /// that what a backup holds can be asked about too. `added` are `.gitignore`
    /// files for directories that have none here.
    pub(crate) fn now(
        &self,
        names: &BTreeSet<PathBuf>,
        added: &Rules,
    ) -> Result<BTreeSet<PathBuf>> {
        let mut excluded = self.with(names, added)?;
        for repository in self.repositories_in(&directories(names))? {
            excluded.append(&mut repository.excluded_in_place(repository.places(names))?);
        }
        Ok(excluded)
    }

    /// Which of `names` would be excluded once `added` are there.
    pub(crate) fn with(
        &self,
        names: &BTreeSet<PathBuf>,
        added: &Rules,
    ) -> Result<BTreeSet<PathBuf>> {
        let mut excluded = BTreeSet::new();
        if names.is_empty() {
            return Ok(excluded);
        }
        let (here, linked) = self.rules_in(&directories(names))?;
        let mut rules = added.clone();
        rules.extend(here);
        for (index, repository) in self
            .repositories_in(&directories(names))?
            .iter()
            .enumerate()
        {
            if index == 0 || repository.adds_to(&self.around[0], &rules) {
                self.scratch.ask(repository, names, &rules, &mut excluded)?;
            }
        }
        let alone = Repository {
            ignores_case: self.ignores_case,
            ..Repository::default()
        };
        for rule in linked {
            self.scratch
                .ask(&alone, names, &Rules::from([rule]), &mut excluded)?;
        }
        Ok(excluded)
    }

    /// The `.gitignore` files in `directories`, and those that are links.
    fn rules_in(&self, directories: &BTreeSet<PathBuf>) -> Result<(Rules, Rules)> {
        let (mut rules, mut linked) = (Rules::new(), Rules::new());
        for directory in directories {
            let path = self.paths.codex.join(directory).join(RULE_FILE);
            if let Some(content) = read_or_coming(&path, &self.coming)? {
                let kind = if path.is_symlink() {
                    &mut linked
                } else {
                    &mut rules
                };
                kind.insert(directory.clone(), content);
            }
        }
        Ok((rules, linked))
    }

    fn repositories_in(&self, directories: &BTreeSet<PathBuf>) -> Result<Vec<Rc<Repository>>> {
        let mut result = self.around.clone();
        let mut known = self.below.borrow_mut();
        for directory in directories {
            if directory == Path::new("") {
                continue;
            }
            if !known.contains_key(directory) {
                let top = self.paths.codex.join(directory);
                let repository = if git_directory(&top)?.is_some() {
                    let program = &self.scratch.program;
                    let mut repository =
                        Repository::load(program, &self.paths, &top, &self.coming)?;
                    repository.below.clone_from(directory);
                    Some(Rc::new(repository))
                } else {
                    None
                };
                known.insert(directory.clone(), repository);
            }
            result.extend(known[directory].clone());
        }
        Ok(result)
    }

    /// Those of `files` that say what is excluded, wherever they are: each
    /// `.gitignore`, what one links to, what the configuration of a repository
    /// names or is read from, and what git keeps for itself. A restore leaves them
    /// alone. `directories` are all those of the Codex home, as a checkout without
    /// any file has rules too, for the files to come.
    pub(crate) fn rule_files(
        &self,
        files: &BTreeSet<PathBuf>,
        directories: &BTreeSet<PathBuf>,
    ) -> Result<BTreeSet<PathBuf>> {
        if files.is_empty() {
            return Ok(BTreeSet::new());
        }
        let home = fs::canonicalize(&self.paths.codex)?;
        let (_, linked) = self.rules_in(directories)?;
        let repositories = self.repositories_in(directories)?;
        let sources: BTreeSet<_> = repositories
            .iter()
            .flat_map(|repository| repository.sources.iter().cloned())
            .chain(
                linked
                    .keys()
                    .map(|directory| home.join(directory).join(RULE_FILE)),
            )
            .filter_map(|source| fs::canonicalize(source).ok())
            .filter(|source| source.starts_with(&home))
            .collect();
        Ok(files
            .iter()
            .filter(|file| {
                self.is_rule_file(file)
                    || !sources.is_empty()
                        && fs::canonicalize(home.join(file))
                            .is_ok_and(|file| file.ancestors().any(|part| sources.contains(part)))
            })
            .cloned()
            .collect())
    }

    /// Those of `files` that are not here yet, but that a link or a configuration
    /// names: git reads its rules from them as soon as they are there.
    pub(crate) fn awaited(
        &self,
        files: &BTreeSet<PathBuf>,
        directories: &BTreeSet<PathBuf>,
    ) -> Result<BTreeMap<PathBuf, PathBuf>> {
        let Ok(home) = fs::canonicalize(&self.paths.codex) else {
            return Ok(BTreeMap::new());
        };
        let links = directories
            .iter()
            .map(|directory| home.join(directory).join(RULE_FILE))
            .filter(|file| file.is_symlink());
        Ok(self
            .repositories_in(directories)?
            .iter()
            .flat_map(|repository| repository.sources.iter().cloned())
            .chain(links)
            .filter(|source| !source.exists())
            .filter_map(|source| {
                let place = destination(&source, LINKS);
                let name = place.strip_prefix(&home).ok()?.to_path_buf();
                files.contains(&name).then_some((name, place))
            })
            .collect())
    }

    /// See `Protection`.
    pub(crate) fn protection(&self, directories: &BTreeSet<PathBuf>) -> Result<Protection> {
        let mut result = Protection::new();
        let (rules, linked) = self.rules_in(directories)?;
        for (kind, rules) in [("rules", rules), ("linked rules", linked)] {
            result.extend(
                rules
                    .into_iter()
                    .map(|(path, content)| ((path, kind), content)),
            );
        }
        for (index, repository) in self.repositories_in(directories)?.into_iter().enumerate() {
            // One around the Codex home is known by its place in the list
            let place = if index < self.around.len() {
                PathBuf::from(format!("/{index}"))
            } else {
                repository.below.clone()
            };
            for (directory, content) in &repository.above {
                result.insert((place.join(directory), "rules above"), content.clone());
            }
            result.insert((place.clone(), "exclude"), repository.exclude.clone());
            result.insert(
                (place.clone(), "excludes file"),
                repository.excludes_file.clone(),
            );
            // For the Codex home on its own, it is only what the file system does
            if repository.checkout.is_some() {
                let ignores_case = repository.ignores_case.to_string();
                result.insert((place, "ignores case"), ignores_case.into_bytes());
            }
        }
        Ok(result)
    }

    /// Those of `names` that a `.gitignore` of the Codex home takes back by name,
    /// as `!.env` does and `!*.local` does not: the user knows about them.
    pub(crate) fn named_back(&self, names: &BTreeSet<PathBuf>) -> Result<BTreeSet<PathBuf>> {
        let mut result = BTreeSet::new();
        let (rules, _) = self.rules_in(&directories(names))?;
        let own = &self.around[0];
        for name in names {
            let place = vec![(name.clone(), name.clone())];
            let laid_out = self.scratch.lay_out(own, place, &rules)?;
            let mut asked = path_to_git(name)?.to_vec();
            asked.push(0);
            if deciding_rule(&laid_out.git, &asked)?.is_some_and(|rule| rule.names_a_file_back()) {
                result.insert(name.clone());
            }
        }
        Ok(result)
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
            || self.ignores_case != own.ignores_case
            || own.exclude.contains(&b'!')
            || self.below.ancestors().skip(1).any(|directory| {
                rules
                    .get(directory)
                    .is_some_and(|content| content.contains(&b'!'))
            })
    }

    fn load(program: &Path, paths: &Paths, top: &Path, coming: &Files) -> Result<Self> {
        let git = Git::new(program.to_path_buf(), top.to_path_buf(), false).environment(
            // This checkout and no other one
            "GIT_CEILING_DIRECTORIES",
            top.parent().unwrap_or(top),
        );
        let load = || -> Result<Self> {
            let exclude = git.bytes(&["rev-parse", "--git-path", "info/exclude"])?;
            let exclude = path_from_git(exclude.strip_suffix(b"\n").unwrap_or(&exclude))?;
            let exclude = top.join(exclude);
            // What it is worth without `HEAD` or `commondir`, for a folder of git
            // that is elsewhere
            let mut folders: Vec<_> = git_directory(top)?.into_iter().collect();
            folders.extend(exclude.ancestors().nth(2).map(Path::to_path_buf));
            let mut configuration = Configuration::read(&git, top, paths, coming)?;
            let content = read_or_coming(&exclude, coming)?.unwrap_or_default();
            configuration.sources.push(exclude);
            configuration.sources.extend(folders);
            Ok(Self {
                exclude: content,
                excludes_file: configuration.excludes_file,
                ignores_case: configuration.ignores_case,
                sources: configuration.sources,
                ..Self::default()
            })
        };
        let mut repository = load().with_context(|| unreadable(top))?;
        repository.checkout = Some(git);
        Ok(repository)
    }

    /// Where `names` are in this repository, for those it holds. It does not hold
    /// its own folder, which a history names where it was a submodule.
    fn places(&self, names: &BTreeSet<PathBuf>) -> BTreeMap<PathBuf, PathBuf> {
        names
            .iter()
            .filter_map(|name| {
                let below = name.strip_prefix(&self.below).ok()?;
                (below != Path::new("")).then(|| (self.prefix.join(below), name.clone()))
            })
            .collect()
    }

    /// The names that the checkout excludes, given by their places in it.
    fn excluded_in_place(
        &self,
        mut names: BTreeMap<PathBuf, PathBuf>,
    ) -> Result<BTreeSet<PathBuf>> {
        let mut excluded = BTreeSet::new();
        let Some(git) = &self.checkout else {
            return Ok(excluded);
        };
        // Git stops at a name beyond a symbolic link, which it cannot hold. The
        // scratch tree answers for it.
        for directory in directories(&names.keys().cloned().collect()) {
            if directory != Path::new("") && git.work().join(&directory).is_symlink() {
                names.retain(|place, _| !place.starts_with(&directory));
            }
        }
        if names.is_empty() {
            return Ok(excluded);
        }
        let ask = || -> Result<Vec<u8>> {
            // Not a pipe: git answers before it has read everything
            let mut list = tempfile::tempfile()?;
            for place in names.keys() {
                list.write_all(path_to_git(place)?)?;
                list.write_all(b"\0")?;
            }
            list.rewind()?;
            let output = git
                .command(&["check-ignore", "--no-index", "--stdin", "-z"])
                .stdin(list)
                .output()?;
            match output.status.code() {
                Some(0 | 1) => Ok(output.stdout),
                _ => bail!("git check-ignore failed"),
            }
        };
        let answer = ask().with_context(|| unreadable(git.work()))?;
        for place in answer.split(|byte| *byte == 0) {
            if !place.is_empty() {
                let name = names.get(&path_from_git(place)?);
                excluded.insert(name.context("git named an unknown file")?.clone());
            }
        }
        Ok(excluded)
    }
}

fn unreadable(top: &Path) -> String {
    format!(
        "git could not read the ignore rules of the checkout {}, so nothing was changed. Run \
         'git status' in that folder and fix what it reports, then run this again",
        top.display()
    )
}

/// See `Scratch::lay_out`.
struct LaidOut {
    directory: tempfile::TempDir,
    git: Git,
    /// By name, where each file is
    placed: Vec<(PathBuf, PathBuf)>,
    waiting: Vec<(PathBuf, PathBuf)>,
}

/// The last rule that matches a file.
struct Rule {
    source: PathBuf,
    line: usize,
    pattern: Vec<u8>,
}

impl Rule {
    /// With a wildcard it is about files in general, whatever else it spells out.
    fn names_a_file_back(&self) -> bool {
        let Some(pattern) = self.pattern.strip_prefix(b"!") else {
            return false;
        };
        let last = pattern.rsplit(|byte| *byte == b'/').next().unwrap_or(b"");
        !last.is_empty() && !last.iter().any(|byte| b"*?[".contains(byte))
    }
}

/// `name` ends with a zero byte.
fn deciding_rule(git: &Git, name: &[u8]) -> Result<Option<Rule>> {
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
        .write_all(name)?;
    let output = child.wait_with_output()?;
    match output.status.code() {
        Some(0 | 1) if output.stdout.is_empty() => return Ok(None),
        Some(0 | 1) => {}
        _ => bail!("git check-ignore failed"),
    }
    let mut fields = output.stdout.split(|byte| *byte == 0);
    let (Some(source), Some(line), Some(pattern)) = (fields.next(), fields.next(), fields.next())
    else {
        bail!("git check-ignore gave no rule");
    };
    Ok(Some(Rule {
        source: path_from_git(source)?,
        line: std::str::from_utf8(line)?.parse()?,
        pattern: pattern.to_vec(),
    }))
}

impl Scratch {
    fn new(program: PathBuf) -> Result<Self> {
        let scratch = Self {
            program,
            directory: tempfile::tempdir()?,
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
    }

    /// Add those of `names` that `repository` excludes, given the `.gitignore`
    /// files of the Codex home.
    fn ask(
        &self,
        repository: &Repository,
        names: &BTreeSet<PathBuf>,
        rules: &Rules,
        excluded: &mut BTreeSet<PathBuf>,
    ) -> Result<()> {
        let mut waiting: Vec<_> = repository
            .places(names)
            .into_iter()
            .map(|(place, name)| (name, place))
            .collect();
        while !waiting.is_empty() {
            let count = waiting.len();
            waiting = self.walk(repository, waiting, rules, excluded).context(
                "git could not tell which files your ignore rules exclude, so nothing was \
                 changed. Check that 'git status' works in a new repository, then run this again",
            )?;
            if waiting.len() == count {
                bail!("cannot lay out the backed up files to read the ignore rules");
            }
        }
        Ok(())
    }

    /// A tree of empty files at the places of `names`, with the rules. Left out are
    /// the ones that have no place next to the others, such as a file where another
    /// one needs a directory: a remote's history can hold both.
    fn lay_out(
        &self,
        repository: &Repository,
        names: Vec<(PathBuf, PathBuf)>,
        rules: &Rules,
    ) -> Result<LaidOut> {
        let directory = tempfile::tempdir_in(self.directory.path())?;
        let tree = directory.path();
        let git = self
            .git(tree)
            .setting("core.ignoreCase", repository.ignores_case.to_string())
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

        Ok(LaidOut {
            directory,
            git,
            placed,
            waiting,
        })
    }

    /// Add those of `names` that are excluded. Returns the ones to lay out again.
    fn walk(
        &self,
        repository: &Repository,
        names: Vec<(PathBuf, PathBuf)>,
        rules: &Rules,
        excluded: &mut BTreeSet<PathBuf>,
    ) -> Result<Vec<(PathBuf, PathBuf)>> {
        let LaidOut {
            directory,
            git,
            placed,
            waiting,
        } = self.lay_out(repository, names, rules)?;
        let listed = git.bytes(&[
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "-z",
        ])?;
        for name in listed.split(|byte| *byte == 0) {
            if !name.is_empty() {
                fs::remove_file(directory.path().join(path_from_git(name)?))?;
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
            let Some(rule) = deciding_rule(git, &folder)? else {
                return Ok(());
            };
            if rule.pattern.starts_with(b"!") {
                return Ok(());
            }
            let source = tree.join(rule.source);
            let content = fs::read(&source)?;
            let mut lines: Vec<_> = content.split(|byte| *byte == b'\n').collect();
            match rule
                .line
                .checked_sub(1)
                .and_then(|index| lines.get_mut(index))
            {
                Some(line) if !line.is_empty() && source.starts_with(self.directory.path()) => {
                    *line = b"";
                }
                _ => bail!("git check-ignore named a rule that is not there"),
            }
            fs::write(&source, lines.join(&b'\n'))?;
        }
    }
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

/// The same for a file that may be among those a restore is about to add.
fn read_or_coming(path: &Path, coming: &Files) -> Result<Option<Vec<u8>>> {
    let here = read_rule_file(path)?;
    if here.is_some() || coming.is_empty() {
        return Ok(here);
    }
    Ok(coming.get(&destination(path, LINKS)).cloned())
}

/// Where `path` leads, although the end of it may not be there yet.
fn destination(path: &Path, links: u8) -> PathBuf {
    let mut result = PathBuf::new();
    for part in path.components() {
        if part == Component::ParentDir {
            result.pop();
            continue;
        }
        result.push(part);
        if let Ok(real) = fs::canonicalize(&result) {
            result = real;
        } else if links > 0
            && let Ok(target) = fs::read_link(&result)
        {
            result.pop();
            result = destination(&result.join(target), links - 1);
        }
    }
    result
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
    identity(left).is_some_and(|left| Some(left) == identity(right))
}

#[cfg(unix)]
pub(crate) fn identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    path.metadata().map(|meta| (meta.dev(), meta.ino())).ok()
}

#[cfg(not(unix))]
pub(crate) fn identity(path: &Path) -> Option<PathBuf> {
    fs::canonicalize(path).ok()
}

/// Whether a name in `root` can be written in another case. Without any, `root` is
/// taken to be like the folder that holds it, or will.
fn ignores_case(root: &Path, existing: Option<&PathBuf>) -> bool {
    let within = existing.and_then(|existing| Some((root, existing.iter().next()?)));
    let above = root
        .ancestors()
        .filter(|folder| folder.exists())
        .find_map(|folder| Some((folder.parent()?, folder.file_name()?)));
    let Some((folder, name)) = within.or(above) else {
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
    same_file(&folder.join(name), &folder.join(swapped))
}

/// Where git keeps its own files for the checkout at `directory`, if it is one. A
/// `.git` file that leads nowhere is what a copied submodule leaves: it has no
/// rules.
fn git_directory(directory: &Path) -> Result<Option<PathBuf>> {
    let git = directory.join(".git");
    match fs::metadata(&git) {
        Ok(metadata) if metadata.is_dir() => {
            let is_checkout = git.join("HEAD").symlink_metadata().is_ok();
            Ok(is_checkout.then_some(git))
        }
        Ok(_) => {
            let content = fs::read(&git)
                .with_context(|| format!("cannot read {}; make it readable", git.display()))?;
            let Some(target) = content.trim_ascii_end().strip_prefix(b"gitdir:") else {
                return Ok(None);
            };
            let target = directory.join(path_from_git(target.trim_ascii_start())?);
            Ok(target.exists().then_some(target))
        }
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            Ok(None)
        }
        Err(error) => {
            Err(error).with_context(|| format!("cannot read {}; make it readable", git.display()))
        }
    }
}

/// What the configuration of a repository says about the rules.
struct Configuration {
    /// The content of the file that `core.excludesFile` names, or of the one git
    /// reads when it names none
    excludes_file: Vec<u8>,
    ignores_case: bool,
    /// That file, and those the configuration is read from: one that is included
    /// may be what names it
    sources: Vec<PathBuf>,
}

impl Configuration {
    /// A relative name in it starts at `top`. All in one call where possible, as
    /// there may be many checkouts, and an automatic push has a few seconds.
    fn read(git: &Git, top: &Path, paths: &Paths, coming: &Files) -> Result<Self> {
        let listed = git
            .bytes(&["config", "--list", "--show-origin", "-z"])
            .context(
                "git could not read its configuration, and is needed to read your ignore rules; \
                 run 'git config --list' to see why, then run this again",
            )?;
        let mut files = BTreeSet::new();
        let mut excludes_file = None;
        let mut ignores_case = false;
        // An origin, then a name in lower case and a value on the next line
        let mut fields = listed.split(|byte| *byte == 0);
        while let (Some(origin), Some(setting)) = (fields.next(), fields.next()) {
            files.extend(origin.strip_prefix(b"file:"));
            let end = setting.iter().position(|byte| *byte == b'\n');
            let (name, value) = match end {
                Some(end) => (&setting[..end], Some(&setting[end + 1..])),
                None => (setting, None),
            };
            match name {
                b"core.excludesfile" => excludes_file = value,
                b"core.ignorecase" => {
                    let value = value.map(|value| String::from_utf8_lossy(value).to_lowercase());
                    ignores_case =
                        !matches!(value.as_deref(), Some("false" | "no" | "off" | "" | "0"));
                }
                _ => {}
            }
        }
        let expanded;
        let in_home;
        if let Some(below) = excludes_file.and_then(|value| value.strip_prefix(b"~/")) {
            in_home = paths.home.join(path_from_git(below)?);
            excludes_file = Some(path_to_git(&in_home)?);
        }
        if excludes_file.is_some_and(|value| value.starts_with(b"~") || value.contains(&b'(')) {
            let args = ["config", "--type=path", "-z", "--get", "core.excludesFile"];
            expanded = git.bytes(&args)?;
            excludes_file = Some(expanded.strip_suffix(b"\0").unwrap_or(&expanded));
        }
        let mut sources = files
            .into_iter()
            .map(|file| Ok(git.work().join(path_from_git(file)?)))
            .collect::<Result<Vec<_>>>()?;
        let excludes_file = match excludes_file {
            Some(b"") => None,
            Some(value) => Some(top.join(path_from_git(value)?)),
            None => Some(
                std::env::var_os("XDG_CONFIG_HOME")
                    .filter(|directory| !directory.is_empty())
                    .map_or_else(|| paths.home.join(".config"), PathBuf::from)
                    .join("git/ignore"),
            ),
        };
        let content = excludes_file
            .as_deref()
            .map(|file| read_or_coming(file, coming))
            .transpose()?;
        sources.extend(excludes_file);
        Ok(Self {
            excludes_file: content.flatten().unwrap_or_default(),
            ignores_case,
            sources,
        })
    }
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

fn path_to_git(path: &Path) -> Result<&[u8]> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Ok(path.as_os_str().as_bytes())
    }
    #[cfg(not(unix))]
    Ok(path
        .to_str()
        .context("a file name is not valid Unicode")?
        .as_bytes())
}
