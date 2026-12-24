#![cfg(unix)]

use assert_cmd::Command;
use predicates::prelude::PredicateBooleanExt;
use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

struct Sandbox {
    temp: tempfile::TempDir,
    codex: PathBuf,
    state: PathBuf,
    bin: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let codex = temp.path().join("codex");
        let state = temp.path().join("codexify");
        let bin = temp.path().join("bin");
        fs::create_dir_all(&codex).unwrap();
        fs::write(
            codex.join("models_cache.json"),
            include_str!("fixtures/models-current.json"),
        )
        .unwrap();
        fs::create_dir_all(&bin).unwrap();
        Self {
            temp,
            codex,
            state,
            bin,
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::cargo_bin("codexify").unwrap();
        command
            .env("CODEX_HOME", &self.codex)
            .env("CODEXIFY_STATE_DIR", &self.state)
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    self.bin.display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            );
        command
    }

    fn script(&self, name: &str, body: &str) -> PathBuf {
        let path = self.bin.join(name);
        fs::write(&path, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&path, permissions).unwrap();
        path
    }
}

#[test]
fn model_selection_preserves_unknown_toml_and_reset_restores_native_state() {
    // FR-001 model/profile selection and native reset.
    let sandbox = Sandbox::new();
    let original = "# user comment\ncustom_key = \"keep\"\n\n[custom]\nenabled = true\n";
    fs::write(sandbox.codex.join("config.toml"), original).unwrap();

    sandbox
        .command()
        .args(["use", "quality"])
        .assert()
        .success();
    let selected = fs::read_to_string(sandbox.codex.join("config.toml")).unwrap();
    assert!(selected.contains("# user comment"));
    assert!(selected.contains("custom_key = \"keep\""));
    assert!(selected.contains("model = \"gpt-6.2-astra\""));
    assert!(selected.contains("model_reasoning_effort = \"xhigh\""));

    sandbox.command().arg("reset").assert().success();
    assert_eq!(
        fs::read_to_string(sandbox.codex.join("config.toml")).unwrap(),
        original
    );
    assert!(sandbox.state.join("backups").is_dir());
}

#[test]
fn effort_selection_accepts_current_codex_levels() {
    // FR-001 efforts track the levels advertised by Codex's model catalog.
    let sandbox = Sandbox::new();
    sandbox
        .command()
        .args(["use", "gpt-test", "ultra"])
        .assert()
        .success();
    let selected = fs::read_to_string(sandbox.codex.join("config.toml")).unwrap();
    assert!(selected.contains("model = \"gpt-test\""));
    assert!(selected.contains("model_reasoning_effort = \"ultra\""));

    sandbox
        .command()
        .args(["profile", "add", "deep", "gpt-6-luna", "max"])
        .assert()
        .success();
    sandbox
        .command()
        .args(["profile", "show", "deep"])
        .assert()
        .success()
        .stdout(predicates::str::contains("effort = max"));

    sandbox
        .command()
        .args(["use", "gpt-6-luna", "turbo"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("invalid effort 'turbo'"));
}

#[test]
fn profile_use_requires_an_existing_profile() {
    // FR-001 profile semantics distinguish names from raw model selectors.
    let sandbox = Sandbox::new();
    sandbox
        .command()
        .args(["profile", "use", "does-not-exist"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("unknown profile"));
    assert!(!sandbox.codex.join("config.toml").exists());
}

#[test]
fn notification_on_repairs_action_required_and_is_reversible_and_idempotent() {
    // FR-002 reliable, reversible Action Required notifications.
    let sandbox = Sandbox::new();
    let original_config = include_str!("fixtures/action-required-bug.toml");
    let original_hooks: Value =
        serde_json::from_str(include_str!("fixtures/existing-hooks.json")).unwrap();
    fs::write(sandbox.codex.join("config.toml"), original_config).unwrap();
    fs::write(
        sandbox.codex.join("hooks.json"),
        serde_json::to_vec_pretty(&original_hooks).unwrap(),
    )
    .unwrap();

    sandbox.command().args(["notify", "on"]).assert().success();
    sandbox.command().args(["notify", "on"]).assert().success();

    let config = fs::read_to_string(sandbox.codex.join("config.toml")).unwrap();
    let doc = config.parse::<toml_edit::DocumentMut>().unwrap();
    let callback = doc["notify"].as_array().unwrap();
    let binary = callback.get(0).and_then(|value| value.as_str()).unwrap();
    assert!(Path::new(binary).is_absolute());
    assert!(!doc["notify"].to_string().contains('~'));
    let events: Vec<_> = doc["tui"]["notifications"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|value| value.as_str())
        .collect();
    assert_eq!(
        events,
        ["agent-turn-complete", "custom-event", "approval-requested"]
    );
    assert_eq!(doc["tui"]["notification_method"].as_str(), Some("bel"));
    assert_eq!(
        doc["tui"]["notification_condition"].as_str(),
        Some("always")
    );

    let hooks: Value =
        serde_json::from_slice(&fs::read(sandbox.codex.join("hooks.json")).unwrap()).unwrap();
    let permission = hooks
        .pointer("/hooks/PermissionRequest")
        .unwrap()
        .as_array()
        .unwrap();
    assert_eq!(
        permission.len(),
        2,
        "second notify on must not duplicate the managed hook"
    );
    let managed = permission
        .iter()
        .flat_map(|group| group["hooks"].as_array().unwrap())
        .find(|handler| handler["statusMessage"] == "Codexify Action Required notification")
        .unwrap();
    assert_eq!(managed["async"], true);
    assert!(
        managed["command"]
            .as_str()
            .unwrap()
            .contains(" notify emit --source hook")
    );
    assert!(
        managed.get("decision").is_none(),
        "notification hooks must not decide approvals"
    );

    sandbox.command().args(["notify", "off"]).assert().success();
    assert_eq!(
        fs::read_to_string(sandbox.codex.join("config.toml")).unwrap(),
        original_config
    );
    let restored: Value =
        serde_json::from_slice(&fs::read(sandbox.codex.join("hooks.json")).unwrap()).unwrap();
    assert_eq!(restored, original_hooks);
}

#[test]
fn notification_on_preserves_all_events_when_notifications_are_true() {
    let sandbox = Sandbox::new();
    let original = "[tui]\nnotifications = true\n";
    fs::write(sandbox.codex.join("config.toml"), original).unwrap();

    sandbox.command().args(["notify", "on"]).assert().success();

    let config = fs::read_to_string(sandbox.codex.join("config.toml")).unwrap();
    let doc = config.parse::<toml_edit::DocumentMut>().unwrap();
    assert_eq!(doc["tui"]["notifications"].as_bool(), Some(true));

    sandbox.command().args(["notify", "off"]).assert().success();
    assert_eq!(
        fs::read_to_string(sandbox.codex.join("config.toml")).unwrap(),
        original
    );
}

#[test]
fn failed_notification_install_remains_recoverable_by_purge() {
    // FR-002 a cross-file failure cannot orphan the previous callback.
    let sandbox = Sandbox::new();
    let original = include_str!("fixtures/action-required-bug.toml");
    fs::write(sandbox.codex.join("config.toml"), original).unwrap();
    fs::write(sandbox.codex.join("hooks.json"), "{\"hooks\": []}\n").unwrap();
    sandbox.command().args(["notify", "on"]).assert().failure();
    assert_eq!(
        fs::read_to_string(sandbox.codex.join("config.toml")).unwrap(),
        original
    );
    assert!(!sandbox.state.join("state.json").exists());
    fs::write(sandbox.codex.join("hooks.json"), "{\"hooks\": {}}\n").unwrap();
    sandbox.command().arg("purge").assert().success();
    assert_eq!(
        fs::read_to_string(sandbox.codex.join("config.toml")).unwrap(),
        original
    );
    assert!(!sandbox.state.exists());
}

#[test]
fn doctor_rejects_relative_hook_script_paths() {
    // FR-006 global hooks must not depend on the session working directory.
    let sandbox = Sandbox::new();
    sandbox.script("codex", "exit 0");
    sandbox.script("conforme", "exit 0");
    fs::write(
        sandbox.codex.join("hooks.json"),
        r#"{
  "hooks": {
    "PostToolUse": [{
      "matcher": ".*",
      "hooks": [{
        "type": "command",
        "command": "node .agents/skills/impeccable/scripts/hook.mjs"
      }]
    }]
  }
}
"#,
    )
    .unwrap();

    sandbox
        .command()
        .arg("doctor")
        .assert()
        .failure()
        .stdout(predicates::str::contains(
            "[fail] hook command paths are portable",
        ));
}

#[test]
fn doctor_accepts_non_command_hook_handlers() {
    // FR-006 portability checks apply only to command-backed hooks.
    let sandbox = Sandbox::new();
    sandbox.script("codex", "exit 0");
    sandbox.script("conforme", "exit 0");
    fs::write(
        sandbox.codex.join("hooks.json"),
        r#"{
  "hooks": {
    "PostToolUse": [{
      "hooks": [{
        "type": "mcp_tool",
        "server": "scanner",
        "tool": "scan"
      }]
    }]
  }
}
"#,
    )
    .unwrap();

    sandbox
        .command()
        .arg("doctor")
        .assert()
        .success()
        .stdout(predicates::str::contains(
            "[ok] hook command paths are portable",
        ));
}

#[test]
fn existing_callback_runs_even_when_codexify_delivery_fails() {
    // FR-002 preserve existing desktop callbacks across backend failures.
    let sandbox = Sandbox::new();
    let marker = sandbox.temp.path().join("callback-ran");
    let callback = sandbox.script(
        "desktop-callback",
        &format!("printf '%s' \"$1\" > '{}'", marker.display()),
    );
    fs::write(
        sandbox.codex.join("config.toml"),
        format!("notify = [\"{}\"]\n", callback.display()),
    )
    .unwrap();
    sandbox.command().args(["notify", "on"]).assert().success();
    sandbox
        .command()
        .env("PATH", "/path/that/does/not/exist")
        .env_remove("TERM_PROGRAM")
        .env_remove("KITTY_WINDOW_ID")
        .args([
            "notify",
            "emit",
            "--source",
            "codex",
            r#"{"type":"agent-turn-complete","last-assistant-message":"done"}"#,
        ])
        .assert()
        .failure();
    for _ in 0..50 {
        if marker.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(marker.exists());
    assert!(
        fs::read_to_string(marker)
            .unwrap()
            .contains("agent-turn-complete")
    );
}

#[test]
fn codex_arguments_and_exit_code_are_forwarded_exactly() {
    // FR-003 exact Codex delegation.
    let sandbox = Sandbox::new();
    let output = sandbox.temp.path().join("codex-args");
    sandbox.script(
        "codex",
        &format!("printf '%s\\n' \"$@\" > '{}'\nexit 23", output.display()),
    );
    sandbox
        .command()
        .args(["exec", "--model", "gpt-test", "prompt with spaces"])
        .assert()
        .code(23);
    assert_eq!(
        fs::read_to_string(output).unwrap(),
        "exec\n--model\ngpt-test\nprompt with spaces\n"
    );
}

#[test]
fn conforme_arguments_and_exit_code_are_forwarded_exactly() {
    // FR-004 exact Conforme delegation.
    let sandbox = Sandbox::new();
    let output = sandbox.temp.path().join("conforme-args");
    sandbox.script(
        "conforme",
        &format!("printf '%s\\n' \"$@\" > '{}'\nexit 37", output.display()),
    );
    sandbox
        .command()
        .args(["sync", "--dry-run", "--only", "cursor,codex"])
        .assert()
        .code(37);
    assert_eq!(
        fs::read_to_string(output).unwrap(),
        "--dry-run\n--only\ncursor,codex\n"
    );
}

#[test]
fn caffeine_lock_wraps_the_child_and_releases_after_failure() {
    // FR-005 keep-awake child lifetime.
    let sandbox = Sandbox::new();
    let lock = sandbox.temp.path().join("awake.lock");
    let observed = sandbox.temp.path().join("observed");
    sandbox.script(
        "codex",
        &format!(
            "test -f '{}'\nprintf '%s\\n' \"$@\" > '{}'\nexit 19",
            lock.display(),
            observed.display()
        ),
    );
    if cfg!(target_os = "macos") {
        sandbox.script(
            "caffeinate",
            &format!(
                "shift\ntouch '{}'\n\"$@\" || code=$?\nrm -f '{}'\nexit ${{code:-0}}",
                lock.display(),
                lock.display()
            ),
        );
    } else {
        sandbox.script(
            "systemd-inhibit",
            &format!(
                "while [ \"${{1#--}}\" != \"$1\" ]; do shift; done\ntouch '{}'\n\"$@\" || code=$?\nrm -f '{}'\nexit ${{code:-0}}",
                lock.display(),
                lock.display()
            ),
        );
    }
    sandbox
        .command()
        .args(["--caffeine=system", "exec", "hello"])
        .assert()
        .code(19);
    assert!(!lock.exists());
    assert_eq!(fs::read_to_string(observed).unwrap(), "exec\nhello\n");
}

#[test]
fn git_backup_uses_allowlist_blocks_secrets_and_restores_in_mirror_mode() {
    // FR-006 allow-listed, secret-gated, reversible backup.
    let sandbox = Sandbox::new();
    let remote = sandbox.temp.path().join("remote.git");
    std::process::Command::new("git")
        .args(["init", "--bare", remote.to_str().unwrap()])
        .status()
        .unwrap();
    fs::write(sandbox.codex.join("config.toml"), "model = \"original\"\n").unwrap();
    fs::write(sandbox.codex.join("AGENTS.md"), "# Agents\n").unwrap();
    fs::write(sandbox.codex.join("auth.json"), "never upload").unwrap();
    fs::create_dir(sandbox.codex.join("skills")).unwrap();
    fs::write(sandbox.codex.join("skills/keep.md"), "keep").unwrap();
    fs::write(sandbox.codex.join("skills/binary.bin"), [0xff, 0x00, 0x80]).unwrap();

    sandbox
        .command()
        .args(["backup", "init", "repo", remote.to_str().unwrap()])
        .assert()
        .success();
    sandbox
        .command()
        .env("GIT_AUTHOR_NAME", "Codexify Test")
        .env("GIT_AUTHOR_EMAIL", "codexify@example.invalid")
        .env("GIT_COMMITTER_NAME", "Codexify Test")
        .env("GIT_COMMITTER_EMAIL", "codexify@example.invalid")
        .args(["backup", "push"])
        .assert()
        .success();

    fs::write(sandbox.codex.join("config.toml"), "model = \"changed\"\n").unwrap();
    fs::write(sandbox.codex.join("skills/local-only.md"), "delete me").unwrap();
    sandbox
        .command()
        .args(["backup", "pull", "--yes", "--additive"])
        .assert()
        .success();
    assert!(sandbox.codex.join("skills/local-only.md").exists());
    sandbox
        .command()
        .args(["backup", "pull", "--yes"])
        .assert()
        .success();
    assert_eq!(
        fs::read_to_string(sandbox.codex.join("config.toml")).unwrap(),
        "model = \"original\"\n"
    );
    assert!(!sandbox.codex.join("skills/local-only.md").exists());
    assert_eq!(
        fs::read(sandbox.codex.join("skills/binary.bin")).unwrap(),
        [0xff, 0x00, 0x80]
    );
    assert_eq!(
        fs::read_to_string(sandbox.codex.join("auth.json")).unwrap(),
        "never upload"
    );

    fs::write(
        sandbox.codex.join("config.toml"),
        concat!("token = \"ghp_", "abcdefghijklmnopqrstuvwxyz123456\"\n"),
    )
    .unwrap();
    sandbox
        .command()
        .args(["backup", "push"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("config.toml:1: GitHub token"))
        .stderr(predicates::str::contains("ghp_").not());
}

#[test]
fn backup_timeout_is_enforced_inside_the_backup_process() {
    // FR-006 bounded automation survives a fast parent exit.
    let sandbox = Sandbox::new();
    fs::write(sandbox.codex.join("config.toml"), "model = \"test\"\n").unwrap();
    sandbox.script("git", "sleep 10");
    sandbox
        .command()
        .args(["backup", "init", "repo", "example.invalid/repo"])
        .assert()
        .success();
    let started = std::time::Instant::now();
    sandbox
        .command()
        .args(["backup", "push", "--quiet", "--timeout", "1"])
        .timeout(std::time::Duration::from_secs(4))
        .assert()
        .failure();
    assert!(started.elapsed() < std::time::Duration::from_secs(3));
}

#[test]
fn divergent_backup_cache_fails_instead_of_restoring_stale_data() {
    // FR-006 repository conflicts fail closed.
    let sandbox = Sandbox::new();
    let remote = sandbox.temp.path().join("conflict-remote.git");
    run_git(
        sandbox.temp.path(),
        &["init", "--bare", remote.to_str().unwrap()],
    );
    fs::write(sandbox.codex.join("config.toml"), "model = \"base\"\n").unwrap();
    sandbox
        .command()
        .args(["backup", "init", "repo", remote.to_str().unwrap()])
        .assert()
        .success();
    sandbox
        .command()
        .env("GIT_AUTHOR_NAME", "Codexify Test")
        .env("GIT_AUTHOR_EMAIL", "codexify@example.invalid")
        .env("GIT_COMMITTER_NAME", "Codexify Test")
        .env("GIT_COMMITTER_EMAIL", "codexify@example.invalid")
        .args(["backup", "push"])
        .assert()
        .success();

    let cache = sandbox.state.join("backup-repo");
    fs::write(cache.join("codex/config.toml"), "model = \"stale\"\n").unwrap();
    run_git(&cache, &["add", "codex/config.toml"]);
    run_git(
        &cache,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-m",
            "stale",
        ],
    );

    let remote_work = sandbox.temp.path().join("remote-work");
    run_git(
        sandbox.temp.path(),
        &[
            "clone",
            remote.to_str().unwrap(),
            remote_work.to_str().unwrap(),
        ],
    );
    fs::write(
        remote_work.join("codex/config.toml"),
        "model = \"remote-v2\"\n",
    )
    .unwrap();
    run_git(&remote_work, &["add", "codex/config.toml"]);
    run_git(
        &remote_work,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-m",
            "remote",
        ],
    );
    run_git(&remote_work, &["push", "origin", "HEAD"]);

    fs::write(
        sandbox.codex.join("config.toml"),
        "model = \"safe-local\"\n",
    )
    .unwrap();
    sandbox
        .command()
        .args(["backup", "pull", "--yes"])
        .assert()
        .failure();
    assert_eq!(
        fs::read_to_string(sandbox.codex.join("config.toml")).unwrap(),
        "model = \"safe-local\"\n"
    );
}

fn run_git(cwd: &Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .args(args)
        .current_dir(cwd)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?} failed");
}

#[test]
fn current_presets_are_distinct_and_saved_profiles_are_not_overwritten() {
    // FR-001 Current models are defaults only, not a migration of user profiles.
    let sandbox = Sandbox::new();
    sandbox
        .command()
        .args(["profile", "list"])
        .assert()
        .success()
        .stdout(predicates::str::contains("quality\tgpt-6.2-astra\txhigh"))
        .stdout(predicates::str::contains("balanced\tgpt-6.2-sol\thigh"))
        .stdout(predicates::str::contains("fast\tgpt-6.2-sol\tmedium"));
    sandbox
        .command()
        .args(["profile", "add", "balanced", "my-model", "high"])
        .assert()
        .success();
    sandbox
        .command()
        .args(["use", "balanced"])
        .assert()
        .success();
    assert!(
        fs::read_to_string(sandbox.codex.join("config.toml"))
            .unwrap()
            .contains("model = \"my-model\"")
    );
}

#[test]
fn native_escape_and_prompt_arguments_are_forwarded_without_reinterpretation() {
    // FR-003 Native doctor collides with Codexify's own doctor; literal prompts must survive.
    let sandbox = Sandbox::new();
    let output = sandbox.temp.path().join("native-args");
    sandbox.script(
        "codex",
        &format!("printf '%s\\n' \"$@\" > '{}'\nexit 23", output.display()),
    );
    sandbox
        .command()
        .args(["codex", "doctor", "--help"])
        .assert()
        .code(23);
    assert_eq!(fs::read_to_string(&output).unwrap(), "doctor\n--help\n");
    sandbox
        .command()
        .args(["exec", "--", "--caffeine"])
        .assert()
        .code(23);
    assert_eq!(
        fs::read_to_string(&output).unwrap(),
        "exec\n--\n--caffeine\n"
    );
    sandbox
        .command()
        .args(["codex", "--caffeine"])
        .assert()
        .code(23);
    assert_eq!(fs::read_to_string(&output).unwrap(), "--caffeine\n");
}

#[test]
fn launcher_remains_usable_when_state_or_keep_awake_backend_is_unavailable() {
    // FR-003 and FR-005 optional integrations may not prevent launching Codex.
    let sandbox = Sandbox::new();
    sandbox.script("codex", "exit 23");
    fs::create_dir_all(&sandbox.state).unwrap();
    fs::write(sandbox.state.join("state.json"), "not json").unwrap();
    sandbox
        .command()
        .env("PATH", &sandbox.bin)
        .arg("exec")
        .assert()
        .code(23);
    sandbox
        .command()
        .env("PATH", &sandbox.bin)
        .args(["--caffeine", "exec"])
        .assert()
        .code(23)
        .stderr(predicates::str::contains("no supported keep-awake backend"));
}

#[test]
fn disabling_unused_integrations_does_not_touch_config() {
    // FR-001 and FR-002 disabling an unmanaged feature is a genuine no-op.
    let sandbox = Sandbox::new();
    sandbox.command().arg("reset").assert().success();
    sandbox.command().args(["notify", "off"]).assert().success();
    assert!(!sandbox.codex.join("config.toml").exists());
    let original = "# Keep this table\n[tui]\n";
    fs::write(sandbox.codex.join("config.toml"), original).unwrap();
    sandbox.command().args(["notify", "off"]).assert().success();
    assert_eq!(
        fs::read_to_string(sandbox.codex.join("config.toml")).unwrap(),
        original
    );
}

#[test]
fn managed_config_comments_survive_enable_and_restore() {
    // FR-001 and FR-002 keep comments on changed values and notification events.
    let sandbox = Sandbox::new();
    let original = "# User config\nmodel = \"original\" # model comment\n\n[tui]\nnotifications = [\n    \"custom-event\", # event comment\n] # notifications comment\n";
    let path = sandbox.codex.join("config.toml");
    fs::write(&path, original).unwrap();
    sandbox
        .command()
        .args(["use", "quality"])
        .assert()
        .success();
    sandbox.command().args(["notify", "on"]).assert().success();
    let enabled = fs::read_to_string(&path).unwrap();
    for comment in [
        "# model comment",
        "# event comment",
        "# notifications comment",
    ] {
        assert!(enabled.contains(comment));
    }
    sandbox.command().args(["notify", "off"]).assert().success();
    sandbox.command().arg("reset").assert().success();
    assert_eq!(fs::read_to_string(path).unwrap(), original);
}

#[test]
fn purge_restores_model_and_only_removes_owned_handlers() {
    // FR-001, FR-002, FR-006: ownership requires command AND status, even on purge.
    let sandbox = Sandbox::new();
    let original_config = "model = \"native-model\"\n";
    let original_hooks = serde_json::json!({"hooks": {
        "PermissionRequest": [
            {"hooks": [{"type": "command", "command": "/bin/true", "statusMessage": "Codexify Action Required notification"}]},
            {"matcher": "custom", "hooks": []}
        ],
        "Stop": [
            {"hooks": [{"type": "command", "command": "/bin/true", "statusMessage": "Codexify config backup"}]},
            {"hooks": [{"type": "command", "command": "/opt/bin/codexify backup push --quiet --timeout 5", "statusMessage": "User hook"}]}
        ]
    }});
    fs::write(sandbox.codex.join("config.toml"), original_config).unwrap();
    fs::write(
        sandbox.codex.join("hooks.json"),
        serde_json::to_vec(&original_hooks).unwrap(),
    )
    .unwrap();
    sandbox
        .command()
        .args(["use", "quality"])
        .assert()
        .success();
    sandbox.command().args(["notify", "on"]).assert().success();
    sandbox
        .command()
        .args(["backup", "init", "repo", "unused"])
        .assert()
        .success();
    sandbox
        .command()
        .args(["backup", "hooks", "on"])
        .assert()
        .success();

    // Simulate a stale backup hook whose state flag was not recorded.
    let state_path = sandbox.state.join("state.json");
    let mut state: Value = serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
    state["backup_hooks"] = false.into();
    fs::write(&state_path, serde_json::to_vec(&state).unwrap()).unwrap();
    sandbox.command().arg("purge").assert().success();
    assert_eq!(
        fs::read_to_string(sandbox.codex.join("config.toml")).unwrap(),
        original_config
    );
    let restored: Value =
        serde_json::from_slice(&fs::read(sandbox.codex.join("hooks.json")).unwrap()).unwrap();
    assert_eq!(restored, original_hooks);
    assert!(!sandbox.state.exists());
}

#[test]
fn doctor_checks_notification_script_and_inline_hooks_without_writing() {
    // FR-006 diagnostics cover both callback arguments and inline TOML hooks.
    let sandbox = Sandbox::new();
    sandbox.script("codex", "exit 0");
    sandbox.script("conforme", "exit 0");
    let original = "notify = [\"/bin/sh\", \"relative-script.sh\"]\n\n[[hooks.Stop]]\n[[hooks.Stop.hooks]]\ntype = \"command\"\ncommand = \"/bin/sh relative-hook.sh\"\n";
    let config = sandbox.codex.join("config.toml");
    fs::write(&config, original).unwrap();
    sandbox
        .command()
        .arg("doctor")
        .assert()
        .failure()
        .stdout(predicates::str::contains(
            "[fail] notification callback path is portable",
        ))
        .stdout(predicates::str::contains(
            "[fail] inline hook command paths are portable",
        ));
    assert_eq!(fs::read_to_string(config).unwrap(), original);
    assert!(!sandbox.state.exists());
}

#[test]
fn backup_exports_user_callbacks_and_confines_local_managed_hooks() {
    // FR-006 local hooks are stripped from the portable snapshot, not user hooks.
    let sandbox = Sandbox::new();
    let original_config = "notify = [\"/bin/true\"]\n[tui]\nnotifications = [\"custom-event\"]\n";
    let original_hooks = serde_json::json!({"hooks": {
        "PermissionRequest": [{"hooks": [{"type": "command", "command": "/bin/true", "statusMessage": "Codexify Action Required notification"}]}],
        "Stop": [{"hooks": [{"type": "command", "command": "/opt/bin/codexify --version", "statusMessage": "Custom user hook"}]}]
    }});
    fs::write(sandbox.codex.join("config.toml"), original_config).unwrap();
    fs::write(
        sandbox.codex.join("hooks.json"),
        serde_json::to_vec(&original_hooks).unwrap(),
    )
    .unwrap();
    sandbox.command().args(["notify", "on"]).assert().success();
    sandbox
        .command()
        .args(["backup", "init", "repo", "unused"])
        .assert()
        .success();
    sandbox
        .command()
        .args(["backup", "hooks", "on"])
        .assert()
        .success();
    let snapshot = sandbox.temp.path().join("snapshot");
    let paths = codexify::paths::Paths {
        home: sandbox.temp.path().to_path_buf(),
        codex: sandbox.codex.clone(),
        state: sandbox.state.clone(),
    };
    codexify::backup::collect_snapshot(&paths, &snapshot).unwrap();
    assert_eq!(
        fs::read_to_string(snapshot.join("config.toml")).unwrap(),
        original_config
    );
    let exported: Value =
        serde_json::from_slice(&fs::read(snapshot.join("hooks.json")).unwrap()).unwrap();
    assert_eq!(exported, original_hooks);
    assert!(
        fs::read_to_string(sandbox.codex.join("config.toml"))
            .unwrap()
            .contains("notify")
    );
}

#[test]
fn missing_remote_push_can_be_retried_without_a_new_commit() {
    // FR-006 a transport failure must not leave a forever-unpublished snapshot.
    let sandbox = Sandbox::new();
    let remote = sandbox.temp.path().join("retry.git");
    run_git(
        sandbox.temp.path(),
        &["init", "--bare", remote.to_str().unwrap()],
    );
    let real_git = codexify::command::find("git").unwrap();
    let fail = sandbox.temp.path().join("fail-push");
    fs::write(&fail, "").unwrap();
    sandbox.script(
        "git",
        &format!(
            "if [ \"$1\" = push ] && [ -f '{}' ]; then exit 1; fi\nexec '{}' \"$@\"",
            fail.display(),
            real_git.display()
        ),
    );
    fs::write(sandbox.codex.join("config.toml"), "model = \"base\"\n").unwrap();
    sandbox
        .command()
        .args(["backup", "init", "repo", remote.to_str().unwrap()])
        .assert()
        .success();
    sandbox
        .command()
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .args(["backup", "push"])
        .assert()
        .failure();
    fs::remove_file(fail).unwrap();
    sandbox
        .command()
        .args(["backup", "push", "--quiet"])
        .assert()
        .success()
        .stdout("");
    fs::write(sandbox.codex.join("config.toml"), "model = \"changed\"\n").unwrap();
    sandbox
        .command()
        .args(["backup", "pull", "--yes"])
        .assert()
        .success();
    assert_eq!(
        fs::read_to_string(sandbox.codex.join("config.toml")).unwrap(),
        "model = \"base\"\n"
    );
}

#[test]
fn gist_creation_uses_current_gh_and_round_trips_a_secret_snapshot() {
    // FR-006 gist creation, push/pull and privacy guard, isolated from GitHub.
    let sandbox = Sandbox::new();
    let response = sandbox.temp.path().join("gist-response.json");
    let request = sandbox.temp.path().join("gist-request.json");
    sandbox.script(
        "gh",
        &format!(
            r#"
if [ "$1" = gist ]; then
    test "$2" = create
    test "$3" = --desc
    test "$(basename "$5")" = codexify-manifest.json
    test "$(cat "$5")" = '{{}}'
    printf 'https://gist.github.com/test/abc123\n'
elif [ "$2" = --method ]; then
    test "$3" = PATCH
    cat > '{}'
else
    cat '{}'
fi
"#,
            request.display(),
            response.display()
        ),
    );
    let mut root = serde_json::json!({"public": false, "files": {"codexify-manifest.json": {"content": "{}"}}});
    fs::write(&response, serde_json::to_vec(&root).unwrap()).unwrap();
    fs::write(sandbox.codex.join("config.toml"), "model = \"base\"\n").unwrap();
    fs::create_dir(sandbox.codex.join("skills")).unwrap();
    fs::write(sandbox.codex.join("skills/data.bin"), [0xff, 0x00, 0x80]).unwrap();
    sandbox
        .command()
        .args(["backup", "init", "gist", "new"])
        .assert()
        .success();
    sandbox
        .command()
        .args(["backup", "pull", "--yes"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("no allow-listed files"));
    assert_eq!(
        fs::read_to_string(sandbox.codex.join("config.toml")).unwrap(),
        "model = \"base\"\n"
    );
    sandbox
        .command()
        .args(["backup", "push"])
        .assert()
        .success();
    let pushed: Value = serde_json::from_slice(&fs::read(&request).unwrap()).unwrap();
    root["files"] = pushed["files"].clone();
    fs::write(&response, serde_json::to_vec(&root).unwrap()).unwrap();
    fs::write(sandbox.codex.join("config.toml"), "model = \"changed\"\n").unwrap();
    fs::remove_file(sandbox.codex.join("skills/data.bin")).unwrap();
    sandbox
        .command()
        .args(["backup", "pull", "--yes"])
        .assert()
        .success();
    assert_eq!(
        fs::read_to_string(sandbox.codex.join("config.toml")).unwrap(),
        "model = \"base\"\n"
    );
    assert_eq!(
        fs::read(sandbox.codex.join("skills/data.bin")).unwrap(),
        [0xff, 0x00, 0x80]
    );
    root["public"] = true.into();
    fs::write(&response, serde_json::to_vec(&root).unwrap()).unwrap();
    fs::remove_file(&request).unwrap();
    sandbox
        .command()
        .args(["backup", "push"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("secret gist"));
    assert!(!request.exists());
}

#[test]
fn writes_preserve_file_permissions_and_keep_backups_private() {
    // FR-001 structured edits preserve existing permissions and private recovery copies.
    let sandbox = Sandbox::new();
    let path = sandbox.codex.join("config.toml");
    fs::write(&path, "model = \"original\"\n").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
    sandbox
        .command()
        .args(["use", "quality"])
        .assert()
        .success();
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o640
    );
    for entry in fs::read_dir(sandbox.state.join("backups")).unwrap() {
        assert_eq!(
            entry.unwrap().metadata().unwrap().permissions().mode() & 0o077,
            0
        );
    }
}

#[test]
fn backup_does_not_follow_symbolic_links() {
    // FR-006 keep the backup scope limited to regular allow-listed files.
    let sandbox = Sandbox::new();
    let shared = sandbox.temp.path().join("shared");
    fs::create_dir(&shared).unwrap();
    fs::write(shared.join("not-in-scope.md"), "outside the allow-list").unwrap();
    std::os::unix::fs::symlink(&shared, sandbox.codex.join("skills")).unwrap();
    fs::write(sandbox.codex.join("AGENTS.md"), "# In scope").unwrap();
    assert_eq!(
        codexify::backup::allowed_files(&sandbox.codex).unwrap(),
        [PathBuf::from("AGENTS.md")]
    );
}

#[test]
fn legacy_default_profiles_upgrade_automatically_without_touching_native_model() {
    // FR-001 upgrades migrate only recognized shipped presets, not custom values.
    let sandbox = Sandbox::new();
    fs::create_dir_all(&sandbox.state).unwrap();
    let profiles = sandbox.state.join("profiles.toml");
    fs::write(
        &profiles,
        r#"# Keep my profile file
[profiles.quality]
model = "gpt-6-luna" # old default
effort = "xhigh"

[profiles.balanced]
model = "gpt-5.6"
effort = "medium"

[profiles.fast]
model = "my-fast-model" # customized
effort = "low"

[profiles.custom]
model = "my-custom-model"
effort = "high"
"#,
    )
    .unwrap();
    let config = sandbox.codex.join("config.toml");
    fs::write(&config, "model = \"native\"\n").unwrap();
    sandbox
        .command()
        .args(["profile", "list"])
        .assert()
        .success()
        .stdout(predicates::str::contains("quality\tgpt-6.2-astra\txhigh"))
        .stdout(predicates::str::contains("balanced\tgpt-6.2-sol\thigh"))
        .stdout(predicates::str::contains("fast\tmy-fast-model\tlow"))
        .stdout(predicates::str::contains("custom\tmy-custom-model\thigh"));
    assert_eq!(fs::read_to_string(&config).unwrap(), "model = \"native\"\n");
    let after = fs::read_to_string(&profiles).unwrap();
    assert!(after.contains("# Keep my profile file"));
    assert!(after.contains("# old default"));
    assert!(after.contains("# customized"));
    sandbox
        .command()
        .args(["profile", "list"])
        .assert()
        .success();
    assert_eq!(
        fs::read_to_string(&profiles).unwrap(),
        after,
        "migration must be idempotent"
    );
    sandbox
        .command()
        .args(["profile", "use", "balanced"])
        .assert()
        .success();
    let active = fs::read_to_string(&config).unwrap();
    assert!(active.contains("model = \"gpt-6.2-sol\""));
    assert!(active.contains("model_reasoning_effort = \"high\""));
}

#[test]
fn builtin_profile_tracking_survives_future_releases_and_respects_user_edits() {
    // FR-001 baseline metadata makes future upgrades automatic and preserves edits.
    let sandbox = Sandbox::new();
    fs::create_dir_all(&sandbox.state).unwrap();
    let profiles = sandbox.state.join("profiles.toml");
    fs::write(
        &profiles,
        r#"[profiles]
quality = { model = "previous-quality", effort = "xhigh" }
balanced = { model = "manually-edited", effort = "low" }

[managed_defaults]
quality = { model = "previous-quality", effort = "xhigh" }
balanced = { model = "previous-balanced", effort = "medium" }
fast = { model = "previous-fast", effort = "low" }
"#,
    )
    .unwrap();
    sandbox
        .command()
        .args(["profile", "list"])
        .assert()
        .success()
        .stdout(predicates::str::contains("quality\tgpt-6.2-astra\txhigh"))
        .stdout(predicates::str::contains("balanced\tmanually-edited\tlow"))
        .stdout(predicates::str::contains("fast").not());
    let data: toml::Value = toml::from_str(&fs::read_to_string(&profiles).unwrap()).unwrap();
    assert!(data["managed_defaults"].get("quality").is_some());
    assert!(data["managed_defaults"].get("balanced").is_none());
    assert!(data["managed_defaults"].get("fast").is_none());
    // An explicit add pins a preset even if it currently matches the shipped value.
    sandbox
        .command()
        .args(["profile", "add", "quality", "gpt-6.2-astra", "xhigh"])
        .assert()
        .success();
    let data: toml::Value = toml::from_str(&fs::read_to_string(&profiles).unwrap()).unwrap();
    assert!(data["managed_defaults"].get("quality").is_none());
    sandbox
        .command()
        .args(["profile", "reset", "balanced"])
        .assert()
        .success();
    sandbox
        .command()
        .args(["profile", "reset", "fast"])
        .assert()
        .success();
    sandbox
        .command()
        .args(["profile", "list"])
        .assert()
        .success()
        .stdout(predicates::str::contains("balanced\tgpt-6.2-sol\thigh"))
        .stdout(predicates::str::contains("fast\tgpt-6.2-sol\tmedium"));
    let data: toml::Value = toml::from_str(&fs::read_to_string(&profiles).unwrap()).unwrap();
    assert!(data["managed_defaults"].get("balanced").is_some());
    assert!(data["managed_defaults"].get("fast").is_some());
    sandbox
        .command()
        .args(["profile", "remove", "fast"])
        .assert()
        .success();
    sandbox
        .command()
        .args(["profile", "list"])
        .assert()
        .success()
        .stdout(predicates::str::contains("fast").not());
    assert!(!sandbox.codex.join("config.toml").exists());
}

#[test]
fn automatic_profiles_follow_future_catalogs_without_rewriting_pinned_profiles() {
    // FR-001 catalog-backed selectors resolve future model versions and supported efforts.
    let sandbox = Sandbox::new();
    sandbox
        .command()
        .args(["profile", "list"])
        .assert()
        .success()
        .stdout(predicates::str::contains("quality\tgpt-6.2-astra\txhigh"));
    sandbox
        .command()
        .args(["profile", "add", "fixed", "my-fixed-model", "high"])
        .assert()
        .success();
    sandbox
        .command()
        .args(["profile", "add", "frontier", "auto:family:astra", "xhigh"])
        .assert()
        .success();
    sandbox
        .command()
        .args([
            "profile",
            "add",
            "native-choice",
            "auto:recommended",
            "medium",
        ])
        .assert()
        .success();
    let profiles_path = sandbox.state.join("profiles.toml");
    let before = fs::read_to_string(&profiles_path).unwrap();
    assert!(before.contains("auto:quality"));
    assert!(before.contains("auto:balanced"));
    let future = serde_json::json!({"models": [
        {"slug":"gpt-99.10-sol","visibility":"list","priority":1,"supported_reasoning_levels":[{"effort":"medium"},{"effort":"high"}]},
        {"slug":"gpt-99.10-astra","visibility":"list","priority":2,"supported_reasoning_levels":[{"effort":"medium"},{"effort":"high"}]},
        {"slug":"gpt-99.2-astra","visibility":"list","priority":7,"supported_reasoning_levels":[{"effort":"xhigh"}]},
        {"slug":"gpt-100-astra","visibility":"hide","priority":0,"supported_reasoning_levels":[{"effort":"xhigh"}]},
        {"slug":"gpt-98-sol","visibility":"list","priority":0,"upgrade":{"model":"gpt-99.10-sol"},"supported_reasoning_levels":[{"effort":"high"}]}
    ]});
    fs::write(
        sandbox.codex.join("models_cache.json"),
        serde_json::to_vec(&future).unwrap(),
    )
    .unwrap();
    sandbox
        .command()
        .args(["profile", "list"])
        .assert()
        .success()
        .stdout(predicates::str::contains("quality\tgpt-99.10-astra\thigh"))
        .stdout(predicates::str::contains("balanced\tgpt-99.10-sol\thigh"))
        .stdout(predicates::str::contains("fast\tgpt-99.10-sol\tmedium"))
        .stdout(predicates::str::contains("fixed\tmy-fixed-model\thigh"))
        .stdout(predicates::str::contains("frontier\tgpt-99.10-astra\thigh"))
        .stdout(predicates::str::contains(
            "native-choice\tgpt-99.10-sol\tmedium",
        ))
        .stdout(predicates::str::contains("gpt-100-astra").not());
    assert_eq!(fs::read_to_string(&profiles_path).unwrap(), before);
    assert!(!sandbox.codex.join("config.toml").exists());
    sandbox
        .command()
        .args(["profile", "show", "quality"])
        .assert()
        .success()
        .stdout(predicates::str::contains("selector = auto:quality"))
        .stdout(predicates::str::contains("requested_effort = xhigh"))
        .stdout(predicates::str::contains("source = Codex cache"));
    sandbox
        .command()
        .args(["use", "quality"])
        .assert()
        .success()
        .stderr(predicates::str::contains(
            "requested reasoning effort 'xhigh' unavailable",
        ));
    let config = fs::read_to_string(sandbox.codex.join("config.toml")).unwrap();
    assert!(config.contains("model = \"gpt-99.10-astra\""));
    assert!(config.contains("model_reasoning_effort = \"high\""));
}

#[test]
fn explicit_custom_catalog_and_new_model_families_are_supported() {
    // FR-001 use the configured catalog and its recommendation if the preferred family is absent.
    let sandbox = Sandbox::new();
    let catalog = serde_json::json!({"models": [
        {"slug":"vendor/general", "visibility":"list", "priority":1, "supported_reasoning_levels":[{"effort":"medium"}]},
        {"slug":"vendor/other", "visibility":"list", "priority":2, "supported_reasoning_levels":[{"effort":"high"}]},
        {"slug":"vendor/hidden", "visibility":"hide", "priority":0}
    ]});
    fs::write(
        sandbox.codex.join("custom-catalog.json"),
        serde_json::to_vec(&catalog).unwrap(),
    )
    .unwrap();
    fs::write(
        sandbox.codex.join("config.toml"),
        "model_provider = \"my-gateway\"\nmodel_catalog_json = \"custom-catalog.json\"\n",
    )
    .unwrap();
    sandbox
        .command()
        .args(["models", "list"])
        .assert()
        .success()
        .stdout(predicates::str::contains("source = configured catalog"))
        .stdout(predicates::str::contains("vendor/general"))
        .stdout(predicates::str::contains("vendor/hidden").not());
    sandbox
        .command()
        .args(["profile", "list"])
        .assert()
        .success()
        .stdout(predicates::str::contains("quality\tvendor/general\tmedium"))
        .stdout(predicates::str::contains(
            "balanced\tvendor/general\tmedium",
        ));
    sandbox.command().args(["use", "fast"]).assert().success();
    assert!(
        fs::read_to_string(sandbox.codex.join("config.toml"))
            .unwrap()
            .contains("model = \"vendor/general\"")
    );
}

#[test]
fn refreshing_uses_codex_and_saves_only_visible_model_metadata() {
    // FR-001 refresh delegates authentication and discovery to Codex, not its auth files.
    let sandbox = Sandbox::new();
    let raw = sandbox.temp.path().join("remote-catalog.json");
    let fixture = serde_json::json!({"identity":"private-metadata", "models": [
        {"slug":"vendor/model", "visibility":"list", "priority":1,
         "supported_reasoning_levels":[{"effort":"high"}], "base_instructions":"do not persist raw instructions"},
        {"slug":"hidden-model", "visibility":"hide", "priority":0}
    ]});
    fs::write(&raw, serde_json::to_vec(&fixture).unwrap()).unwrap();
    fs::write(
        sandbox.codex.join("config.toml"),
        "model_provider = \"gateway\"\n",
    )
    .unwrap();
    sandbox.script(
        "codex",
        &format!(
            "test \"$#\" = 2\ntest \"$1 $2\" = 'debug models'\ncat '{}'",
            raw.display()
        ),
    );
    sandbox
        .command()
        .args(["models", "list"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("configured provider"));
    sandbox
        .command()
        .args(["models", "refresh"])
        .assert()
        .success()
        .stdout(predicates::str::contains("vendor/model"))
        .stdout(predicates::str::contains("hidden-model").not());
    let cache = sandbox.state.join("models.json");
    let snapshot = fs::read_to_string(&cache).unwrap();
    for ignored in [
        "private-metadata",
        "base_instructions",
        "do not persist",
        "hidden-model",
    ] {
        assert!(!snapshot.contains(ignored));
    }
    sandbox
        .command()
        .args(["profile", "list"])
        .assert()
        .success()
        .stdout(predicates::str::contains("balanced\tvendor/model\thigh"));
    sandbox.script("codex", "exit 24");
    sandbox
        .command()
        .args(["models", "refresh"])
        .assert()
        .failure();
    assert_eq!(fs::read_to_string(&cache).unwrap(), snapshot);
}

#[test]
fn missing_catalog_is_safe_and_bundled_fallback_is_explicit() {
    // FR-001 no guessing model IDs when an old/offline Codex cannot provide a catalog.
    let sandbox = Sandbox::new();
    fs::remove_file(sandbox.codex.join("models_cache.json")).unwrap();
    let config = sandbox.codex.join("config.toml");
    fs::write(&config, "model = \"native\"\n").unwrap();
    sandbox.script("codex", "exit 1");
    sandbox
        .command()
        .args(["use", "quality"])
        .assert()
        .failure()
        .stderr(predicates::str::contains(
            "automatic model selection requires",
        ));
    assert_eq!(fs::read_to_string(&config).unwrap(), "model = \"native\"\n");
    assert!(!sandbox.state.join("state.json").exists());
    sandbox
        .command()
        .args(["profile", "list"])
        .assert()
        .success()
        .stdout(predicates::str::contains("quality\tauto:quality\txhigh"))
        .stderr(predicates::str::contains("unresolved"));
    let fixture = sandbox.temp.path().join("bundled.json");
    fs::write(&fixture, include_str!("fixtures/models-current.json")).unwrap();
    sandbox.script(
        "codex",
        &format!(
            "test \"$*\" = 'debug models --bundled'\ncat '{}'",
            fixture.display()
        ),
    );
    sandbox
        .command()
        .args(["use", "quality"])
        .assert()
        .success()
        .stderr(predicates::str::contains(
            "account availability is unverified",
        ));
    assert!(
        fs::read_to_string(config)
            .unwrap()
            .contains("model = \"gpt-6.2-astra\"")
    );
}

#[test]
fn catalog_discovery_does_not_block_indefinitely() {
    // FR-001 a hung Codex catalog command is bounded and leaves active settings alone.
    let sandbox = Sandbox::new();
    fs::remove_file(sandbox.codex.join("models_cache.json")).unwrap();
    sandbox.script("codex", "sleep 20");
    sandbox
        .command()
        .args(["use", "fast"])
        .timeout(std::time::Duration::from_secs(6))
        .assert()
        .failure()
        .stderr(predicates::str::contains("time or size limit"));
    assert!(!sandbox.codex.join("config.toml").exists());
}

#[test]
fn profile_run_is_one_shot_and_preserves_every_forwarded_argument() {
    // FR-003 only explicit one-shot overrides are added; the Codex config and exit code remain intact.
    let sandbox = Sandbox::new();
    let args = sandbox.temp.path().join("args");
    sandbox.script(
        "codex",
        &format!("printf '%s\\n' \"$@\" > '{}'\nexit 27", args.display()),
    );
    let config = sandbox.codex.join("config.toml");
    let original = "model = \"native\"\nmodel_reasoning_effort = \"low\"\n";
    fs::write(&config, original).unwrap();
    sandbox
        .command()
        .args([
            "profile",
            "run",
            "balanced",
            "exec",
            "a prompt with spaces",
            "--",
            "--caffeine",
        ])
        .assert()
        .code(27);
    assert_eq!(
        fs::read_to_string(args).unwrap(),
        "-c\nmodel=\"gpt-6.2-sol\"\n-c\nmodel_reasoning_effort=\"high\"\nexec\na prompt with spaces\n--\n--caffeine\n"
    );
    assert_eq!(fs::read_to_string(config).unwrap(), original);
    assert!(!sandbox.state.join("state.json").exists());
}

#[test]
fn ordinary_passthrough_never_starts_model_discovery() {
    // FR-003 normal launches remain exact, even without a catalog.
    let sandbox = Sandbox::new();
    fs::remove_file(sandbox.codex.join("models_cache.json")).unwrap();
    sandbox.script("codex", "test \"$*\" = 'exec hi'\nexit 37");
    sandbox.command().args(["exec", "hi"]).assert().code(37);
    assert!(!sandbox.state.exists());
    assert!(!sandbox.codex.join("config.toml").exists());
}

/// A bare remote and a Git configuration of its own, so that no test depends on
/// (or touches) the developer's.
fn repo_backup(sandbox: &Sandbox, git_config: &str) -> (PathBuf, PathBuf) {
    let remote = sandbox.temp.path().join("remote.git");
    run_git(
        sandbox.temp.path(),
        &["init", "--bare", remote.to_str().unwrap()],
    );
    let config = sandbox.temp.path().join("gitconfig");
    fs::write(&config, git_config).unwrap();
    sandbox
        .command()
        .args(["backup", "init", "repo", remote.to_str().unwrap()])
        .assert()
        .success();
    (remote, config)
}

const IDENTITY: &str = "[user]\n\tname = Test\n\temail = test@example.invalid\n";

fn executable(path: &Path) -> bool {
    fs::metadata(path).unwrap().permissions().mode() & 0o100 != 0
}

fn write_script(path: &Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, "#!/bin/sh\n").unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn repository_backup_is_complete() {
    // FR-006 what push reports as backed up must be there to restore.
    let sandbox = Sandbox::new();
    let (_, git_config) = repo_backup(&sandbox, &format!("{IDENTITY}[core]\n\tautocrlf = true\n"));
    let skill = sandbox.codex.join("skills/demo");
    write_script(&sandbox.codex.join("hooks/stop.sh"));
    fs::create_dir_all(skill.join("dist")).unwrap();
    fs::write(skill.join("dist/tool.js"), "built").unwrap();
    fs::write(skill.join(".gitattributes"), "* text=auto eol=lf\n").unwrap();
    fs::write(skill.join("crlf.txt"), "a\r\nb\n").unwrap();
    // A skill installed with `git clone`
    run_git(&skill, &["init", "--quiet"]);
    run_git(&skill, &["add", "crlf.txt"]);
    run_git(
        &skill,
        &[
            "-c",
            "user.name=T",
            "-c",
            "user.email=t@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "-m",
            "skill",
        ],
    );
    // Codex installs and updates these itself
    fs::create_dir_all(sandbox.codex.join("skills/.system/imagegen")).unwrap();
    fs::write(sandbox.codex.join("skills/.system/imagegen/SKILL.md"), "v1").unwrap();
    sandbox
        .command()
        .env("GIT_CONFIG_GLOBAL", &git_config)
        .args(["backup", "push"])
        .assert()
        .success();

    fs::remove_dir_all(sandbox.codex.join("hooks")).unwrap();
    fs::remove_dir_all(sandbox.codex.join("skills/demo")).unwrap();
    fs::write(sandbox.codex.join("skills/.system/imagegen/SKILL.md"), "v2").unwrap();
    sandbox
        .command()
        .env("GIT_CONFIG_GLOBAL", &git_config)
        .args(["backup", "pull", "--yes"])
        .assert()
        .success();
    assert_eq!(
        fs::read_to_string(skill.join("dist/tool.js")).unwrap(),
        "built"
    );
    assert_eq!(
        fs::read_to_string(skill.join("crlf.txt")).unwrap(),
        "a\r\nb\n"
    );
    assert!(executable(&sandbox.codex.join("hooks/stop.sh")));
    assert!(!skill.join(".git").exists());
    assert_eq!(
        fs::read_to_string(sandbox.codex.join("skills/.system/imagegen/SKILL.md")).unwrap(),
        "v2"
    );
}

/// A skill with files its own rules, or the user's global ones, keep out of git.
fn skill_with_ignored_files(sandbox: &Sandbox) -> PathBuf {
    let skill = sandbox.codex.join("skills/my tool");
    fs::create_dir_all(skill.join("dist")).unwrap();
    fs::create_dir_all(skill.join("données")).unwrap();
    for (name, content) in [
        ("SKILL.md", "the skill"),
        (".hidden", "x"),
        (".gitignore", ".env\ndist/\ndonnées/\n"),
        (
            ".env",
            concat!("DATABASE_URL=postgres://admin:", "hunter2@db/prod"),
        ),
        ("dist/tool.js", "built"),
        ("données/clients.csv", "clients"),
        ("card.secret", "pin"),
    ] {
        fs::write(skill.join(name), content).unwrap();
    }
    skill
}

const IGNORED: [&str; 4] = [".env", "dist/tool.js", "données/clients.csv", "card.secret"];

#[test]
fn ignored_files_are_named_and_neither_published_nor_restored_over() {
    // FR-006 a .env that a skill ignores was published by `git add --force`.
    let sandbox = Sandbox::new();
    let rules = sandbox.temp.path().join("global-ignore");
    fs::write(&rules, "*.secret\n").unwrap();
    let (remote, git_config) = repo_backup(
        &sandbox,
        &format!("{IDENTITY}[core]\n\texcludesFile = {}\n", rules.display()),
    );
    let skill = skill_with_ignored_files(&sandbox);
    let codexify = |args: &[&str]| {
        let mut command = sandbox.command();
        command.env("GIT_CONFIG_GLOBAL", &git_config).args(args);
        let output = command.assert().success().get_output().stdout.clone();
        String::from_utf8(output).unwrap()
    };
    let published = || {
        let output = std::process::Command::new("git")
            .args([
                "-c",
                "core.quotePath=false",
                "ls-tree",
                "-r",
                "--name-only",
                "HEAD",
            ])
            .current_dir(&remote)
            .output()
            .unwrap();
        String::from_utf8(output.stdout).unwrap()
    };
    let pushed = codexify(&["backup", "push"]);
    let files = published();
    assert!(files.contains("codex/skills/my tool/SKILL.md"), "{files}");
    assert!(files.contains("codex/skills/my tool/.hidden"), "{files}");
    for name in IGNORED {
        assert!(!files.contains(name), "{name} was published:\n{files}");
    }
    for name in [".env", "dist", "données", "card.secret"] {
        assert!(
            pushed.contains(&format!("skills/my tool/{name}")),
            "{pushed}"
        );
    }
    assert!(!pushed.contains("WARNING"), "{pushed}");

    // The automatic push is silent, and status speaks for it
    fs::create_dir_all(sandbox.codex.join("skills/other")).unwrap();
    fs::write(sandbox.codex.join("skills/other/.gitignore"), "cache.db\n").unwrap();
    fs::write(sandbox.codex.join("skills/other/cache.db"), "x").unwrap();
    assert_eq!(
        codexify(&["backup", "push", "--quiet", "--timeout", "20"]),
        ""
    );
    assert!(!published().contains("cache.db"));
    let status = codexify(&["backup", "status"]);
    assert!(status.contains("skills/other/cache.db"), "{status}");

    codexify(&["backup", "pull", "--yes"]);
    for (name, content) in IGNORED.iter().zip([
        concat!("DATABASE_URL=postgres://admin:", "hunter2@db/prod"),
        "built",
        "clients",
        "pin",
    ]) {
        assert_eq!(fs::read_to_string(skill.join(name)).unwrap(), content);
    }
}

#[test]
fn an_ignored_file_published_before_is_removed_and_reported() {
    // FR-006 deleting it from the next commit does not take it out of history.
    let sandbox = Sandbox::new();
    let (remote, git_config) = repo_backup(&sandbox, IDENTITY);
    let skill = skill_with_ignored_files(&sandbox);
    fs::write(skill.join(".gitignore"), "!.env\n").unwrap();
    fs::write(skill.join(".env"), "PIN=1234").unwrap();
    let codexify = |args: &[&str]| {
        let mut command = sandbox.command();
        command.env("GIT_CONFIG_GLOBAL", &git_config).args(args);
        let output = command.output().unwrap();
        String::from_utf8(output.stdout).unwrap()
    };
    assert!(!codexify(&["backup", "push"]).contains("WARNING"));
    fs::write(skill.join(".gitignore"), ".env\n").unwrap();
    codexify(&["backup", "push", "--quiet", "--timeout", "20"]);
    let output = std::process::Command::new("git")
        .args(["ls-tree", "-r", "--name-only", "HEAD"])
        .current_dir(&remote)
        .output()
        .unwrap();
    let files = String::from_utf8(output.stdout).unwrap();
    assert!(
        files.contains("SKILL.md") && !files.contains(".env"),
        "{files}"
    );
    assert!(skill.join(".env").exists());
    codexify(&["backup", "push"]);
    let status = codexify(&["backup", "status"]);
    assert!(
        status.contains("WARNING") && status.contains("history"),
        "{status}"
    );
    assert!(codexify(&["doctor"]).contains("history"));
    codexify(&["backup", "init", "repo", remote.to_str().unwrap()]);
    assert!(!codexify(&["backup", "status"]).contains("WARNING"));
}

#[test]
fn backup_commits_without_the_users_signing_key_hooks_or_identity() {
    // FR-006 an unattended backup cannot answer a passphrase prompt.
    let sandbox = Sandbox::new();
    let hooks = sandbox.temp.path().join("git-hooks");
    fs::create_dir(&hooks).unwrap();
    fs::write(hooks.join("pre-commit"), "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(hooks.join("pre-commit"), fs::Permissions::from_mode(0o755)).unwrap();
    let (_, git_config) = repo_backup(
        &sandbox,
        &format!(
            "[user]\n\tuseConfigOnly = true\n[commit]\n\tgpgsign = true\n[gpg]\n\tprogram = /usr/bin/false\n[core]\n\thooksPath = {}\n",
            hooks.display()
        ),
    );
    fs::write(sandbox.codex.join("AGENTS.md"), "# Agents\n").unwrap();
    sandbox
        .command()
        .env("GIT_CONFIG_GLOBAL", &git_config)
        .args(["backup", "push"])
        .assert()
        .success();
}

#[test]
fn a_backup_killed_halfway_does_not_block_the_next_ones() {
    // FR-006 the watchdog ends a bounded backup with SIGKILL, at any point.
    let sandbox = Sandbox::new();
    let (remote, git_config) = repo_backup(&sandbox, IDENTITY);
    fs::write(sandbox.codex.join("AGENTS.md"), "# One\n").unwrap();
    let push = |expected: bool| {
        let assert = sandbox
            .command()
            .env("GIT_CONFIG_GLOBAL", &git_config)
            .args(["backup", "push"])
            .assert();
        if expected {
            assert.success();
        } else {
            assert.failure();
        }
    };
    let cache = sandbox.state.join("backup-repo");
    // During the clone, before the remote was recorded
    fs::create_dir_all(cache.join(".git")).unwrap();
    push(true);
    // During `git add` and `git commit`
    for lock in ["index.lock", "HEAD.lock"] {
        fs::write(cache.join(".git").join(lock), "").unwrap();
    }
    fs::write(sandbox.codex.join("AGENTS.md"), "# Two\n").unwrap();
    push(true);
    // Between the commit and the push, while another machine pushed
    let other = sandbox.temp.path().join("other");
    run_git(
        sandbox.temp.path(),
        &["clone", remote.to_str().unwrap(), other.to_str().unwrap()],
    );
    for (work, text) in [(&cache, "# Unpushed\n"), (&other, "# Other\n")] {
        fs::write(work.join("codex/AGENTS.md"), text).unwrap();
        run_git(
            work,
            &[
                "-c",
                "user.name=T",
                "-c",
                "user.email=t@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--quiet",
                "--all",
                "-m",
                "change",
            ],
        );
    }
    run_git(&other, &["push", "--quiet", "origin", "HEAD"]);
    sandbox
        .command()
        .env("GIT_CONFIG_GLOBAL", &git_config)
        .args(["backup", "pull", "--yes"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("push before restoring"));
    fs::write(sandbox.codex.join("AGENTS.md"), "# Three\n").unwrap();
    push(true);
    run_git(&other, &["pull", "--quiet"]);
    assert_eq!(
        fs::read_to_string(other.join("codex/AGENTS.md")).unwrap(),
        "# Three\n"
    );
    assert_eq!(
        fs::metadata(&cache).unwrap().permissions().mode() & 0o077,
        0
    );
}

#[test]
fn bounded_backups_never_prompt_on_the_codex_terminal() {
    // FR-006 git asks for credentials on /dev/tty, which belongs to Codex then.
    let sandbox = Sandbox::new();
    let seen = sandbox.temp.path().join("seen");
    sandbox.script(
        "git",
        &format!(
            // Reading the ignore rules is local, and comes first
            "case \"$1 $2\" in init*|ls-files*|'config --list') exit 0;; esac\nprintf '%s %s' \"${{GIT_TERMINAL_PROMPT:-unset}}\" \"${{GIT_SSH_COMMAND:-unset}}\" > '{}'\nexit 1",
            seen.display()
        ),
    );
    fs::write(sandbox.codex.join("AGENTS.md"), "# Agents\n").unwrap();
    sandbox
        .command()
        .args([
            "backup",
            "init",
            "repo",
            "https://git.example.invalid/x.git",
        ])
        .assert()
        .success();
    for (arguments, expected) in [
        (vec!["backup", "push"], "unset unset"),
        (
            vec!["backup", "push", "--quiet", "--timeout", "5"],
            "0 ssh -o BatchMode=yes",
        ),
    ] {
        sandbox
            .command()
            .env_remove("GIT_TERMINAL_PROMPT")
            .env_remove("GIT_SSH_COMMAND")
            .args(arguments)
            .assert()
            .failure();
        assert_eq!(fs::read_to_string(&seen).unwrap(), expected);
    }
}

#[test]
fn silent_backup_failures_show_in_status_and_doctor() {
    // FR-006 automation is quiet, so its last outcome has to be visible.
    let sandbox = Sandbox::new();
    let (remote, git_config) = repo_backup(&sandbox, IDENTITY);
    for tool in ["codex", "conforme", "caffeinate", "systemd-inhibit"] {
        sandbox.script(tool, "exit 0");
    }
    fs::write(sandbox.codex.join("AGENTS.md"), "# Agents\n").unwrap();
    let run = |arguments: &[&str]| {
        sandbox
            .command()
            .env("GIT_CONFIG_GLOBAL", &git_config)
            .args(arguments)
            .assert()
    };
    run(&["backup", "status"]).stdout(predicates::str::contains("last_push = never"));
    run(&["backup", "auto", "on"]).success();
    run(&["backup", "push"]).success();
    run(&["backup", "status"])
        .stdout(predicates::str::contains("last_push = just now"))
        .stdout(predicates::str::contains("last_failure").not());
    run(&["doctor"]).success();

    fs::write(
        sandbox.codex.join("AGENTS.md"),
        concat!("token = \"ghp_", "abcdefghijklmnopqrstuvwxyz123456\"\n"),
    )
    .unwrap();
    run(&["backup", "push", "--quiet", "--timeout", "5"]).failure();
    run(&["backup", "status"])
        .stdout(predicates::str::contains("last_push = just now"))
        .stdout(predicates::str::contains("last_failure = just now"))
        .stdout(predicates::str::contains("potential secrets"));
    run(&["doctor"])
        .failure()
        .stdout(predicates::str::contains("[fail] last backup succeeded"));

    // A backup the watchdog killed could not write why
    fs::write(sandbox.codex.join("AGENTS.md"), "# Agents\n").unwrap();
    let real_git = codexify::command::find("git").unwrap();
    sandbox.script("git", "sleep 10");
    run(&["backup", "push", "--quiet", "--timeout", "1"]).failure();
    run(&["backup", "status"]).stdout(predicates::str::contains("timed out"));
    sandbox.script("git", &format!("exec '{}' \"$@\"", real_git.display()));
    run(&["backup", "push"]).success();
    run(&["backup", "status"]).stdout(predicates::str::contains("last_failure").not());
    assert!(remote.exists());
}

#[test]
fn gist_backup_keeps_executable_bits_and_leaves_ignored_files_out() {
    // FR-006 a gist has no file modes of its own.
    let sandbox = Sandbox::new();
    let store = sandbox.temp.path().join("gist.json");
    fs::write(&store, r#"{"public":false,"files":{}}"#).unwrap();
    let request = sandbox.temp.path().join("request.json");
    sandbox.script(
        "gh",
        &format!(
            "if [ \"$2\" = --method ]; then cat > '{}'; else cat '{}'; fi",
            request.display(),
            store.display()
        ),
    );
    write_script(&sandbox.codex.join("hooks/stop.sh"));
    fs::write(sandbox.codex.join("AGENTS.md"), "# Agents\n").unwrap();
    let skill = skill_with_ignored_files(&sandbox);
    for arguments in [
        &["backup", "init", "gist", "abc"][..],
        &["backup", "push"][..],
    ] {
        sandbox.command().args(arguments).assert().success();
    }
    let mut pushed: Value = serde_json::from_slice(&fs::read(&request).unwrap()).unwrap();
    let manifest = pushed["files"]["codexify-manifest.json"]["content"]
        .as_str()
        .unwrap();
    assert!(manifest.contains("skills/my tool/SKILL.md"), "{manifest}");
    assert!(!manifest.contains("/.env"), "{manifest}");
    pushed["public"] = false.into();
    fs::write(&store, serde_json::to_vec(&pushed).unwrap()).unwrap();
    fs::remove_dir_all(sandbox.codex.join("hooks")).unwrap();
    sandbox
        .command()
        .args(["backup", "pull", "--yes"])
        .assert()
        .success();
    assert!(executable(&sandbox.codex.join("hooks/stop.sh")));
    assert!(!executable(&sandbox.codex.join("AGENTS.md")));
    assert!(skill.join(".env").exists());
}

#[test]
fn notify_off_keeps_what_the_user_changed_since() {
    // FR-002 only values Codexify wrote are Codexify's to take back.
    let sandbox = Sandbox::new();
    let config = sandbox.codex.join("config.toml");
    fs::write(
        &config,
        "notify = [\"/bin/old\"]\n\n[tui]\nanimations = false\n",
    )
    .unwrap();
    sandbox.command().args(["notify", "on"]).assert().success();
    let edited = fs::read_to_string(&config)
        .unwrap()
        .lines()
        .map(|line| match line.split(" =").next() {
            Some("notify") => "notify = [\"/bin/new\"]".to_owned(),
            Some("notification_condition") => "notification_condition = \"unfocused\"".to_owned(),
            Some("notifications") => line.replace(']', ", \"mine\"]"),
            _ => line.to_owned(),
        })
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&config, edited).unwrap();

    let after = |sandbox: &Sandbox| -> toml_edit::DocumentMut {
        fs::read_to_string(sandbox.codex.join("config.toml"))
            .unwrap()
            .parse()
            .unwrap()
    };
    // Enabling again adopts the new callback instead of the one it replaced
    sandbox.command().args(["notify", "on"]).assert().success();
    sandbox.command().args(["notify", "off"]).assert().success();
    let doc = after(&sandbox);
    assert_eq!(doc["notify"][0].as_str(), Some("/bin/new"));

    sandbox.command().args(["notify", "on"]).assert().success();
    let raw = fs::read_to_string(&config).unwrap();
    let raw = raw
        .lines()
        .map(|line| match line.split(" =").next() {
            Some("notify") => "notify = [\"/bin/newer\"]".to_owned(),
            Some("notification_method") => "notification_method = \"osc9\"".to_owned(),
            Some("notifications") => {
                "notifications = [\"agent-turn-complete\", \"approval-requested\", \"mine\", \"more\"]"
                    .to_owned()
            }
            _ => line.to_owned(),
        })
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&config, raw).unwrap();
    sandbox.command().args(["notify", "off"]).assert().success();
    let doc = after(&sandbox);
    assert_eq!(doc["notify"][0].as_str(), Some("/bin/newer"));
    assert_eq!(doc["tui"]["notification_method"].as_str(), Some("osc9"));
    let events: Vec<_> = doc["tui"]["notifications"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|value| value.as_str())
        .collect();
    assert_eq!(events, ["mine", "more"]);
}

#[test]
fn a_refused_symbolic_link_leaves_no_half_enabled_state() {
    // FR-002 a refused write must not read as enabled, nor block purge.
    for name in ["config.toml", "hooks.json"] {
        let sandbox = Sandbox::new();
        let target = sandbox.temp.path().join("dotfile");
        fs::write(&target, if name == "hooks.json" { "{}" } else { "" }).unwrap();
        std::os::unix::fs::symlink(&target, sandbox.codex.join(name)).unwrap();
        for arguments in [["notify", "on"], ["use", "quality"]] {
            if name == "hooks.json" && arguments[0] == "use" {
                continue;
            }
            sandbox
                .command()
                .args(arguments)
                .assert()
                .failure()
                .stderr(predicates::str::contains("non-regular file"));
        }
        sandbox
            .command()
            .args(["notify", "status"])
            .assert()
            .success()
            .stdout(predicates::str::starts_with("off"));
        assert_eq!(
            sandbox.codex.join("config.toml").is_symlink(),
            name == "config.toml"
        );
        sandbox.command().arg("purge").assert().success();
        assert!(!sandbox.state.exists());
    }
}

#[test]
fn reset_restores_the_comment_of_a_removed_setting() {
    // FR-001 selecting a model without an effort removes the effort key.
    let sandbox = Sandbox::new();
    let config = sandbox.codex.join("config.toml");
    let original = "model = \"mine\"\n# cheap on purpose\nmodel_reasoning_effort = \"low\" # keep\n\n[tui]\nx = 1\n";
    fs::write(&config, original).unwrap();
    sandbox.command().args(["use", "other"]).assert().success();
    sandbox.command().arg("reset").assert().success();
    assert_eq!(fs::read_to_string(&config).unwrap(), original);
}

#[test]
fn purge_takes_no_argument() {
    // FR-001 `purge --help` and `purge --dry-run` deleted everything.
    let sandbox = Sandbox::new();
    sandbox
        .command()
        .args(["caffeine", "on"])
        .assert()
        .success();
    for argument in ["--help", "--dry-run"] {
        sandbox
            .command()
            .args(["purge", argument])
            .assert()
            .failure()
            .stderr(predicates::str::contains("usage: codexify purge"));
        assert!(sandbox.state.join("state.json").exists(), "{argument}");
    }
}

#[test]
fn purge_never_deletes_the_codex_home() {
    // FR-001 CODEXIFY_STATE_DIR may name the Codex home, or a folder around it.
    let sandbox = Sandbox::new();
    fs::write(sandbox.codex.join("auth.json"), "{}").unwrap();
    for state in [sandbox.codex.as_path(), sandbox.temp.path()] {
        sandbox
            .command()
            .env("CODEXIFY_STATE_DIR", state)
            .arg("purge")
            .assert()
            .failure()
            .stderr(predicates::str::contains("nothing was changed"));
        assert!(sandbox.codex.join("auth.json").exists());
    }
}
