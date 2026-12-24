//! What a backup publishes and what a restore leaves, against a local bare
//! repository and a fake `gh`. Nothing here reads the developer's home.
#![cfg(unix)]

use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Backend {
    Repo,
    Gist,
}

const BACKENDS: [Backend; 2] = [Backend::Repo, Backend::Gist];

struct World {
    temp: tempfile::TempDir,
    home: PathBuf,
    codex: PathBuf,
    state: PathBuf,
    bin: PathBuf,
    backend: Backend,
}

impl World {
    /// A home with a configured, empty backup.
    fn new(backend: Backend) -> Self {
        let world = Self::unconfigured(backend);
        world.configure();
        world
    }

    fn unconfigured(backend: Backend) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let bin = temp.path().join("bin");
        fs::create_dir_all(home.join(".codex")).unwrap();
        fs::create_dir_all(&bin).unwrap();
        let world = Self {
            codex: home.join(".codex"),
            state: home.join(".codexify"),
            home,
            bin,
            temp,
            backend,
        };
        world.git_config("");
        world
    }

    fn configure(&self) {
        match self.backend {
            Backend::Repo => {
                let remote = self.remote();
                self.git(
                    self.temp.path(),
                    &["init", "--quiet", "--bare", text(&remote)],
                );
                self.ok(&["backup", "init", "repo", text(&remote)]);
            }
            Backend::Gist => {
                self.write_gist(&json!({"public": false, "files": {}}));
                self.script(
                    "gh",
                    &format!(
                        "cd '{}'\ncase \"$2\" in\n--method) exec /bin/cat > request.json;;\n\
                         */commits*) exec /bin/cat commits.json;;\n\
                         gists/*/*) exec /bin/cat \"revision-${{2##*/}}.json\";;\n\
                         *) exec /bin/cat gist.json;;\nesac",
                        self.temp.path().display(),
                    ),
                );
                self.ok(&["backup", "init", "gist", "abc"]);
            }
        }
    }

    fn remote(&self) -> PathBuf {
        self.temp.path().join("remote.git")
    }

    fn git_config(&self, more: &str) {
        let identity = "[user]\n\tname = Test\n\temail = test@example.invalid\n";
        fs::write(self.home.join(".gitconfig"), format!("{identity}{more}")).unwrap();
    }

    /// Rules of the user for every repository.
    fn global_rules(&self, rules: &str) {
        let path = self.home.join("global-ignore");
        fs::write(&path, rules).unwrap();
        self.git_config(&format!("[core]\n\texcludesFile = {}\n", path.display()));
    }

    fn script(&self, name: &str, body: &str) {
        let path = self.bin.join(name);
        fs::write(&path, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn environment(&self, command: &mut Command) {
        command
            .env("HOME", &self.home)
            .env("CODEX_HOME", &self.codex)
            .env("CODEXIFY_STATE_DIR", &self.state)
            .env("GIT_CONFIG_GLOBAL", self.home.join(".gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("XDG_CONFIG_HOME")
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    self.bin.display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            );
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_codexify"));
        self.environment(&mut command);
        command.args(args);
        command
    }

    fn run(&self, args: &[&str]) -> (bool, String) {
        let output = self.command(args).output().unwrap();
        if output.status.success() && args.starts_with(&["backup", "push"]) {
            self.apply_request();
        }
        (output.status.success(), said(&output))
    }

    fn ok(&self, args: &[&str]) -> String {
        let (success, said) = self.run(args);
        assert!(success, "{:?} {args:?} failed:\n{said}", self.backend);
        said
    }

    fn fails(&self, args: &[&str]) -> String {
        let (success, said) = self.run(args);
        assert!(!success, "{:?} {args:?} succeeded:\n{said}", self.backend);
        said
    }

    fn git(&self, directory: &Path, args: &[&str]) -> String {
        let mut command = Command::new("git");
        self.environment(&mut command);
        let output = command.args(args).current_dir(directory).output().unwrap();
        assert!(output.status.success(), "git {args:?}:\n{}", said(&output));
        String::from_utf8(output.stdout).unwrap()
    }

    /// Change the backup as another version, or another machine, would.
    fn edit_remote(&self, edit: impl Fn(&Path)) {
        assert_eq!(self.backend, Backend::Repo);
        let work = tempfile::tempdir_in(self.temp.path()).unwrap();
        self.git(
            work.path(),
            &["clone", "--quiet", text(&self.remote()), "work"],
        );
        let work = work.path().join("work");
        fs::create_dir_all(work.join("codex")).unwrap();
        edit(&work.join("codex"));
        self.git(&work, &["add", "--all", "--force"]);
        self.git(
            &work,
            &[
                "-c",
                "commit.gpgSign=false",
                "commit",
                "--quiet",
                "-m",
                "change",
            ],
        );
        self.git(&work, &["push", "--quiet", "origin", "HEAD"]);
    }

    /// Give the gist a new version. The earlier ones stay, as on GitHub.
    fn write_gist(&self, content: &Value) {
        let path = |name: &str| self.temp.path().join(name);
        let mut history: Vec<Value> = fs::read(path("commits.json"))
            .map(|raw| serde_json::from_slice(&raw).unwrap())
            .unwrap_or_default();
        let version = format!("v{}", history.len());
        history.insert(0, json!({"version": version}));
        let mut content = content.clone();
        content["history"] = json!(history);
        let bytes = serde_json::to_vec(&content).unwrap();
        fs::write(path(&format!("revision-{version}.json")), &bytes).unwrap();
        fs::write(path("gist.json"), bytes).unwrap();
        fs::write(path("commits.json"), serde_json::to_vec(&history).unwrap()).unwrap();
    }

    fn gist(&self) -> Value {
        serde_json::from_slice(&fs::read(self.temp.path().join("gist.json")).unwrap()).unwrap()
    }

    /// Do to the fake gist what GitHub does with a PATCH.
    fn apply_request(&self) {
        let request = self.temp.path().join("request.json");
        let Ok(raw) = fs::read(&request) else {
            return;
        };
        fs::remove_file(request).unwrap();
        let patch: Value = serde_json::from_slice(&raw).unwrap();
        let mut gist = self.gist();
        let files = gist["files"].as_object_mut().unwrap();
        for (name, content) in patch["files"].as_object().unwrap() {
            if content.is_null() {
                files.remove(name);
            } else {
                assert_ne!(content["content"], "", "GitHub takes no empty file");
                files.insert(name.clone(), content.clone());
            }
        }
        self.write_gist(&gist);
    }

    /// Publish a file behind Codexify's back, as versions before 0.5.1 did.
    fn publish_as_before(&self, name: &str, content: &str) {
        match self.backend {
            Backend::Repo => self.edit_remote(|codex| write(&codex.join(name), content)),
            Backend::Gist => {
                let hex = |text: &str| {
                    text.bytes()
                        .map(|byte| format!("{byte:02x}"))
                        .collect::<String>()
                };
                let mut gist = self.gist();
                let mut manifest: BTreeMap<String, String> = gist["files"]
                    .get("codexify-manifest.json")
                    .map(|file| serde_json::from_str(file["content"].as_str().unwrap()).unwrap())
                    .unwrap_or_default();
                let flat = format!("codexify-{}", hex(name));
                manifest.insert(flat.clone(), name.to_owned());
                gist["files"][flat] = json!({"content": hex(content)});
                gist["files"]["codexify-manifest.json"] =
                    json!({"content": serde_json::to_string(&manifest).unwrap()});
                self.write_gist(&gist);
            }
        }
    }

    /// The names in the current version of the backup.
    fn published(&self) -> BTreeSet<String> {
        match self.backend {
            Backend::Repo => self
                .git(
                    &self.remote(),
                    &["ls-tree", "-r", "--name-only", "-z", "HEAD"],
                )
                .split_terminator('\0')
                .map(|name| name.strip_prefix("codex/").unwrap_or(name).to_owned())
                .collect(),
            Backend::Gist => {
                let gist = self.gist();
                let content = |name: &str| gist["files"][name]["content"].as_str();
                let manifest = content("codexify-manifest.json").unwrap_or("{}");
                let empty = content("codexify-empty-files.json").unwrap_or("[]");
                serde_json::from_str::<BTreeMap<String, String>>(manifest)
                    .unwrap()
                    .into_values()
                    .chain(serde_json::from_str::<Vec<String>>(empty).unwrap())
                    .collect()
            }
        }
    }

    /// The same for a backup that may still be empty.
    #[cfg(target_os = "macos")]
    fn published_or_nothing(&self) -> BTreeSet<String> {
        let refs = self.remote().join("refs/heads");
        if self.backend == Backend::Repo && fs::read_dir(refs).unwrap().next().is_none() {
            return BTreeSet::new();
        }
        self.published()
    }

    /// The names in every commit that the remote holds.
    fn ever_published(&self) -> BTreeSet<String> {
        if self.backend == Backend::Gist {
            return self.published();
        }
        self.git(
            &self.remote(),
            &[
                "log",
                "--all",
                "--format=",
                "--name-only",
                "--no-renames",
                "-z",
            ],
        )
        .split('\0')
        .filter_map(|name| name.strip_prefix("codex/"))
        .map(str::to_owned)
        .collect()
    }

    fn put(&self, name: &str, content: &str) {
        write(&self.codex.join(name), content);
    }

    fn read(&self, name: &str) -> Option<String> {
        fs::read_to_string(self.codex.join(name)).ok()
    }

    fn ignores_case(&self) -> bool {
        fs::write(self.home.join("probe"), "").unwrap();
        self.home.join("PROBE").exists()
    }
}

fn said(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn text(path: &Path) -> &str {
    path.to_str().unwrap()
}

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

const PUSH: &[&str] = &["backup", "push"];
const PULL: &[&str] = &["backup", "pull", "--yes"];

#[test]
fn every_rule_that_git_applies_here_counts() {
    // FR-006 only the .gitignore files inside skills/ and the global one did.
    for backend in BACKENDS {
        let world = World::new(backend);
        world.global_rules("*.global\nsub/anchored\n");
        world.put(".gitignore", "skills/home/.env\n*.key\n!*.global\n");
        world.put("skills/home/.env", "local 1");
        world.put("skills/home/a.key", "local 2");
        // A skill installed with `git clone`
        world.put("skills/exclude/.env", "local 3");
        world.put("skills/exclude/SKILL.md", "skill");
        world.git(&world.codex.join("skills/exclude"), &["init", "--quiet"]);
        world.put("skills/exclude/.git/info/exclude", "# local\n.env\n");
        // The same with rules of its own in its configuration
        world.put("skills/configured/.env", "local 4");
        world.put("skills/configured/notes.md", "skill");
        let configured = world.codex.join("skills/configured");
        world.git(
            &configured,
            &[
                "init",
                "--quiet",
                "--separate-git-dir",
                "../../../elsewhere.git",
            ],
        );
        write(&world.home.join("rules"), ".env\n");
        world.git(&configured, &["config", "core.excludesFile", "~/rules"]);
        // No rule of its own, but a global one means something else in it, and
        // it does not see that another one is taken back here
        world.git(&world.codex, &["init", "--quiet", "skills/plain"]);
        world.put("skills/plain/both.global", "local 7");
        world.put("skills/plain/sub/anchored", "local 8");
        world.put("skills/taken-back.global", "skill");
        // One copied out of the repository it was a submodule of
        world.put("skills/copied/.git", "gitdir: ../nowhere\n");
        world.put("skills/copied/SKILL.md", "skill");
        // A name that begins with a space, and an accent
        world.put("skills/ odd/.gitignore", " lead\ndonnées/\n");
        world.put("skills/ odd/ lead", "local 5");
        world.put("skills/ odd/données/é", "local 6");
        world.put("AGENTS.md", "# Agents");

        let pushed = world.ok(PUSH);
        let expected = [
            "AGENTS.md",
            "skills/ odd/.gitignore",
            "skills/configured/notes.md",
            "skills/copied/SKILL.md",
            "skills/exclude/SKILL.md",
            "skills/taken-back.global",
        ];
        assert_eq!(
            world.published(),
            expected.map(str::to_owned).into(),
            "{backend:?}"
        );
        let excluded = [
            "skills/home/.env",
            "skills/home/a.key",
            "skills/exclude/.env",
            "skills/configured/.env",
            "skills/ odd/ lead",
            "skills/ odd/données/é",
            "skills/plain/both.global",
            "skills/plain/sub/anchored",
        ];
        for name in [
            "skills/home",
            "skills/exclude/.env",
            "skills/configured/.env",
            "skills/ odd/ lead",
            "skills/ odd/données",
        ] {
            assert!(pushed.contains(&format!("  {name}\n")), "{name}:\n{pushed}");
        }

        // Nor does a restore write over them, even when the backup has them
        for name in excluded {
            world.publish_as_before(name, "from the backup");
        }
        world.ok(PULL);
        for (index, name) in excluded.iter().enumerate() {
            assert_eq!(world.read(name).unwrap(), format!("local {}", index + 1));
        }
    }
}

#[test]
fn a_codex_home_linked_from_a_checkout_follows_the_rules_of_that_checkout() {
    // FR-006 the rules above a linked folder are not in it.
    for backend in BACKENDS {
        for whole in ["", "/nested/codex/\n", "nested\n", "/nested/*\n"] {
            let mut world = World::unconfigured(backend);
            let dotfiles = world.home.join("dotfiles");
            let real = dotfiles.join("nested/codex");
            fs::create_dir_all(&real).unwrap();
            fs::remove_dir(&world.codex).unwrap();
            std::os::unix::fs::symlink(&real, &world.codex).unwrap();
            world.git(&dotfiles, &["init", "--quiet"]);
            write(
                &dotfiles.join(".gitignore"),
                &format!("*.key\n{whole}nested/codex/skills/x/.env\n"),
            );
            write(&dotfiles.join("nested/.gitignore"), "/codex/rules/local\n");
            write(&dotfiles.join(".git/info/exclude"), "*.private\n");
            world.codex = world.home.join(".codex");
            world.configure();
            world.put("AGENTS.md", "# Agents");
            world.put("skills/x/SKILL.md", "skill");
            for name in [
                "skills/x/.env",
                "a.config.toml.key",
                "rules/local",
                "skills/x/b.key",
            ] {
                world.put(name, "local");
            }
            world.put("skills/x/c.private", "local");
            world.ok(PUSH);
            // A checkout that ignores the whole folder does not stop the backup
            // of what the user linked there; its other rules still count.
            assert_eq!(
                world.published(),
                ["AGENTS.md", "skills/x/SKILL.md"].map(str::to_owned).into(),
                "{backend:?} {whole:?}"
            );
            world.ok(PULL);
            assert_eq!(world.read("skills/x/.env").unwrap(), "local");
            assert_eq!(world.read("skills/x/c.private").unwrap(), "local");
        }
    }
}

#[test]
fn an_ignore_file_counts_whatever_the_case_of_its_name() {
    // FR-006 git opens `.gitignore`, which is `.GITIGNORE` on macOS.
    for backend in BACKENDS {
        let world = World::new(backend);
        if !world.ignores_case() {
            return;
        }
        world.put("AGENTS.md", "# Agents");
        world.put("skills/x/.local", "first");
        world.ok(PUSH);
        world.put("skills/x/.GITIGNORE", ".local\n");
        world.put("skills/x/.local", "second");
        let pushed = world.ok(PUSH);
        assert!(pushed.contains("WARNING"), "{pushed}");
        assert!(
            !world.published().contains("skills/x/.local"),
            "{backend:?} {:?}",
            world.published()
        );
        if backend == Backend::Repo {
            let history = world.git(&world.remote(), &["log", "--all", "-p"]);
            assert!(!history.contains("second"), "{history}");
        }
        // And a restore neither replaces the rules nor the file
        world.ok(PULL);
        assert_eq!(world.read("skills/x/.local").unwrap(), "second");
        assert_eq!(world.read("skills/x/.gitignore").unwrap(), ".local\n");
    }
}

#[test]
fn a_file_renamed_only_in_case_survives_a_restore() {
    // FR-006 the restored file was deleted under its other name.
    for backend in BACKENDS {
        let world = World::new(backend);
        if !world.ignores_case() {
            return;
        }
        world.put("skills/x/File", "content");
        world.put("skills/é/file", "accent");
        world.ok(PUSH);
        for (from, to) in [("skills/x/File", "skills/x/file"), ("skills/é", "skills/É")] {
            fs::rename(world.codex.join(from), world.codex.join(to)).unwrap();
        }
        world.ok(PULL);
        assert_eq!(world.read("skills/x/file").as_deref(), Some("content"));
        assert_eq!(world.read("skills/é/file").as_deref(), Some("accent"));
        // The next push takes the new name, for a machine that tells them apart
        world.ok(PUSH);
        assert!(world.published().contains("skills/x/file"));
        assert!(!world.published().contains("skills/x/File"));
    }
}

#[test]
fn a_push_stops_when_git_cannot_tell_what_is_ignored() {
    // FR-006 without git, a gist got the files that a global rule excludes.
    for backend in BACKENDS {
        let world = World::new(backend);
        world.global_rules(".env\n");
        world.put("AGENTS.md", "# Agents");
        world.put("skills/x/.env", "local");
        for (path, said) in [
            (format!("{}:/nowhere", world.bin.display()), "Install git"),
            (
                format!("{}/broken:{}", world.bin.display(), world.bin.display()),
                "git",
            ),
        ] {
            fs::create_dir_all(world.bin.join("broken")).unwrap();
            world.script("broken/git", "exit 3");
            let output = world.command(PUSH).env("PATH", path).output().unwrap();
            assert!(!output.status.success(), "{backend:?}");
            let message = self::said(&output);
            assert!(message.contains(said), "{backend:?} {message}");
            assert!(!world.temp.path().join("request.json").exists());
        }
        // Nor when it cannot read a rule
        let rules = world.home.join("global-ignore");
        fs::set_permissions(&rules, fs::Permissions::from_mode(0o000)).unwrap();
        let message = world.fails(PUSH);
        assert!(message.contains("make it readable"), "{message}");
        fs::set_permissions(&rules, fs::Permissions::from_mode(0o644)).unwrap();
        // Nor when the checkout of a skill is damaged
        world.git(&world.codex.join("skills/x"), &["init", "--quiet"]);
        world.put("skills/x/.git/config", "[broken\n");
        let message = world.fails(PUSH);
        assert!(message.contains("skills/x"), "{message}");
        world.put("skills/x/.git/config", "");
        world.ok(PUSH);
        assert_eq!(world.published(), ["AGENTS.md".to_owned()].into());
    }
}

#[test]
fn an_exposed_file_is_reported_after_it_was_deleted_here() {
    // FR-006 only the ignored files still on this machine were looked for.
    for backend in BACKENDS {
        // With the rule that is here, and with one that only the backup has
        for local_rule in [true, false] {
            let world = World::new(backend);
            world.put("AGENTS.md", "# Agents");
            world.ok(PUSH);
            world.publish_as_before("skills/x/.env", "exposed");
            world.publish_as_before("skills/x/.gitignore", ".env\n");
            if local_rule {
                world.put("skills/x/.gitignore", ".env\n");
            }
            let pushed = world.ok(PUSH);
            assert!(!world.published().contains("skills/x/.env"));
            for said in [
                pushed,
                world.ok(&["backup", "status"]),
                world.run(&["doctor"]).1,
            ] {
                assert!(said.contains("history"), "{backend:?} {local_rule} {said}");
            }
        }
    }
}

#[test]
fn an_exposed_file_is_reported_when_only_the_history_has_it() {
    // FR-006 the version before the last one is as public as the last one.
    let world = World::new(Backend::Repo);
    world.put("AGENTS.md", "# Agents");
    world.put("skills/x/.gitignore", ".env\n");
    world.ok(PUSH);
    world.publish_as_before("skills/x/.env", "exposed");
    // A file where there is a folder now
    world.publish_as_before("skills/y", "file");
    world.edit_remote(|codex| {
        fs::remove_file(codex.join("skills/x/.env")).unwrap();
        fs::remove_file(codex.join("skills/y")).unwrap();
    });
    world.put("skills/y/SKILL.md", "folder");
    let pushed = world.ok(PUSH);
    assert!(
        pushed.contains("WARNING") && pushed.contains("  skills/x/.env\n"),
        "{pushed}"
    );
    assert!(!pushed.contains("skills/y"), "{pushed}");
}

#[test]
fn ignored_files_alone_in_nested_folders_do_not_stop_a_push() {
    // FR-006 git lists such a folder once more for each level.
    for backend in BACKENDS {
        let world = World::new(backend);
        world.put(".gitignore", "*.log\n");
        world.put("AGENTS.md", "# Agents");
        world.put("skills/a/b/test.log", "local");
        world.put("skills/a/b/c/d/deep.log", "local");
        let pushed = world.ok(PUSH);
        assert!(pushed.contains("  skills\n"), "{pushed}");
        assert_eq!(world.published(), ["AGENTS.md".to_owned()].into());
        world.ok(PULL);
        assert_eq!(world.read("skills/a/b/test.log").unwrap(), "local");
    }
}

#[test]
fn a_refused_push_leaves_nothing_for_the_next_one_to_publish() {
    // FR-006 the first push to an empty repository kept its refused commit.
    let world = World::new(Backend::Repo);
    let hook = world.remote().join("hooks/pre-receive");
    write(&hook, "#!/bin/sh\nexit 1\n");
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    world.put("AGENTS.md", "# Agents");
    world.put("skills/x/.local", "too early");
    world.fails(PUSH);
    fs::remove_file(&hook).unwrap();
    world.put("skills/x/.gitignore", ".local\n");
    let pushed = world.ok(PUSH);
    assert!(!pushed.contains("WARNING"), "{pushed}");
    assert_eq!(
        world.ever_published(),
        ["AGENTS.md", "skills/x/.gitignore"]
            .map(str::to_owned)
            .into()
    );

    // The same once the repository has a history
    write(&hook, "#!/bin/sh\nexit 1\n");
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    world.put("skills/y/.local", "too early");
    world.fails(PUSH);
    fs::remove_file(&hook).unwrap();
    world.put("skills/y/.gitignore", ".local\n");
    world.ok(PUSH);
    assert!(!world.ever_published().contains("skills/y/.local"));
}

#[test]
fn a_damaged_cache_is_made_again() {
    // FR-006 the watchdog can kill a clone, or the removal of an old one, halfway.
    let world = World::new(Backend::Repo);
    world.put("AGENTS.md", "# 0");
    let cache = world.state.join("backup-repo");
    let damages: [&dyn Fn(); 5] = [
        // A clone that did not note what to fetch
        &|| {
            fs::create_dir_all(&cache).unwrap();
            world.git(&cache, &["init", "--quiet"]);
            let remote = world.remote();
            world.git(&cache, &["config", "remote.origin.url", text(&remote)]);
        },
        &|| fs::remove_dir_all(cache.join(".git")).unwrap(),
        &|| fs::remove_file(cache.join(".git/HEAD")).unwrap(),
        &|| fs::remove_dir_all(cache.join(".git/objects")).unwrap(),
        &|| fs::create_dir_all(world.state.join("backup-repo.new/.git")).unwrap(),
    ];
    for (index, damage) in damages.iter().enumerate() {
        damage();
        let content = format!("# {index}");
        world.put("AGENTS.md", &content);
        world.ok(PUSH);
        damage();
        world.put("AGENTS.md", "# Changed");
        world.ok(PULL);
        assert_eq!(world.read("AGENTS.md").unwrap(), content);
    }
    // Without the remote, the cache stays for the next time
    let away = world.temp.path().join("away.git");
    fs::rename(world.remote(), &away).unwrap();
    world.fails(PUSH);
    assert!(cache.join("codex/AGENTS.md").exists());
    fs::rename(&away, world.remote()).unwrap();
    world.ok(PUSH);
}

#[test]
fn a_push_that_git_would_make_incomplete_fails_and_names_the_files() {
    // FR-006 it reported success, and a restore then deleted the files.
    let world = World::new(Backend::Repo);
    world.put("AGENTS.md", "# Agents");
    world.ok(PUSH);
    world.global_rules("/codex/skills/\n");
    world.put("skills/x/only", "only here");
    world.put("skills/é/only", "only here");
    let before = world.git(&world.remote(), &["rev-parse", "HEAD"]);
    let message = world.fails(PUSH);
    assert!(
        message.contains("skills/x/only") && message.contains("skills/é/only"),
        "{message}"
    );
    assert_eq!(world.git(&world.remote(), &["rev-parse", "HEAD"]), before);
    let status = world.ok(&["backup", "status"]);
    assert!(status.contains("skills/x/only"), "{status}");
    world.global_rules("");
    world.ok(PUSH);
    assert!(world.published().contains("skills/é/only"));
}

#[test]
fn a_restore_keeps_the_rules_that_protect_a_file_it_leaves() {
    // FR-006 the first restore deleted the rule, the second one the file.
    for backend in BACKENDS {
        for (name, there) in [
            // Not in the backup, another one there, one that takes it back
            ("skills/x/.gitignore", None),
            ("skills/x/.gitignore", Some("*.log\n")),
            ("skills/x/.gitignore", Some(".env\n!.env\n")),
            ("skills/.gitignore", None),
        ] {
            let world = World::new(backend);
            world.put("AGENTS.md", "# Agents");
            world.put("skills/unused/.gitignore", "*.unused\n");
            world.put("skills/unused/SKILL.md", "skill");
            if let Some(there) = there {
                world.put(name, there);
            }
            world.ok(PUSH);
            fs::write(world.codex.join("AGENTS.md"), "# Changed").unwrap();
            world.put("skills/x/.env", "local");
            world.put(name, ".env\nx/.env\n");
            world.put("skills/other/.gitignore", "*.unused\n");
            for additive in [false, true, false] {
                let said = if additive {
                    world.ok(&["backup", "pull", "--yes", "--additive"])
                } else {
                    world.ok(PULL)
                };
                // Where nothing is deleted, no rule is missed either
                assert_eq!(said.contains(name), !additive || there.is_some(), "{said}");
                assert_eq!(world.read("skills/x/.env").as_deref(), Some("local"));
                assert_eq!(world.read(name).as_deref(), Some(".env\nx/.env\n"));
                assert_eq!(world.read("AGENTS.md").unwrap(), "# Agents");
                // Nor is one that protects nothing today
                assert_eq!(
                    world.read("skills/other/.gitignore").as_deref(),
                    Some("*.unused\n")
                );
            }
            world.ok(PUSH);
            assert!(!world.ever_published().contains("skills/x/.env"));
        }
    }
}

#[test]
fn a_restore_does_not_delete_what_the_restored_rules_exclude() {
    // FR-006 a file that the backup excludes is in no backup.
    let world = World::new(Backend::Repo);
    world.put("AGENTS.md", "# Agents");
    world.put("skills/x/.gitignore", ".env\n");
    world.ok(PUSH);
    fs::remove_file(world.codex.join("skills/x/.gitignore")).unwrap();
    world.put("skills/x/.env", "local");
    world.ok(PULL);
    assert_eq!(world.read("skills/x/.env").as_deref(), Some("local"));
    assert_eq!(world.read("skills/x/.gitignore").as_deref(), Some(".env\n"));
    // On a new machine, an old backup still gives everything it has
    world.publish_as_before("skills/x/.env", "from the backup");
    fs::remove_dir_all(world.codex.join("skills")).unwrap();
    world.ok(PULL);
    assert_eq!(
        world.read("skills/x/.env").as_deref(),
        Some("from the backup")
    );
}

/// Start a push or a restore, and kill it with all it started as soon as `when`
/// says so, as the watchdog does.
fn kill(world: &World, args: &[&str], when: impl Fn() -> bool) {
    let mut child = world
        .command(args)
        .process_group(0)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let start = Instant::now();
    while !when() {
        assert!(start.elapsed() < Duration::from_secs(60), "never happened");
        if child.try_wait().unwrap().is_some() {
            return;
        }
        std::thread::sleep(Duration::from_micros(200));
    }
    let group = format!("-{}", child.id());
    let _ = Command::new("kill").args(["-KILL", "--", &group]).output();
    child.wait().unwrap();
}

#[test]
fn an_interrupted_restore_is_finished_by_the_next_one() {
    // FR-006 the notifications were off for good.
    let world = World::new(Backend::Repo);
    world.put("config.toml", "model = \"backup\"\n");
    world.put("skills/x/SKILL.md", "skill");
    let files: Vec<_> = (0..80).map(|n| format!("skills/many/{n:02}")).collect();
    for name in &files {
        world.put(name, "backup");
    }
    world.ok(PUSH);
    let config = || world.read("config.toml").unwrap();
    // Killed after the first file, in the middle, and at the end
    for point in ["skills/many/00", "skills/many/40", "skills/x/SKILL.md"] {
        for name in &files {
            world.put(name, "local");
        }
        world.put("skills/x/SKILL.md", "local");
        world.put("skills/x/.env", "protected");
        world.put("skills/x/.gitignore", ".env\n");
        world.put("skills/new", "not in the backup");
        world.ok(&["notify", "on"]);
        world.ok(&["backup", "hooks", "on"]);
        assert!(config().contains("notify"));
        kill(&world, PULL, || {
            world.read(point).as_deref() != Some("local")
        });
        let killed = world.read("skills/new").is_some();
        if killed {
            // Half of one configuration and half of another is no backup
            let before = world.git(&world.remote(), &["rev-parse", "HEAD"]);
            let message = world.fails(PUSH);
            assert!(message.contains("interrupted"), "{message}");
            assert_eq!(world.git(&world.remote(), &["rev-parse", "HEAD"]), before);
            assert!(world.ok(&["backup", "status"]).contains("interrupted"));
            assert!(world.run(&["doctor"]).1.contains("[fail] last restore"));
        } else {
            assert_ne!(point, "skills/many/00", "the restore was not interrupted");
        }
        world.put("skills/many/.codexify-tmp-left", "half");
        world.ok(PULL);
        for name in &files {
            assert_eq!(world.read(name).as_deref(), Some("backup"), "{name}");
        }
        assert!(world.read("skills/new").is_none());
        assert_eq!(world.read("skills/x/.env").as_deref(), Some("protected"));
        assert!(config().contains("model = \"backup\""));
        assert!(config().contains("notify"), "{point}: {}", config());
        let status = world.ok(&["notify", "status"]);
        assert!(status.starts_with("on\n"), "{status}");
        assert!(world.read("hooks.json").unwrap().contains("backup push"));
        let pushed = world.ok(PUSH);
        assert!(!pushed.contains("interrupted"), "{pushed}");
        let published = world.published();
        assert!(!published.iter().any(|name| name.contains("codexify-tmp")));
        assert!(!published.contains("skills/x/.env"));
    }
}

#[test]
fn an_interrupted_restore_does_not_turn_on_what_the_user_turned_off() {
    // FR-006 what is remembered is the user's choice, and it can change.
    let world = World::new(Backend::Repo);
    world.put("config.toml", "model = \"backup\"\n");
    world.put("skills/z/file", "backup");
    world.ok(PUSH);
    world.put("skills/z/file", "local");
    world.ok(&["notify", "on"]);
    let folder = world.codex.join("skills/z");
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o555)).unwrap();
    world.fails(PULL);
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
    world.ok(&["notify", "off"]);
    world.ok(PULL);
    assert_eq!(world.read("skills/z/file").as_deref(), Some("backup"));
    assert!(!world.read("config.toml").unwrap().contains("notify"));

    // A new backup starts from what is here, with nothing left to finish
    world.put("skills/z/file", "local");
    world.ok(&["notify", "on"]);
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o555)).unwrap();
    world.fails(PULL);
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
    world.ok(&["backup", "init", "repo", text(&world.remote())]);
    assert!(world.read("config.toml").unwrap().contains("notify"));
    world.ok(PUSH);
}

#[test]
fn a_new_backup_starts_without_the_success_of_the_old_one() {
    // FR-006 status and doctor took an empty remote for a good backup.
    for backend in BACKENDS {
        let world = World::new(backend);
        world.put("AGENTS.md", "# Agents");
        world.ok(PUSH);
        world.ok(&["backup", "auto", "on"]);
        assert!(world.run(&["doctor"]).1.contains("last backup succeeded"));
        let other = world.temp.path().join("other.git");
        world.git(
            world.temp.path(),
            &["init", "--quiet", "--bare", text(&other)],
        );
        world.ok(&["backup", "init", "repo", text(&other)]);
        let status = world.ok(&["backup", "status"]);
        assert!(status.contains("last_push = never"), "{backend:?} {status}");
        let doctor = world.run(&["doctor"]).1;
        assert!(!doctor.contains("last backup succeeded"), "{doctor}");
        assert!(doctor.contains("nothing was backed up yet"), "{doctor}");
    }
}

#[test]
fn an_executable_file_stays_one_whatever_git_is_told_about_modes() {
    // FR-006 with `core.fileMode=false`, the cache dropped the bit in silence.
    let world = World::new(Backend::Repo);
    world.put("AGENTS.md", "# Agents");
    world.ok(PUSH);
    let cache = world.state.join("backup-repo");
    world.git(&cache, &["config", "core.fileMode", "false"]);
    world.git_config("[core]\n\tfileMode = false\n");
    world.put("hooks/run.sh", "#!/bin/sh\n");
    let script = world.codex.join("hooks/run.sh");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    world.ok(PUSH);
    let listed = world.git(&world.remote(), &["ls-tree", "-r", "HEAD"]);
    let modes: Vec<_> = listed.lines().map(|line| &line[..6]).collect();
    assert_eq!(modes, ["100644", "100755"], "{listed}");
    fs::remove_file(&script).unwrap();
    world.ok(PULL);
    let mode = fs::metadata(&script).unwrap().permissions().mode();
    assert_ne!(mode & 0o100, 0);
}

#[test]
fn an_empty_file_is_restored() {
    for backend in BACKENDS {
        let world = World::new(backend);
        world.put("skills/demo/SKILL.md", "demo\n");
        world.put("skills/demo/__init__.py", "");
        world.put("skills/demo/run.sh", "");
        let script = world.codex.join("skills/demo/run.sh");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        world.ok(&["backup", "push"]);
        fs::remove_dir_all(world.codex.join("skills")).unwrap();
        world.ok(&["backup", "pull", "--yes"]);
        assert_eq!(world.read("skills/demo/__init__.py").as_deref(), Some(""));
        assert_eq!(world.read("skills/demo/run.sh").as_deref(), Some(""));
        let mode = fs::metadata(&script).unwrap().permissions().mode();
        assert_ne!(mode & 0o100, 0);

        // It has a content now, then it is gone.
        world.put("skills/demo/__init__.py", "import demo\n");
        world.ok(&["backup", "push"]);
        world.put("skills/demo/__init__.py", "");
        world.ok(&["backup", "pull", "--yes"]);
        assert_eq!(
            world.read("skills/demo/__init__.py").as_deref(),
            Some("import demo\n")
        );
        fs::remove_file(&script).unwrap();
        world.ok(&["backup", "push"]);
        world.ok(&["backup", "pull", "--yes"]);
        assert_eq!(world.read("skills/demo/run.sh"), None);
    }
}

#[test]
fn names_that_look_alike_stay_apart() {
    // FR-006 a gist took `a\b` for `a/b`, and a restore lost one of them.
    for backend in BACKENDS {
        let world = World::new(backend);
        world.put("AGENTS.md", "# Agents");
        world.put("skills/x/a\\b", "backslash");
        world.put("skills/x/a/b", "folder");
        world.ok(PUSH);
        assert_eq!(world.published().len(), 3, "{backend:?}");
        fs::remove_dir_all(world.codex.join("skills")).unwrap();
        world.ok(PULL);
        assert_eq!(
            world.read("skills/x/a\\b").as_deref(),
            Some("backslash"),
            "{backend:?}"
        );
        assert_eq!(world.read("skills/x/a/b").as_deref(), Some("folder"));
    }
}

#[test]
fn a_backup_with_two_names_for_one_file_here_is_refused() {
    // FR-006 one of `File` and `file` replaced the other without a word. So did
    // `file/data`, in the cache where git writes them.
    for (backend, other) in BACKENDS
        .into_iter()
        .flat_map(|it| [(it, "file"), (it, "file/data")])
    {
        let world = World::new(backend);
        if !world.ignores_case() {
            return;
        }
        world.put("AGENTS.md", "# Agents");
        world.ok(PUSH);
        match backend {
            Backend::Gist => {
                world.publish_as_before("skills/x/File", "one");
                world.publish_as_before(&format!("skills/x/{other}"), "two");
            }
            // Only the index can hold both here
            Backend::Repo => {
                let work = world.temp.path().join("work");
                world.git(
                    world.temp.path(),
                    &["clone", "--quiet", text(&world.remote()), "work"],
                );
                for name in ["File", other] {
                    let source = world.temp.path().join("content");
                    fs::write(&source, name).unwrap();
                    let object = world.git(&work, &["hash-object", "-w", text(&source)]);
                    let entry = format!("100644,{},codex/skills/x/{name}", object.trim());
                    let args = ["-c", "core.ignoreCase=false", "update-index", "--add"];
                    world.git(&work, &[&args[..], &["--cacheinfo", &entry]].concat());
                }
                world.git(&work, &["commit", "--quiet", "-m", "both"]);
                world.git(&work, &["push", "--quiet", "origin", "HEAD"]);
            }
        }
        world.put("AGENTS.md", "# Changed");
        let message = world.fails(PULL);
        assert!(
            message.contains("skills/x/File") && message.contains("skills/x/file"),
            "{message}"
        );
        assert_eq!(world.read("AGENTS.md").as_deref(), Some("# Changed"));
    }
}

#[test]
fn a_restore_leaves_every_file_that_holds_ignore_rules() {
    // FR-006 it deleted the file that a checkout names in its configuration, and
    // the next push published what that file excluded.
    for backend in BACKENDS {
        // Named by the checkout, by a file its configuration includes, and by the
        // global configuration, which starts from the top of each repository
        for named in ["excludes", "included", "global"] {
            for there in [None, Some("*.log\n")] {
                let world = World::new(backend);
                world.put("AGENTS.md", "# Agents");
                if let Some(there) = there {
                    world.put("skills/x/ignore.local", there);
                }
                world.ok(PUSH);
                let skill = world.codex.join("skills/x");
                fs::create_dir_all(&skill).unwrap();
                world.git(&skill, &["init", "--quiet"]);
                world.put("skills/x/ignore.local", ".env\n");
                world.put("skills/x/.env", "local");
                match named {
                    "excludes" => {
                        world.git(&skill, &["config", "core.excludesFile", "ignore.local"]);
                    }
                    "included" => {
                        world.git(&skill, &["config", "include.path", "../settings"]);
                        world.put(
                            "skills/x/settings",
                            "[core]\n\texcludesFile = ignore.local\n",
                        );
                    }
                    _ => world.git_config("[core]\n\texcludesFile = ignore.local\n"),
                }
                for _ in 0..2 {
                    let said = world.ok(PULL);
                    assert!(said.contains("  skills/x/ignore.local\n"), "{said}");
                    assert_eq!(world.read("skills/x/ignore.local").unwrap(), ".env\n");
                    assert_eq!(world.read("skills/x/.env").as_deref(), Some("local"));
                }
                world.ok(PUSH);
                assert!(
                    !world.published().contains("skills/x/.env"),
                    "{backend:?} {named} {there:?}"
                );
            }
        }
    }
}

#[test]
fn a_checkout_is_asked_with_its_own_settings() {
    // FR-006 the case of a name was compared as in a new repository.
    for backend in BACKENDS {
        let world = World::new(backend);
        world.put("AGENTS.md", "# Agents");
        world.put("skills/x/.gitignore", "*.key\n!PUBLIC.KEY\n");
        world.put("skills/x/public.key", "local");
        let skill = world.codex.join("skills/x");
        world.git(&skill, &["init", "--quiet"]);
        world.git(&skill, &["config", "core.ignoreCase", "false"]);
        world.ok(PUSH);
        assert_eq!(
            world.published(),
            ["AGENTS.md", "skills/x/.gitignore"]
                .map(str::to_owned)
                .into(),
            "{backend:?}"
        );
        world.ok(PULL);
        assert_eq!(world.read("skills/x/public.key").as_deref(), Some("local"));
    }
}

#[test]
fn a_linked_ignore_file_takes_nothing_back() {
    // FR-006 git disregards a `.gitignore` that is a symbolic link.
    for backend in BACKENDS {
        let world = World::new(backend);
        world.global_rules("*.global\n");
        world.put("AGENTS.md", "# Agents");
        let shared = world.home.join("shared");
        write(&shared, "!.env\n!*.global\n*.linked\n");
        let link = |name: &str| {
            std::os::unix::fs::symlink(&shared, world.codex.join(name)).unwrap();
        };
        world.put("skills/x/.env", "local");
        world.git(&world.codex.join("skills/x"), &["init", "--quiet"]);
        world.put("skills/x/.git/info/exclude", ".env\n");
        link("skills/x/.gitignore");
        link(".gitignore");
        world.put("skills/y/a.global", "local");
        // Versions of git before 2.32 follow the link
        world.put("skills/x/a.linked", "local");
        world.ok(PUSH);
        assert_eq!(
            world.published(),
            ["AGENTS.md".to_owned()].into(),
            "{backend:?}"
        );
        // Nor does a restore write through it, or stop at it
        world.publish_as_before("skills/x/.gitignore", "!.env\n");
        world.ok(PULL);
        assert!(world.codex.join("skills/x/.gitignore").is_symlink());
        assert_eq!(world.read("skills/x/.env").as_deref(), Some("local"));
    }
}

#[test]
fn a_restore_without_git_stops_when_there_are_rules() {
    // FR-006 with a `.gitignore` alone in the Codex home, a gist was restored.
    let world = World::new(Backend::Gist);
    world.publish_as_before("AGENTS.md", "# Agents");
    world.publish_as_before("skills/x/.env", "from the backup");
    let pull = || {
        let mut command = world.command(PULL);
        command.env("PATH", format!("{}:/nowhere", world.bin.display()));
        let output = command.output().unwrap();
        (output.status.success(), said(&output))
    };
    world.put(".gitignore", ".env\n");
    let (success, message) = pull();
    assert!(!success && message.contains("Install git"), "{message}");
    assert!(world.read("AGENTS.md").is_none() && world.read("skills/x/.env").is_none());
    fs::remove_file(world.codex.join(".gitignore")).unwrap();
    // The rules of a checkout without a file to back up
    world.git(&world.codex, &["init", "--quiet", "skills/x"]);
    let (success, message) = pull();
    assert!(!success && message.contains("Install git"), "{message}");
    // A new machine has no Codex home, but it may have global rules, and only git
    // can tell
    fs::remove_dir_all(&world.codex).unwrap();
    world.global_rules(".env\n");
    let (success, message) = pull();
    assert!(!success && message.contains("Install git"), "{message}");
    assert!(!world.codex.exists());
    world.ok(PULL);
    assert!(world.read("skills/x/.env").is_some());
}

#[test]
fn an_exposed_file_is_reported_when_its_skill_has_nothing_else() {
    // FR-006 the rules of a checkout were read only next to a file to back up.
    for backend in BACKENDS {
        let world = World::new(backend);
        world.put("AGENTS.md", "# Agents");
        world.put("skills/x/.local", "exposed");
        world.ok(PUSH);
        fs::remove_file(world.codex.join("skills/x/.local")).unwrap();
        world.git(&world.codex.join("skills/x"), &["init", "--quiet"]);
        world.put("skills/x/.git/info/exclude", ".local\n");
        for said in [
            world.ok(PUSH),
            world.ok(&["backup", "status"]),
            world.run(&["doctor"]).1,
        ] {
            assert!(said.contains("history"), "{backend:?} {said}");
        }
    }
}

#[test]
fn an_exposed_file_is_reported_when_only_an_earlier_version_of_the_gist_has_it() {
    // FR-006 only the current manifest was read.
    let world = World::new(Backend::Gist);
    let before = world.gist();
    world.publish_as_before("skills/x/.env", "exposed");
    world.write_gist(&before);
    world.put("AGENTS.md", "# Agents");
    world.put("skills/x/.gitignore", ".env\n");
    // GitHub does not answer about it: the push goes on, and says so
    let version = world.temp.path().join("revision-v1.json");
    let away = world.temp.path().join("away.json");
    fs::rename(&version, &away).unwrap();
    for said in [world.ok(PUSH), world.ok(&["backup", "status"])] {
        assert!(said.contains("Not checked for ignored files"), "{said}");
        assert!(!said.contains("WARNING"), "{said}");
    }
    fs::rename(&away, &version).unwrap();
    let pushed = world.ok(PUSH);
    assert!(
        pushed.contains("WARNING") && pushed.contains("  skills/x/.env\n"),
        "{pushed}"
    );
    assert!(!pushed.contains("Not checked"), "{pushed}");
    // An automatic push makes no request for this, and has none to make
    for version in 0..4 {
        fs::remove_file(world.temp.path().join(format!("revision-v{version}.json"))).unwrap();
    }
    let commits = world.temp.path().join("commits.json");
    fs::rename(&commits, &away).unwrap();
    let pushed = world.ok(&["backup", "push", "--timeout", "30"]);
    assert!(!pushed.contains("Not checked"), "{pushed}");
    fs::rename(&away, &commits).unwrap();
}

/// Restore, and be killed once the files are there and git is asked about them. An
/// error is no interruption: it is undone.
fn interrupt(world: &World, args: &[&str]) {
    let reached = world.temp.path().join("reached");
    world.script(
        "git",
        &format!(
            "if grep -q restoring '{}' 2>/dev/null; then\n: > '{}'\nexec /bin/sleep 60\nfi\n\
             PATH=${{PATH#*:}}\nexec git \"$@\"",
            world.state.join("state.json").display(),
            reached.display()
        ),
    );
    kill(world, args, || reached.exists());
    fs::remove_file(world.bin.join("git")).unwrap();
    fs::remove_file(reached).unwrap();
    assert!(world.is_restoring());
}

#[test]
fn an_interrupted_restore_goes_on_as_it_began() {
    // FR-006 an additive one was finished by a mirror, which deletes.
    for backend in BACKENDS {
        let world = World::new(backend);
        world.put("AGENTS.md", "# Agents");
        world.put("skills/z/file", "backup");
        world.ok(PUSH);
        world.put("skills/z/file", "local");
        world.put("skills/mine/file", "only here");
        interrupt(&world, &["backup", "pull", "--yes", "--additive"]);
        let status = world.ok(&["backup", "status"]);
        world.ok(PULL);
        assert_eq!(world.read("skills/z/file").as_deref(), Some("backup"));
        assert_eq!(
            world.read("skills/mine/file").as_deref(),
            Some("only here"),
            "{backend:?}"
        );
        assert!(status.contains("additive: nothing is deleted"), "{status}");
        // Once it is finished, the next one is what it is asked to be
        world.ok(PULL);
        assert!(world.read("skills/mine/file").is_none());
    }
}

#[test]
fn an_interrupted_restore_still_checks_what_it_changed() {
    // FR-006 killed before git was asked about them, the files that the new rules
    // protect stayed deleted or replaced: the next run did not know of them.
    for backend in BACKENDS {
        let world = World::new(backend);
        world.put("AGENTS.md", "# Agents");
        world.put("rules/local", "private*\n");
        let settings = "[core]\n\texcludesFile = ../../rules/local\n";
        world.put("skills/settings", settings);
        world.ok(PUSH);
        world.publish_as_before("skills/x/private", "from the backup");
        for name in ["rules/local", "skills/settings"] {
            fs::remove_file(world.codex.join(name)).unwrap();
        }
        world.put("skills/x/private", "local");
        world.put("skills/x/private-too", "local");
        world.put("skills/x/private-new", "local");
        world.put("skills/mine", "local");
        let skill = world.codex.join("skills/x");
        world.git(&skill, &["init", "--quiet"]);
        world.git(&skill, &["config", "include.path", "../../settings"]);
        // More than once, and the copies are still those of the first time
        for _ in 0..2 {
            interrupt(&world, PULL);
            assert!(world.read("skills/x/private-too").is_none());
        }
        // What the user did since is not undone
        world.put("skills/x/private-new", "newer");
        let said = world.ok(PULL);
        assert_eq!(world.read("skills/x/private-new").as_deref(), Some("newer"));
        for name in ["skills/x/private", "skills/x/private-too"] {
            assert_eq!(
                world.read(name).as_deref(),
                Some("local"),
                "{backend:?} {name}\n{said}"
            );
            assert!(said.contains(name), "{said}");
        }
        assert!(world.read("skills/mine").is_none());
        assert!(!world.is_restoring());
        assert!(!world.state.join("restore").exists());
        world.ok(PUSH);
        assert!(!world.published().contains("skills/x/private-too"));
    }
}

#[test]
fn an_interrupted_restore_deletes_no_file_but_its_own() {
    // FR-006 every file with a name like those of Codexify was deleted.
    for backend in BACKENDS {
        let world = World::new(backend);
        world.put("AGENTS.md", "# Agents");
        world.put("skills/z/file", "backup");
        world.ok(PUSH);
        world.put("skills/z/file", "local");
        world.put("skills/x/.gitignore", ".codexify-tmp-*\n");
        world.put("skills/x/.codexify-tmp-notes", "ignored");
        world.put("skills/y/.codexify-tmp-notes", "mine");
        let additive = ["backup", "pull", "--yes", "--additive"];
        interrupt(&world, &additive);
        // What it was writing when it was killed
        let state: Value =
            serde_json::from_str(&fs::read_to_string(world.state.join("state.json")).unwrap())
                .unwrap();
        let left: Vec<_> = state["restoring"]["temporary"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|name| name.as_str().unwrap().to_owned())
            .collect();
        for name in &left {
            world.put(name, "half");
        }
        world.ok(&additive);
        assert_eq!(
            world.read("skills/x/.codexify-tmp-notes").as_deref(),
            Some("ignored"),
            "{backend:?}"
        );
        assert_eq!(
            world.read("skills/y/.codexify-tmp-notes").as_deref(),
            Some("mine")
        );
        assert!(!left.is_empty());
        for name in &left {
            assert!(world.read(name).is_none(), "{name}");
        }
        // And one that is not ignored is backed up like any other
        world.ok(PUSH);
        assert!(world.published().contains("skills/y/.codexify-tmp-notes"));
        assert!(!world.published().contains("skills/x/.codexify-tmp-notes"));
    }
}

#[test]
fn an_exposed_file_is_reported_when_its_rule_comes_late() {
    // FR-006 by then, it was neither here nor in the last version.
    for backend in BACKENDS {
        let world = World::new(backend);
        world.put("AGENTS.md", "# Agents");
        world.put("skills/x/.local", "exposed");
        world.ok(PUSH);
        fs::remove_dir_all(world.codex.join("skills")).unwrap();
        world.ok(PUSH);
        world.ok(PUSH);
        world.global_rules(".local\n");
        let pushed = world.ok(PUSH);
        assert!(
            pushed.contains("WARNING") && pushed.contains("  skills/x/.local\n"),
            "{backend:?} {pushed}"
        );
    }
}

#[test]
fn a_skill_may_hold_a_configuration_that_codex_would_not_read() {
    // FR-006 every pull refused a backup with a template in a skill.
    for backend in BACKENDS {
        let world = World::new(backend);
        world.put("AGENTS.md", "# Agents");
        let template = "name = {{name}}\n";
        for name in ["skills/x/template.config.toml", "skills/x/config.toml"] {
            world.put(name, template);
        }
        world.put("skills/x/hooks.json", "{{hooks}}");
        world.ok(PUSH);
        // As older versions pushed one
        world.publish_as_before("skills/y/old.config.toml", template);
        fs::remove_dir_all(world.codex.join("skills")).unwrap();
        world.ok(PULL);
        for name in ["skills/x/template.config.toml", "skills/y/old.config.toml"] {
            assert_eq!(world.read(name).as_deref(), Some(template), "{backend:?}");
        }
        // One of Codex itself is refused when it is pushed, not when it is needed
        world.put("work.config.toml", template);
        let message = world.fails(PUSH);
        assert!(message.contains("work.config.toml"), "{message}");
        world.publish_as_before("work.config.toml", template);
        world.fails(PULL);
    }
}

#[test]
fn a_new_backup_waits_for_the_push_that_is_running() {
    // FR-006 the success of that one was reported for the new target.
    let world = World::new(Backend::Repo);
    let (started, go) = (world.home.join("started"), world.home.join("go"));
    let hook = world.remote().join("hooks/pre-receive");
    let body = format!(
        "#!/bin/sh\n: > '{}'\nwhile [ ! -e '{}' ]; do sleep 0.05; done\n",
        started.display(),
        go.display()
    );
    write(&hook, &body);
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    world.put("AGENTS.md", "# Agents");
    let mut push = world.command(PUSH).spawn().unwrap();
    let start = Instant::now();
    while !started.exists() {
        assert!(start.elapsed() < Duration::from_secs(60));
        std::thread::sleep(Duration::from_millis(10));
    }
    let other = world.temp.path().join("other.git");
    world.git(
        world.temp.path(),
        &["init", "--quiet", "--bare", text(&other)],
    );
    let mut init = world
        .command(&["backup", "init", "repo", text(&other)])
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_secs(1));
    fs::write(&go, "").unwrap();
    assert!(push.wait().unwrap().success());
    assert!(init.wait().unwrap().success());
    let status = world.ok(&["backup", "status"]);
    assert!(
        status.contains("last_push = never") && status.contains("other.git"),
        "{status}"
    );
}

#[test]
fn a_restore_leaves_what_rules_are_read_from_wherever_it_is() {
    // FR-006 a rule file was known by its name, or by a checkout with files in it.
    for backend in BACKENDS {
        for (kind, rules) in [
            ("link", "skills/x/ignore.local"),
            ("empty checkout", "rules/local"),
            ("git folder", "skills/elsewhere/info/exclude"),
        ] {
            let world = World::new(backend);
            world.put("AGENTS.md", "# Agents");
            world.ok(PUSH);
            let skill = world.codex.join("skills/x");
            fs::create_dir_all(&skill).unwrap();
            match kind {
                "link" => {
                    std::os::unix::fs::symlink("ignore.local", skill.join(".gitignore")).unwrap();
                }
                "empty checkout" => {
                    world.git(&skill, &["init", "--quiet"]);
                    let rules = "../../rules/local";
                    world.git(&skill, &["config", "core.excludesFile", rules]);
                }
                _ => {
                    let folder = "--separate-git-dir=../elsewhere";
                    world.git(&skill, &["init", "--quiet", folder]);
                }
            }
            world.put(rules, "private\n");
            world.put("skills/unrelated", "not in the backup");
            for _ in 0..2 {
                let said = world.ok(PULL);
                assert_eq!(
                    world.read(rules).as_deref(),
                    Some("private\n"),
                    "{backend:?} {kind}\n{said}"
                );
                assert!(world.read("skills/unrelated").is_none());
            }
            // Also for what comes later
            world.put("skills/x/private", "local");
            world.ok(PUSH);
            assert!(
                !world.published().contains("skills/x/private"),
                "{backend:?} {kind}"
            );
            world.ok(PULL);
            assert_eq!(world.read("skills/x/private").as_deref(), Some("local"));
        }
    }
}

#[test]
fn a_restore_that_changes_what_is_ignored_is_undone() {
    // FR-006 the plan cannot know every way a file has to matter to git. Here, one
    // that is missing until now makes a checkout read its rules elsewhere.
    for backend in BACKENDS {
        let world = World::new(backend);
        world.put("AGENTS.md", "# Agents");
        world.put("skills/settings", "[core]\n\texcludesFile = other\n");
        world.put("skills/y/SKILL.md", "from the backup");
        world.ok(PUSH);
        fs::remove_dir_all(world.codex.join("skills")).unwrap();
        world.put("AGENTS.md", "# Changed");
        world.put("skills/y/SKILL.md", "local");
        world.put("skills/mine", "local");
        world.put("skills/x/private", "local");
        let skill = world.codex.join("skills/x");
        world.git(&skill, &["init", "--quiet"]);
        world.put("rules/local", "private\n");
        world.git(
            &skill,
            &["config", "core.excludesFile", "../../rules/local"],
        );
        world.git(&skill, &["config", "include.path", "../../settings"]);
        world.ok(&["notify", "on"]);
        let before = world.local_files();
        let message = world.fails(PULL);
        assert!(message.contains("undone"), "{backend:?} {message}");
        assert_eq!(world.local_files(), before, "{backend:?}");
        assert!(!world.is_restoring());
        world.ok(PUSH);
        assert!(!world.published().contains("skills/x/private"));
    }
}

#[test]
fn every_checkout_around_the_codex_home_counts() {
    // FR-006 only the nearest one was asked.
    for backend in BACKENDS {
        let mut world = World::unconfigured(backend);
        let outer = world.home.join("outer");
        let real = outer.join("middle/codex");
        fs::create_dir_all(&real).unwrap();
        fs::remove_dir(&world.codex).unwrap();
        std::os::unix::fs::symlink(&real, &world.codex).unwrap();
        for top in [&outer, &outer.join("middle"), &real] {
            world.git(top, &["init", "--quiet"]);
        }
        write(&outer.join(".gitignore"), "*.outer\n");
        write(&outer.join("middle/.git/info/exclude"), "*.middle\n");
        write(&real.join(".git/info/exclude"), "*.inner\n");
        world.codex = world.home.join(".codex");
        world.configure();
        world.put("AGENTS.md", "# Agents");
        for name in ["skills/x/a.outer", "skills/x/b.middle", "skills/x/c.inner"] {
            world.put(name, "local");
        }
        world.ok(PUSH);
        assert_eq!(
            world.published(),
            ["AGENTS.md".to_owned()].into(),
            "{backend:?}"
        );
        world.ok(PULL);
        assert_eq!(world.read("skills/x/a.outer").as_deref(), Some("local"));
    }
}

#[test]
fn an_exposed_file_is_reported_whatever_the_backup_says_of_it() {
    // FR-006 a `!` that only the remote has took back the rule that is here.
    for backend in BACKENDS {
        let world = World::new(backend);
        world.put("AGENTS.md", "# Agents");
        world.put("skills/x/.gitignore", "!.env\n");
        world.put("skills/x/.env", "exposed");
        world.ok(PUSH);
        assert!(world.published().contains("skills/x/.env"));
        fs::remove_dir_all(world.codex.join("skills")).unwrap();
        world.put(".gitignore", ".env\n");
        let pushed = world.ok(PUSH);
        assert!(
            pushed.contains("WARNING") && pushed.contains("  skills/x/.env\n"),
            "{backend:?} {pushed}"
        );
    }
}

/// A volume that tells `File` from `file`, which the one of macOS does not.
#[cfg(target_os = "macos")]
struct Volume(PathBuf);

#[cfg(target_os = "macos")]
impl Volume {
    fn new(world: &World) -> Self {
        let image = world.temp.path().join("volume.dmg");
        let place = world.temp.path().join("volume");
        fs::create_dir(&place).unwrap();
        let hdiutil = |args: &[&str]| {
            // It is sometimes busy with another image
            for _ in 0..10 {
                let output = Command::new("/usr/bin/hdiutil")
                    .args(args)
                    .output()
                    .unwrap();
                if output.status.success() {
                    return;
                }
                std::thread::sleep(Duration::from_secs(1));
            }
            panic!("hdiutil {args:?} failed");
        };
        let kind = "Case-sensitive APFS";
        hdiutil(&[
            "create",
            "-quiet",
            "-size",
            "20m",
            "-fs",
            kind,
            text(&image),
        ]);
        let attach = ["attach", "-quiet", "-nobrowse", "-mountpoint", text(&place)];
        hdiutil(&[&attach[..], &[text(&image)]].concat());
        Self(place)
    }
}

#[cfg(target_os = "macos")]
impl Drop for Volume {
    fn drop(&mut self) {
        let _ = Command::new("/usr/bin/hdiutil")
            .args(["detach", "-quiet", "-force", text(&self.0)])
            .output();
    }
}

#[cfg(target_os = "macos")]
#[test]
fn names_that_meet_on_the_way_are_not_lost() {
    // FR-006 the temporary folder, the cache and the Codex home may be on volumes
    // that do not agree about which names are one.
    for backend in BACKENDS {
        let mut world = World::new(backend);
        let volume = Volume::new(&world);
        let here = world.codex.clone();
        world.codex = volume.0.join("codex");
        world.put("AGENTS.md", "# Agents");
        world.put("skills/x/File", "one");
        world.put("skills/x/file", "two");
        let message = world.fails(PUSH);
        assert!(
            message.contains("skills/x/File") && message.contains("skills/x/file"),
            "{backend:?} {message}"
        );
        assert!(world.published_or_nothing().is_empty(), "{backend:?}");
        if backend == Backend::Repo {
            continue;
        }
        // Where the snapshot can hold both, they are backed up
        let temporary = volume.0.join("tmp");
        fs::create_dir(&temporary).unwrap();
        let with_volume = |args: &[&str], world: &World| {
            let output = world.command(args).env("TMPDIR", &temporary).output();
            let output = output.unwrap();
            (output.status.success(), said(&output))
        };
        let (success, message) = with_volume(PUSH, &world);
        assert!(success, "{message}");
        world.apply_request();
        assert_eq!(world.published().len(), 3);
        // And a restore where they meet changes nothing
        world.codex = here;
        world.put("AGENTS.md", "# Changed");
        world.put("skills/mine", "local");
        let before = world.local_files();
        let (success, message) = with_volume(PULL, &world);
        assert!(!success && message.contains("skills/x/File"), "{message}");
        assert_eq!(world.local_files(), before);
        assert!(!world.is_restoring());
    }
}

#[test]
fn a_file_named_as_a_secret_is_not_published_unless_a_rule_says_so() {
    // FR-006 a rule that was forgotten, or that is missed, is no permission.
    let secrets = [
        "skills/x/.env",
        "skills/x/.env.production",
        "skills/x/prod.env",
        "skills/x/server.key",
        "skills/x/server.PEM",
        "hooks/id_ed25519",
    ];
    for backend in BACKENDS {
        let world = World::new(backend);
        world.put("AGENTS.md", "# Agents");
        world.put("skills/x/.env.example", "PIN=");
        world.put("skills/x/environment.md", "text");
        world.put("skills/x/.env.d/notes", "text");
        let certificate = "-----BEGIN CERTIFICATE-----\nabc\n-----END CERTIFICATE-----\n";
        world.put("skills/x/roots.pem", certificate);
        world.ok(PUSH);
        let public = world.published();
        assert_eq!(public.len(), 5, "{public:?}");
        for name in secrets {
            world.put(name, "1234");
            let message = world.fails(PUSH);
            assert!(message.contains(name), "{backend:?} {message}");
            let status = world.ok(&["backup", "status"]);
            assert!(
                status.contains(name) && status.contains("'!.env'"),
                "{status}"
            );
            assert_eq!(world.published(), public, "{backend:?}");
            // A rule that takes everything back does not know about it
            world.put("skills/.gitignore", "!*\n!x/**\n");
            world.fails(PUSH);
            fs::remove_file(world.codex.join("skills/.gitignore")).unwrap();
            fs::remove_file(world.codex.join(name)).unwrap();
        }
        world.put("skills/x/.env", "1234");
        world.put("skills/x/.gitignore", "!.env\n");
        world.ok(PUSH);
        assert!(world.published().contains("skills/x/.env"));
        // An older backup that has one is restored
        world.publish_as_before("skills/y/.env", "from the backup");
        world.ok(PULL);
        assert!(world.read("skills/y/.env").is_some());
    }
}

#[test]
fn a_checkout_that_was_a_submodule_of_the_backup_does_not_stop_a_push() {
    // FR-006 0.4.0 recorded a checkout as a submodule. Once the history had files
    // below it as well, git was asked about an empty name, by every push.
    for backend in BACKENDS {
        let world = World::new(backend);
        world.put("AGENTS.md", "# Agents");
        match backend {
            Backend::Repo => {
                world.edit_remote(|codex| {
                    let skill = codex.join("skills/x");
                    write(&skill.join("a"), "text");
                    world.git(&skill, &["init", "--quiet"]);
                    world.git(&skill, &["add", "a"]);
                    let args = ["-c", "commit.gpgSign=false", "commit", "-qm", "skill"];
                    world.git(&skill, &args);
                });
                let entry = world.git(&world.remote(), &["ls-tree", "HEAD", "codex/skills/x"]);
                assert!(entry.starts_with("160000 commit"), "{entry}");
            }
            Backend::Gist => world.publish_as_before("skills/x", "text"),
        }
        let skill = world.codex.join("skills/x");
        world.put("skills/x/a", "text");
        world.put("skills/x/b", "text");
        world.git(&skill, &["init", "--quiet"]);
        world.ok(PUSH);
        assert!(world.published().contains("skills/x/b"));
        write(&skill.join(".git/info/exclude"), "b\n");
        fs::remove_file(skill.join("b")).unwrap();
        let pushed = world.ok(PUSH);
        assert!(pushed.contains("  skills/x/b\n"), "{backend:?} {pushed}");
        assert!(!world.published().contains("skills/x/b"));
        world.ok(PUSH);
    }
}

#[test]
fn a_restore_keeps_the_files_of_a_skill_that_the_backup_only_names() {
    // FR-006 0.4.0 recorded a checkout as a submodule, without its files. A mirror
    // restore took them for deleted.
    let world = World::new(Backend::Repo);
    world.edit_remote(|codex| {
        write(&codex.join("AGENTS.md"), "# Remote");
        let skill = codex.join("skills/x");
        write(&skill.join("a"), "text");
        world.git(&skill, &["init", "--quiet"]);
        world.git(&skill, &["add", "a"]);
        let args = ["-c", "commit.gpgSign=false", "commit", "-qm", "skill"];
        world.git(&skill, &args);
    });
    world.put("AGENTS.md", "# Here");
    world.put("skills/x/a", "text");
    world.put("skills/xy", "not in the backup");
    let pulled = world.ok(PULL);
    assert_eq!(world.read("AGENTS.md").as_deref(), Some("# Remote"));
    assert_eq!(world.read("skills/x/a").as_deref(), Some("text"));
    assert_eq!(world.read("skills/xy"), None);
    assert!(pulled.contains("  skills/x\n"), "{pulled}");
}

/// Run `during` while a restore waits for its answer, which is yes.
fn pull_while(world: &World, during: impl FnOnce()) -> (bool, String) {
    let mut child = world
        .command(&["backup", "pull"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = Vec::new();
    let stdout = child.stdout.as_mut().unwrap();
    while !output.ends_with(b"[y/N] ") {
        let mut byte = [0];
        stdout.read_exact(&mut byte).unwrap();
        output.push(byte[0]);
    }
    during();
    child.stdin.take().unwrap().write_all(b"y\n").unwrap();
    let output = child.wait_with_output().unwrap();
    (output.status.success(), said(&output))
}

#[test]
fn a_restore_does_not_replace_what_changed_while_it_waited() {
    // FR-006 only the files of the diff were confirmed.
    let world = World::new(Backend::Repo);
    world.put("AGENTS.md", "# Agents");
    world.put("skills/x/a", "text");
    world.ok(PUSH);
    world.put("AGENTS.md", "# Changed");
    let (success, message) = pull_while(&world, || world.put("skills/x/a", "a new edit"));
    assert!(!success, "{message}");
    assert_eq!(world.read("skills/x/a").as_deref(), Some("a new edit"));
    assert_eq!(world.read("AGENTS.md").as_deref(), Some("# Changed"));
    assert!(!world.is_restoring());
}

#[test]
fn a_restore_keeps_the_settings_changed_while_it_waited() {
    // FR-006 the state read before the question was written back after it.
    let world = World::new(Backend::Repo);
    world.put("AGENTS.md", "# Agents");
    world.ok(PUSH);
    world.ok(&["backup", "auto", "on"]);
    world.put("AGENTS.md", "# Changed");
    let (success, message) = pull_while(&world, || {
        world.ok(&["backup", "auto", "off"]);
    });
    assert!(success, "{message}");
    let status = world.ok(&["backup", "status"]);
    assert!(status.contains("auto = false"), "{status}");
}

#[test]
fn a_pattern_with_a_wildcard_does_not_name_a_secret() {
    // FR-006 `!*.local` counted as a word about `.env.local`.
    for backend in BACKENDS {
        let world = World::new(backend);
        world.put("AGENTS.md", "# Agents");
        world.put("skills/x/.env.local", "PIN=1234");
        for rule in ["!*.local", "!.env.*", "!.env.loca?", "!.env.loca[l]"] {
            world.put("skills/x/.gitignore", &format!("{rule}\n"));
            let message = world.fails(PUSH);
            assert!(
                message.contains("skills/x/.env.local"),
                "{backend:?} {rule} {message}"
            );
        }
        for rule in ["!.env.local", "!/.env.local"] {
            world.put("skills/x/.gitignore", &format!("{rule}\n"));
            world.ok(PUSH);
            assert!(world.published().contains("skills/x/.env.local"), "{rule}");
        }
    }
}

#[test]
fn an_error_in_the_configuration_does_not_show_its_line() {
    // FR-006 the parser repeats the line, which may hold a credential.
    for backend in BACKENDS {
        let world = World::new(backend);
        world.put("AGENTS.md", "# Agents");
        world.put("config.toml", "model = \"one\"\n");
        world.ok(PUSH);
        world.ok(&["notify", "on"]);
        world.ok(&["backup", "hooks", "on"]);
        let value = concat!("hunter", "2-hunter2");
        let broken = format!("model = \"one\"\npassword = \"{value}\" oops\n");
        world.put("config.toml", &broken);
        world.put("AGENTS.md", "# Changed");
        for args in [
            PULL,
            PUSH,
            &["backup", "push", "--quiet"],
            &["notify", "on"],
            &["notify", "off"],
            &["notify", "status"],
            &["status"],
        ] {
            let said = world.fails(args);
            assert!(!said.contains(value), "{backend:?} {args:?} {said}");
            assert!(
                said.contains("config.toml") && said.contains("line 2"),
                "{backend:?} {args:?} {said}"
            );
        }
        for args in [&["doctor"][..], &["backup", "status"]] {
            let (_, said) = world.run(args);
            assert!(!said.contains(value), "{backend:?} {args:?} {said}");
        }
        // Nothing was begun, so nothing has to be finished
        assert!(!world.is_restoring());
        assert_eq!(world.read("config.toml"), Some(broken));
        world.put("config.toml", "model = \"two\"\n");
        world.ok(PULL);
        assert_eq!(world.read("AGENTS.md").as_deref(), Some("# Agents"));
    }
}

#[test]
fn a_restore_that_fails_half_way_is_undone() {
    // FR-006 an error after the first file left a mix of two configurations.
    for backend in BACKENDS {
        let world = World::new(backend);
        world.put("AGENTS.md", "# Agents");
        world.put("hooks/new/run", "from the backup");
        world.put("skills/x/SKILL.md", "from the backup");
        world.ok(PUSH);
        fs::remove_dir_all(world.codex.join("hooks")).unwrap();
        world.put("AGENTS.md", "# Changed");
        world.put("skills/x/SKILL.md", "local");
        world.put("skills/mine", "local");
        world.ok(&["notify", "on"]);
        let before = world.local_files();
        let folder = world.codex.join("skills/x");
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o555)).unwrap();
        let message = world.fails(PULL);
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            message.contains("undone") && message.contains("skills/x"),
            "{backend:?} {message}"
        );
        assert_eq!(world.local_files(), before, "{backend:?}");
        assert!(!world.codex.join("hooks").exists());
        assert!(!world.is_restoring());
        world.ok(PULL);
        assert_eq!(world.read("AGENTS.md").as_deref(), Some("# Agents"));
        assert!(world.read("skills/mine").is_none());
    }
}

#[test]
fn a_restore_whose_hooks_cannot_be_attached_changes_nothing() {
    // FR-006 the files were there, then every run failed at the hooks, and nothing
    // could be pushed any more.
    for backend in BACKENDS {
        let world = World::new(backend);
        world.put("AGENTS.md", "# Agents");
        world.ok(PUSH);
        for (name, content) in [
            ("hooks.json", r#"{"hooks":{"Stop":{}}}"#),
            ("hooks.json", r#"{"hooks":{"PermissionRequest":{}}}"#),
            ("hooks.json", r#"{"hooks":[]}"#),
            ("config.toml", "tui = 3\n"),
        ] {
            world.publish_as_before(name, content);
            world.ok(&["backup", "hooks", "on"]);
            world.ok(&["notify", "on"]);
            world.put("AGENTS.md", "# Changed");
            world.put("skills/mine", "local");
            let before = world.local_files();
            for _ in 0..2 {
                let message = world.fails(PULL);
                assert!(
                    message.contains(name) || message.contains("undone"),
                    "{message}"
                );
                assert_eq!(world.local_files(), before, "{backend:?} {content}");
                assert!(!world.is_restoring(), "{backend:?} {content}");
            }
            // So the next push still works, and mends the backup
            world.ok(PUSH);
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn a_file_and_a_folder_that_meet_change_nothing() {
    // FR-006 `File` was written, then the folder `file` had no place, now and in
    // every run after.
    let mut world = World::new(Backend::Gist);
    let volume = Volume::new(&world);
    let here = world.codex.clone();
    let temporary = volume.0.join("tmp");
    fs::create_dir(&temporary).unwrap();
    let run = |args: &[&str], world: &World| {
        let output = world.command(args).env("TMPDIR", &temporary).output();
        let output = output.unwrap();
        (output.status.success(), said(&output))
    };
    world.codex = volume.0.join("codex");
    world.put("AGENTS.md", "# Agents");
    world.put("skills/x/File", "one");
    world.put("skills/x/file/data", "two");
    let (success, message) = run(PUSH, &world);
    assert!(success, "{message}");
    world.apply_request();
    assert_eq!(world.published().len(), 3);
    world.codex = here;
    world.put("AGENTS.md", "# Changed");
    let before = world.local_files();
    for _ in 0..2 {
        let (success, message) = run(PULL, &world);
        assert!(!success && message.contains("skills/x/file"), "{message}");
        assert_eq!(world.local_files(), before);
        assert!(!world.codex.join("skills").exists());
        assert!(!world.is_restoring());
    }
}

#[test]
fn a_restored_file_protects_as_soon_as_git_reads_it() {
    // FR-006 a configuration, or a link, can name a file that only the backup has.
    // The plan did not know its rules, and the last check disregarded them.
    for backend in BACKENDS {
        for kind in ["excludes file", "link", "include"] {
            let world = World::new(backend);
            world.put("AGENTS.md", "# Agents");
            world.put("rules/local", "private*\n");
            let settings = "[core]\n\texcludesFile = ../../rules/local\n";
            world.put("skills/settings", settings);
            world.ok(PUSH);
            world.publish_as_before("skills/x/private", "from the backup");
            for name in ["rules/local", "skills/settings"] {
                fs::remove_file(world.codex.join(name)).unwrap();
            }
            let skill = world.codex.join("skills/x");
            world.put("skills/x/private", "local");
            world.put("skills/x/private-too", "local");
            world.put("skills/mine", "local");
            let rules = "../../rules/local";
            if kind == "link" {
                std::os::unix::fs::symlink(rules, skill.join(".gitignore")).unwrap();
            } else {
                world.git(&skill, &["init", "--quiet"]);
                let setting = match kind {
                    "include" => ["config", "include.path", "../../settings"],
                    _ => ["config", "core.excludesFile", rules],
                };
                world.git(&skill, &setting);
            }
            let before = world.local_files();
            if kind == "include" {
                // Nothing names it before the restore, so only the check can tell
                let message = world.fails(PULL);
                assert!(message.contains("undone"), "{backend:?} {message}");
                assert_eq!(world.local_files(), before, "{backend:?}");
                assert!(!world.is_restoring());
                continue;
            }
            let said = world.ok(PULL);
            for name in ["skills/x/private", "skills/x/private-too"] {
                assert_eq!(
                    world.read(name).as_deref(),
                    Some("local"),
                    "{backend:?} {kind} {name}\n{said}"
                );
            }
            assert_eq!(world.read("rules/local").as_deref(), Some("private*\n"));
            assert!(world.read("skills/mine").is_none());
        }
    }
}

/// A small generator, so that a failure is replayed from its seed.
struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % limit as u64) as usize
    }

    fn pick<'a>(&mut self, from: &[&'a str]) -> &'a str {
        from[self.below(from.len())]
    }
}

impl World {
    /// Every file that a backup may hold, with its content.
    fn local_files(&self) -> BTreeMap<String, String> {
        let mut files = BTreeMap::new();
        // What a killed restore was writing is its own
        let state: Value = fs::read(self.state.join("state.json"))
            .ok()
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .unwrap_or_default();
        let temporary = &state["restoring"]["temporary"];
        let is_temporary = |name: &str| {
            temporary
                .as_array()
                .is_some_and(|names| names.iter().any(|other| other == name))
        };
        let mut folders = vec![self.codex.clone()];
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(folder).unwrap() {
                let entry = entry.unwrap();
                let name = entry.file_name().into_string().unwrap();
                if entry.file_type().unwrap().is_dir() {
                    if name != ".git" {
                        folders.push(entry.path());
                    }
                } else if entry.file_type().unwrap().is_file() {
                    let relative = entry.path().strip_prefix(&self.codex).unwrap().to_owned();
                    if relative != Path::new(".gitignore") && !is_temporary(text(&relative)) {
                        files.insert(
                            relative.to_str().unwrap().to_owned(),
                            fs::read_to_string(entry.path()).unwrap(),
                        );
                    }
                }
            }
        }
        files
    }

    /// What git itself says about the real files, where they are.
    fn excluded_by_git<'a>(&self, names: impl Iterator<Item = &'a String>) -> BTreeSet<String> {
        let own = self.temp.path().join("own.git");
        if !own.exists() {
            self.git(self.temp.path(), &["init", "--quiet", "--bare", "own.git"]);
        }
        let names: Vec<_> = names.cloned().collect();
        let mut excluded = BTreeSet::new();
        let real = fs::canonicalize(&self.codex).unwrap();
        // The Codex home on its own, the skill that is a checkout, and every
        // checkout around the Codex home. The rules of a link are asked about in
        // place of the global ones, as git does not read them there.
        let linked = "skills/linked/";
        let rules = format!(
            "core.excludesFile={}",
            self.codex.join(linked).join(".gitignore").display()
        );
        let mut repositories = vec![
            (self.codex.clone(), String::new(), String::new(), Some(None)),
            (
                self.codex.join(linked),
                linked.to_owned(),
                String::new(),
                Some(Some(rules)),
            ),
            (
                self.codex.join("skills/a"),
                "skills/a/".to_owned(),
                String::new(),
                None,
            ),
        ];
        for top in real.ancestors().take_while(|top| *top != self.home) {
            let above = real.strip_prefix(top).unwrap();
            let above = if above == Path::new("") {
                String::new()
            } else {
                format!("{}/", text(above))
            };
            repositories.push((top.to_path_buf(), String::new(), above, None));
        }
        for (directory, below, above, alone) in repositories {
            if !directory.exists() || alone.is_none() && !directory.join(".git").exists() {
                continue;
            }
            let mut command = Command::new("git");
            self.environment(&mut command);
            if let Some(rules) = alone {
                command
                    .env("GIT_DIR", &own)
                    .env("GIT_WORK_TREE", &directory)
                    .args(["-c", "core.bare=false"]);
                if let Some(rules) = rules {
                    command.args(["-c", &rules]);
                }
            }
            let input: String = names
                .iter()
                .filter_map(|name| name.strip_prefix(&below))
                .map(|name| format!("{above}{name}\0"))
                .collect();
            let list = self.temp.path().join("names");
            fs::write(&list, input).unwrap();
            let output = command
                .args(["check-ignore", "--no-index", "--stdin", "-z"])
                .current_dir(&directory)
                .stdin(fs::File::open(list).unwrap())
                .output()
                .unwrap();
            assert!(
                output.status.code().is_some_and(|code| code < 2),
                "{}",
                said(&output)
            );
            excluded.extend(
                String::from_utf8(output.stdout)
                    .unwrap()
                    .split_terminator('\0')
                    .map(|name| format!("{below}{}", name.strip_prefix(&above).unwrap())),
            );
        }
        excluded
    }

    /// The versions of the backup after `known`, and how many there are.
    fn versions_after(&self, known: &mut usize) -> Vec<BTreeMap<String, String>> {
        if self.backend == Backend::Gist {
            *known += 1;
            let gist = self.gist();
            return vec![
                self.published()
                    .into_iter()
                    .map(|name| {
                        let flat: String = name.bytes().map(|byte| format!("{byte:02x}")).collect();
                        // None is an empty file: what is lost would differ from here.
                        let content = gist["files"][format!("codexify-{flat}")]["content"]
                            .as_str()
                            .unwrap_or_default();
                        let content = (0..content.len() / 2)
                            .map(|at| u8::from_str_radix(&content[at * 2..][..2], 16).unwrap())
                            .collect();
                        (name, String::from_utf8(content).unwrap())
                    })
                    .collect(),
            ];
        }
        let commits = self.git(&self.remote(), &["rev-list", "--reverse", "--all"]);
        let new: Vec<_> = commits.lines().skip(*known).collect();
        *known += new.len();
        new.into_iter()
            .map(|commit| {
                let listed = self.git(
                    &self.remote(),
                    &["ls-tree", "-r", "--name-only", "-z", commit],
                );
                listed
                    .split_terminator('\0')
                    .map(|path| {
                        let content = self.git(
                            &self.remote(),
                            &["cat-file", "blob", &format!("{commit}:{path}")],
                        );
                        (path.strip_prefix("codex/").unwrap().to_owned(), content)
                    })
                    .collect()
            })
            .collect()
    }

    fn is_restoring(&self) -> bool {
        fs::read_to_string(self.state.join("state.json"))
            .is_ok_and(|state| state.contains("restoring"))
    }

    /// The copies that Codexify keeps of what it replaces.
    fn kept_copies(&self) -> BTreeSet<String> {
        fs::read_dir(self.state.join("backups"))
            .map(|entries| {
                entries
                    .filter_map(|entry| fs::read_to_string(entry.unwrap().path()).ok())
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// One life of a Codex home. Returns how many pushes and restores succeeded.
fn live(seed: u64, steps: usize) -> (usize, usize) {
    let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    for _ in 0..8 {
        random.below(2);
    }
    let mut world = World::unconfigured(BACKENDS[usize::from(random.below(3) == 0)]);
    let around = random.below(2) == 0;
    if around {
        let real = world.home.join("dotfiles/linked");
        fs::create_dir_all(&real).unwrap();
        fs::remove_dir(&world.codex).unwrap();
        std::os::unix::fs::symlink(&real, &world.codex).unwrap();
        world.git(&world.home.join("dotfiles"), &["init", "--quiet"]);
        world.codex = world.home.join(".codex");
    }
    world.configure();
    world.put("AGENTS.md", "# Agents");
    fs::create_dir_all(world.codex.join("skills/a")).unwrap();
    let itself = random.below(2) == 0;
    if itself {
        world.git(&world.codex, &["init", "--quiet"]);
    }
    let checkout = world.codex.join("skills/a");
    world.git(&checkout, &["init", "--quiet"]);
    let excludes = [None, Some("ignore.local"), Some("../../rules/for-a")][random.below(3)];
    if let Some(rules) = excludes {
        world.git(&checkout, &["config", "core.excludesFile", rules]);
    }
    if random.below(2) == 0 {
        world.git(&checkout, &["config", "core.ignoreCase", "false"]);
    }
    // Git disregards it, and it leads to a file that a backup may hold
    let link = world.codex.join("skills/linked/.gitignore");
    write(&world.codex.join("rules/linked"), "!.local\n!*.log\n");
    fs::create_dir_all(world.codex.join("skills/linked")).unwrap();
    std::os::unix::fs::symlink("../../rules/linked", link).unwrap();
    let hook = world.remote().join("hooks/pre-receive");

    let folders = [
        "skills/a",
        "skills/a/sub",
        "skills/b",
        "skills/é",
        "hooks",
        "skills",
        "skills/linked",
    ];
    let leaves = [
        "file",
        ".local",
        "x.log",
        "keep.log",
        "data/one",
        "data/b/two",
        "SKILL.md",
        "é.log",
        ".codexify-tmp-mine",
        ".env",
    ];
    let rules = [
        ".local\n",
        "*.log\n",
        "*.log\n!keep.log\n",
        "data/\n",
        "/skills/a/.local\n",
        "sub/.local\n",
        "*\n!SKILL.md\n!.gitignore\n",
        "!.local\n",
        "!.env\n",
        "é*\n",
        "*.log\n!KEEP.LOG\n",
        "/linked/skills/b/\n",
        "",
    ];
    let mut places = vec![
        world.codex.join(".gitignore"),
        world.codex.join("skills/.gitignore"),
        world.codex.join("skills/a/.gitignore"),
        world.codex.join("skills/a/sub/.gitignore"),
        world.codex.join("skills/b/.gitignore"),
        world.codex.join("skills/a/.git/info/exclude"),
        world.home.join("global-ignore"),
        world.codex.join("rules/linked"),
    ];
    if around {
        places.push(world.home.join("dotfiles/.gitignore"));
        places.push(world.home.join("dotfiles/.git/info/exclude"));
    }
    places.extend(excludes.map(|rules| {
        world.codex.join(match rules {
            "ignore.local" => "skills/a/ignore.local",
            _ => "rules/for-a",
        })
    }));
    if itself {
        places.push(world.codex.join(".git/info/exclude"));
    }
    world.global_rules("");

    let mut known = 0;
    let mut published = BTreeSet::new();
    let mut interrupted = BTreeSet::new();
    let mut deletes_nothing = false;
    let (mut pushes, mut pulls) = (0, 0);
    for step in 0..steps {
        let rules_now: Vec<_> = places
            .iter()
            .filter_map(|place| Some((place, fs::read_to_string(place).ok()?)))
            .collect();
        let context = format!(
            "seed {seed}, step {step}, {:?}, {rules_now:#?}",
            world.backend
        );
        match random.below(12) {
            0..4 => {
                for _ in 0..3 {
                    let name = format!("{}/{}", random.pick(&folders), random.pick(&leaves));
                    world.put(&name, &format!("content {step} of {name}"));
                }
            }
            4 => {
                let files: Vec<_> = world.local_files().into_keys().collect();
                let name = &files[random.below(files.len())];
                let path = world.codex.join(name);
                if name.ends_with("/file") {
                    fs::rename(&path, path.with_file_name("FILE")).unwrap();
                } else if name != "AGENTS.md" {
                    fs::remove_file(path).unwrap();
                }
            }
            5 | 6 => {
                let place = &places[random.below(places.len())];
                if random.below(4) == 0 && place.exists() {
                    fs::remove_file(place).unwrap();
                } else {
                    let rule = random.pick(&rules);
                    // A checkout that ignores the whole Codex home has its own test
                    if !(rule.starts_with("*\n")
                        && place.starts_with(world.home.join("dotfiles"))
                        && !place.starts_with(fs::canonicalize(&world.codex).unwrap()))
                    {
                        write(place, rule);
                    }
                }
            }
            7..9 => {
                let refused = world.backend == Backend::Repo && random.below(4) == 0;
                if refused {
                    write(&hook, "#!/bin/sh\nexit 1\n");
                    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
                }
                let files = world.local_files();
                let excluded = world.excluded_by_git(files.keys());
                let killed = random.below(5) == 0;
                let (success, said) = if killed {
                    let delay = Duration::from_millis(random.below(600) as u64);
                    let start = Instant::now();
                    kill(&world, PUSH, || start.elapsed() > delay);
                    let _ = fs::remove_file(world.temp.path().join("request.json"));
                    (false, String::new())
                } else {
                    world.run(PUSH)
                };
                if refused {
                    let _ = fs::remove_file(&hook);
                }
                assert!(
                    success
                        || refused
                        || killed
                        || said.contains("interrupted")
                        || said.contains("git ignores every")
                        || said.contains("usually hold secrets"),
                    "{context}: {said}"
                );
                pushes += usize::from(success);
                let is_secret =
                    |name: &&String| name.ends_with("/.env") && !excluded.contains(*name);
                let secrets: Vec<_> = files.keys().filter(is_secret).collect();
                if said.contains("usually hold secrets") {
                    assert!(!secrets.is_empty(), "{context}: {said}");
                    for name in secrets {
                        fs::remove_file(world.codex.join(name)).unwrap();
                    }
                } else if success && !secrets.is_empty() {
                    let mentioned = rules_now.iter().any(|(_, rule)| rule.contains("!.env"));
                    assert!(mentioned, "{context}: published {secrets:?}");
                }
                if killed && world.backend == Backend::Gist {
                    continue;
                }
                if !success && !killed {
                    let before = known;
                    if world.backend == Backend::Repo {
                        world.versions_after(&mut known);
                    }
                    assert_eq!(before, known, "{context}: a failed push published");
                    continue;
                }
                for version in world.versions_after(&mut known) {
                    for (name, content) in &version {
                        assert!(!excluded.contains(name), "{context}: published {name}");
                        published.insert(content.clone());
                    }
                    let complete: BTreeSet<_> = files
                        .keys()
                        .filter(|name| !excluded.contains(*name))
                        .cloned()
                        .collect();
                    let version: BTreeSet<_> = version.into_keys().collect();
                    assert_eq!(version, complete, "{context}: incomplete");
                }
            }
            _ => {
                let before = world.local_files();
                let mut excluded = world.excluded_by_git(before.keys());
                excluded.extend(
                    interrupted
                        .iter()
                        .filter(|name| before.contains_key(*name))
                        .cloned(),
                );
                let (mut success, mut said) = (false, String::from("killed"));
                match random.below(4) {
                    0 => {
                        let delay = Duration::from_millis(random.below(400) as u64);
                        let start = Instant::now();
                        let additive = random.below(2) == 0;
                        let mut args = PULL.to_vec();
                        args.extend(additive.then_some("--additive"));
                        kill(&world, &args, || start.elapsed() > delay);
                        if world.is_restoring() {
                            deletes_nothing |= additive;
                            interrupted.clone_from(&excluded);
                        }
                    }
                    1 => {
                        (success, said) = world.run(&["backup", "pull", "--yes", "--additive"]);
                    }
                    _ => (success, said) = world.run(PULL),
                }
                for (place, rule) in &rules_now {
                    assert_eq!(
                        fs::read_to_string(place).ok().as_ref(),
                        Some(rule),
                        "{context}: {}\n{said}",
                        place.display()
                    );
                }
                let after = world.local_files();
                let copies = world.kept_copies();
                for (name, content) in &before {
                    if excluded.contains(name) {
                        assert_eq!(after.get(name), Some(content), "{context}: {name}\n{said}");
                    }
                    assert!(
                        after.get(name) == Some(content)
                            || published.contains(content)
                            || copies.contains(content),
                        "{context}: lost {name}\n{said}"
                    );
                }
                if deletes_nothing {
                    for name in before.keys() {
                        assert!(
                            world.codex.join(name).exists(),
                            "{context}: deleted {name}\n{said}"
                        );
                    }
                }
                deletes_nothing &= world.is_restoring();
                if success {
                    pulls += 1;
                    interrupted.clear();
                    let still = world.excluded_by_git(excluded.iter());
                    assert_eq!(still, excluded, "{context}: no longer ignored\n{said}");
                    for name in world.excluded_by_git(before.keys()) {
                        assert_eq!(
                            after.get(&name),
                            before.get(&name),
                            "{context}: {name} is ignored now\n{said}"
                        );
                    }
                    assert!(!world.is_restoring(), "{context}");
                }
            }
        }
    }
    (pushes, pulls)
}

#[test]
fn no_excluded_file_is_published_and_no_file_is_lost_whatever_happens() {
    // FR-006 the two promises of a backup, on random trees, rules, refused
    // pushes and killed restores. CODEXIFY_TEST_LIVES asks for more of them, and
    // CODEXIFY_TEST_SEED for one again.
    let number = |name: &str| std::env::var(name).ok()?.parse::<u64>().ok();
    if let Some(seed) = number("CODEXIFY_TEST_SEED") {
        live(seed, 40);
        return;
    }
    let lives = number("CODEXIFY_TEST_LIVES").unwrap_or(4);
    let (mut pushes, mut pulls) = (0, 0);
    for seed in 1..=lives {
        let done = live(seed, 40);
        pushes += done.0;
        pulls += done.1;
    }
    let lives = usize::try_from(lives).unwrap();
    assert!(pushes >= lives && pulls >= lives, "{pushes} {pulls}");
}
