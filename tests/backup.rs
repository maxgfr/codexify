//! What a backup publishes and what a restore leaves, against a local bare
//! repository and a fake `gh`. Nothing here reads the developer's home.
#![cfg(unix)]

use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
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
                        "if [ \"$2\" = --method ]; then /bin/cat > '{}'; else /bin/cat '{}'; fi",
                        self.temp.path().join("request.json").display(),
                        self.temp.path().join("gist.json").display()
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

    fn write_gist(&self, content: &Value) {
        fs::write(
            self.temp.path().join("gist.json"),
            serde_json::to_vec(content).unwrap(),
        )
        .unwrap();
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
                let manifest = gist["files"]["codexify-manifest.json"]["content"]
                    .as_str()
                    .unwrap_or("{}");
                serde_json::from_str::<BTreeMap<String, String>>(manifest)
                    .unwrap()
                    .into_values()
                    .collect()
            }
        }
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
        world.put("skills/x/.env", "first");
        world.ok(PUSH);
        world.put("skills/x/.GITIGNORE", ".env\n");
        world.put("skills/x/.env", "second");
        let pushed = world.ok(PUSH);
        assert!(pushed.contains("WARNING"), "{pushed}");
        assert!(
            !world.published().contains("skills/x/.env"),
            "{backend:?} {:?}",
            world.published()
        );
        if backend == Backend::Repo {
            let history = world.git(&world.remote(), &["log", "--all", "-p"]);
            assert!(!history.contains("second"), "{history}");
        }
        // And a restore neither replaces the rules nor the file
        world.ok(PULL);
        assert_eq!(world.read("skills/x/.env").unwrap(), "second");
        assert_eq!(world.read("skills/x/.gitignore").unwrap(), ".env\n");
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
    world.put("skills/x/.env", "too early");
    world.fails(PUSH);
    fs::remove_file(&hook).unwrap();
    world.put("skills/x/.gitignore", ".env\n");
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
    world.put("skills/y/.env", "too early");
    world.fails(PUSH);
    fs::remove_file(&hook).unwrap();
    world.put("skills/y/.gitignore", ".env\n");
    world.ok(PUSH);
    assert!(!world.ever_published().contains("skills/y/.env"));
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
                // One that protects nothing follows the backup
                assert!(world.read("skills/other/.gitignore").is_none());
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
