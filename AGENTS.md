# Codexify contributor instructions

## Architecture

- `src/cli.rs` owns dispatch and the intentional boundary between Codexify commands and exact Codex pass-through.
- `src/codex_config.rs`, `src/fsutil.rs`, and `src/state.rs` own reversible, atomic user-config edits.
- `src/profiles.rs` owns model/profile selection and one-shot profile launches.
- `src/models.rs` reads Codex model catalogs and resolves automatic selectors; it must never read auth files or perform discovery on ordinary launch.
- `src/notify.rs` owns terminal/OS notification delivery and the managed `PermissionRequest` hook.
- `src/caffeine.rs` and `src/launcher.rs` own child lifetime and keep-awake behavior.
- `src/backup.rs` owns the global allow-list, portability transform, secret gate, Git/gist transports, restore diff, and automation hook.
- `src/exclusions.rs` answers what the user's git excludes; push, restore, and the report of exposed files all ask it. `src/git.rs` runs Git for both.
- `src/doctor.rs` reports state without changing it.
- Project synchronization is always delegated to the installed `conforme` binary.

## Invariants

1. `codex` must remain usable without Codexify. No shell aliases, PATH edits, or dotfile injection.
2. Running Codexify with Codex arguments must preserve argument boundaries and the child's exit code.
3. The native Codex model remains untouched until `use` or `profile use` is explicit.
4. Every edit of `config.toml` or `hooks.json` is structured, backed up, same-directory atomic, and reversible.
5. Never erase unknown TOML keys, comments, notification events, or user hooks.
6. Managed callback paths are absolute and contain no `~`.
7. `PermissionRequest` notification hooks are asynchronous and never return an approval decision.
8. Codexify-owned hook handlers are identified by their command and `statusMessage`; removal must target only those handlers.
9. Backup inclusion is allow-list based. Do not replace it with a deny-list.
10. Never print secret values. A blocked backup reports only relative file, line, and finding type. Parse TOML that is the user's with `codex_config::parse`: the error of the parser repeats the line.
11. Backup automation is best-effort and bounded; it may never block Codex startup.
12. `purge` detaches integrations before deleting `~/.codexify`.
13. No required runtime script may live only on a developer machine. Callbacks are internal binary subcommands.
14. Backup Git commands only ever run through `Git` in `src/git.rs`: bytes stored as they are, none of the user's signing or hooks, no prompt when bounded. A run may be killed at any point, so the next one must recover by itself: a push starts from the remote's state, and a restore records what it needs in `state.json` before it changes a file: its mode, which the next run keeps, and the exact names of its temporary files, the only ones it may clean up. An error after that never leaves the function by itself: `apply` returns it, and `Journal::undo` puts the files back.
15. What git excludes is never published, never touched by a restore, and always named. `src/exclusions.rs` is the only place that decides it; when git cannot answer, stop. What is staged must equal the snapshot. A checkout is asked in place with its own configuration, and the answers of all repositories are added up, those of every checkout around the Codex home included. A restore never replaces or deletes a file that holds ignore rules, and never adds one that takes an exclusion back; `Before::check` asks git again afterwards, and the restore is undone if the answer or anything it is made of changed, or if git now excludes a file that was replaced or deleted. The plan asks with the rules as they will be: the new `.gitignore` files, and any new file that a link or a configuration names already (`Exclusions::awaited`). A name for secrets that no rule mentions is refused, not published.

## Changing behavior

- Add a regression test with an `FR-*` tag comment when changing an invariant or user-facing flow.
- Use `CODEX_HOME` and `CODEXIFY_STATE_DIR` in integration tests; never target the developer's real home.
- Notification protocol changes require byte-for-byte tests for every affected terminal.
- Backup changes require coverage of allow-list inclusion, excluded sensitive files, portability, secret output, mirror/additive restore, and local-hook stripping.
- Keep README command syntax, `codexify help`, examples, and changelog synchronized.

## Required gates

```sh
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-features
cargo build --release --locked
```

## Release process

Automated via semantic-release on every push to `main`:

1. Use Conventional Commits. `feat:` releases a minor version, `fix:` and `perf:` release a patch, and a `BREAKING CHANGE:` footer releases a major version. Non-release commits such as `docs:`, `test:`, and `ci:` still run the workflow but do not publish.
2. The semantic-release workflow runs every required Rust gate before analyzing commits.
3. `.version-hook.sh` updates `Cargo.toml` and `Cargo.lock`; semantic-release updates `CHANGELOG.md`, creates the release commit, `v<crate-version>` tag, and a draft GitHub release.
4. A successful semantic release calls `release.yml` synchronously. It verifies the tag/crate match, builds four binaries, writes `.sha256` files plus `checksums.txt`, attaches them, and only then publishes the release.
5. `maxgfr/homebrew-tap` checks daily for the latest release and updates the formula. After release changes, run its updater manually when immediate distribution is required.

Never edit the crate version or create a release tag manually for a normal release. `release.yml` retains a manual dispatch for rebuilding assets of an existing tag. If semantic-release fails after preparing the version or tag, run `recover-release.yml` manually with the expected `v<version>`; it reconciles the tag and draft release before rebuilding the assets.
