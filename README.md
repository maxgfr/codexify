# codexify

`codexify` is a practical sidecar for the [Codex CLI](https://learn.chatgpt.com/docs/codex-cli): model profiles, reliable **Action Required** notifications, global config backup, keep-awake sessions, diagnostics, and project sync through [Conforme](https://github.com/maxgfr/conforme).

Codex remains fully usable on its own. Running `codexify` without a management command simply launches `codex` and forwards every argument and the exit code. Codexify never edits shell startup files or project dotfiles.

## Install

With Homebrew (macOS and Linux):

```sh
brew install maxgfr/tap/codexify
codexify doctor
```

Homebrew installs Conforme as a dependency. To build from source:

```sh
cargo install --locked --git https://github.com/maxgfr/codexify
```

Prebuilt release binaries are available for macOS and Linux on ARM64 and x86-64.

## Launch Codex

```sh
codexify
codexify exec "explain this repository"
codexify profile run fast
codexify --caffeine
codexify --caffeine=display exec "run the test suite"
codexify codex doctor
codexify codex --help
```

Unknown options and commands are forwarded unchanged. Only leading `--caffeine[=system|display]` options are consumed by Codexify; later arguments belong to Codex. Use `codexify codex [ARGS...]` to forward every argument literally, including native commands such as `doctor` or `help` that also exist in Codexify.

## Models and profiles

Codex's native model selection is untouched until you opt in.

```sh
codexify models list
codexify models refresh
codexify profile list
codexify profile show balanced

codexify use quality                 # persistent selection
codexify profile run balanced exec "review the changes"  # one invocation only
codexify reset                       # restore previous Codex settings

codexify profile add review auto:quality max
codexify profile add visual auto:family:terra medium
codexify profile use review
codexify profile remove review
codexify profile reset balanced      # restore automatic defaults
```

The editable presets live in `~/.codexify/profiles.toml`. They use **version-independent selectors**, resolved from the installed Codex model catalog each time a profile is shown or used:

| Preset | Selector | Preferred model family | Requested effort |
| --- | --- | --- | --- |
| `quality` | `auto:quality` | Astra | `xhigh` |
| `balanced` | `auto:balanced` | Sol | `high` |
| `fast` | `auto:balanced` | Sol | `medium` |

Codex's listed models are ordered by their catalog priority. An automatic selector prefers its family, excludes hidden and superseded entries when their replacements are available, and falls back to the highest-priority visible text model if that family is absent. The requested effort is reduced to the nearest supported lower level when necessary; if none is known, Codex's native default is used. This is a catalog-based preference, not a benchmark or a guarantee of model entitlement.

Catalog discovery reads a configured `model_catalog_json` or Codex's native local catalog first. If neither is available, the native OpenAI provider can use the catalog bundled with the installed CLI (account availability may differ). `models refresh` delegates refresh to [Codex's model discovery command](https://learn.chatgpt.com/docs/developer-commands?surface=cli#codex-debug-models), with a time limit, and saves only visible model metadata for offline use. Custom providers require their own configured or refreshed catalog. No authentication files are read by Codexify, and no model discovery runs during ordinary Codex launch. If discovery fails, choose an explicit model or refresh the catalog.

Accepted efforts are `minimal`, `low`, `medium`, `high`, `xhigh`, `max`, and `ultra`; each model supports a subset. You can pin any model with `codexify profile add NAME MODEL_ID EFFORT` or use the automatic selectors in your own profiles. `auto:recommended` always selects the highest-priority eligible model regardless of its name; `auto:family:<name>` prefers any named family (for example, `auto:family:terra`) and falls back to the catalog recommendation if unavailable. Existing unchanged built-in presets migrate from older releases; custom profiles and manually edited presets remain unchanged, and deleted presets stay deleted. Use `codexify profile reset <quality|balanced|fast>` to restore an automatic preset.

`use` and `profile use` persist the resolved model and effort; repeat them to apply the latest resolution. `profile run <name> [CODEX_ARGS...]` instead passes per-invocation config overrides, leaving `config.toml` unchanged. Profiles without an explicit resolved effort do not pass an effort override for one-shot launches. Native arguments after the profile name are forwarded unchanged. `reset` restores the exact pre-Codexify model and reasoning settings, including absence.

## Reliable notifications

```sh
codexify notify on
codexify notify status
codexify notify test
codexify notify off
```

`notify on` repairs both common causes of missing Action Required alerts:

- it merges `agent-turn-complete` and `approval-requested` into `[tui].notifications` without removing custom events;
- it sets Codex's terminal method to `bel` with condition `always`, so Ghostty marks the originating tab even when another tab is active;
- it replaces fragile commands such as `notify = ["node", "~/.codex/notify.mjs"]` with the absolute installed path to `codexify notify emit`.

It also appends an asynchronous `PermissionRequest` hook to `~/.codex/hooks.json`. The hook only displays a notification: it emits no allow/deny decision, so the normal approval prompt continues. Existing hooks and the previous `notify` callback (including Codex Desktop callbacks) are preserved; Codexify chains the callback while enabled and restores it on `notify off`. A setting you changed in the meantime is yours and stays as it is.

Codex requires changed non-managed hooks to be reviewed. After enabling notifications, open `/hooks` in Codex and trust the Codexify entry if prompted. This follows the [official hook trust flow](https://learn.chatgpt.com/docs/hooks#review-and-trust-hooks). The underlying keys are documented in the [Codex configuration reference](https://learn.chatgpt.com/docs/config-file/config-reference).

### Terminal support

- Ghostty: a standalone BEL for tab attention, OSC 777, and a native desktop
  fallback because accepting OSC 777 does not guarantee a visible banner.
- iTerm2 and WezTerm: OSC 9 notifications.
- Kitty: OSC 99 title/body notifications.
- Terminal.app and unknown macOS terminals: a BEL for application attention when available, plus Notification Center through `osascript`.
- Linux: terminal protocol when detected, otherwise a BEL when available plus `notify-send`.
- WSL: a BEL when available plus the PowerShell notification fallback.

Codexify discards payloads identified as sub-agent events to avoid notification storms. `notify off` restores the previous notification method and focus condition exactly. For Ghostty, ensure notifications and badges are allowed for Ghostty in **System Settings → Notifications**, then run `codexify notify test` from the terminal. The bell marker remains visible on an unfocused tab until that tab receives focus.

## Keep awake

```sh
codexify caffeine on           # prevent system sleep for future launches
codexify caffeine on display   # keep the display awake
codexify caffeine status
codexify caffeine off
```

On macOS, Codexify wraps the child in `caffeinate`; on Linux it uses `systemd-inhibit`. The lock exists only while the child process is alive and is released on success, error, or signal-driven termination. If no backend exists, Codex still launches and Codexify prints a warning.

## Global backup

Backups use a strict allow-list: `AGENTS.md`, `config.toml`, `*.config.toml`, `hooks.json`, and files under `hooks/`, `rules/`, and `skills/`. Left out of those folders: the skills Codex installs itself (`skills/.system`), `node_modules`, and the `.git` of a skill that is a checkout; a restore does not touch them either. Executable scripts stay executable.

What git excludes stays on this machine, so a `.env`, a data folder, or a virtualenv is never published, and a restore neither deletes nor replaces it. All the rules that apply to a file count:

- a `.gitignore` in the Codex home or in a skill, and your global rules;
- `.git/info/exclude` and `core.excludesFile` of a skill that is a checkout;
- when the Codex home is in a checkout, or linked into one such as your dotfiles, the rules of that one and of every other around it. If one ignores the Codex home as a whole, that rule is set aside, since you asked for a backup, and its other rules still apply.

A checkout is asked with its own settings, such as `core.ignoreCase`. A `.gitignore` that is a symbolic link, which git disregards, can exclude more files but takes nothing back.

`codexify backup push` lists what it left out, and `codexify backup status` shows it after an automatic push. The cost: an ignored `dist/` does not reach your other machines. To back one up, un-ignore it in the `.gitignore` next to it (`!dist/`). Git gives the answer, for a gist too: when it is missing or fails, push and pull stop and say what to do. A push also stops, and names the files, when git would leave out of the repository something that is not ignored here.

A file whose name says that it holds secrets needs a word from you: `.env`, `.env.*`, `*.env` and `.envrc` (not with `example`, `sample` or `template` in the name), `*.pem`, `*.key`, `*.p12`, `*.pfx`, `*.ppk`, `*.jks`, `*.keystore`, `*.kdbx`, `id_rsa`, `id_ed25519` and the like, `.netrc`, `.pgpass`, `.htpasswd` and `.git-credentials`. When no ignore rule mentions it, the push is refused and names it. Add it to a `.gitignore` to keep it here, or take it back by its name in the `.gitignore` next to it (`!.env`, `!server.key`) to publish it; a name with a wildcard, such as `!*.local`, is not enough. A certificate or a public key in PEM form passes. Restoring an older backup that has such a file is not affected.

If an earlier version published an ignored file, the next push removes it from the current version and `status` and `doctor` say so, even when the file is gone from this machine. It looks through the whole history of a repository, and through the earlier versions of a gist: up to 100 of them in one `codexify backup push`, and none in an automatic push, which has no time for it. The output says when some are left to check. The history of the repository or gist still has it: change every secret in it, and to erase it delete that remote and run `codexify backup init` with a new one.

> **Do not run `codexify backup pull` with a version older than 0.5.2 on a backup that a newer one pushed.** Those versions do not know about ignore rules: their restore deletes every ignored file that the backup does not hold, such as a skill's `.env`. Upgrade each machine first, or pull with `--additive`, which deletes nothing.

They never include `auth.json`, sessions, history, logs, memories, goals, SQLite databases, caches, Browser/Computer Use data, plugin downloads, or any other unlisted file.

Symbolic links are not followed during backup. Restores refuse to replace or traverse them, and an empty snapshot cannot erase an existing configuration.

### Private repository

Create a private empty repository, then configure its Git URL:

```sh
gh repo create my-codex-config --private
codexify backup init repo git@github.com:YOUR_USER/my-codex-config.git
codexify backup push
codexify backup status
```

### Secret gist

Create a secret gist directly (or pass an existing gist ID):

```sh
codexify backup init gist new
# or: codexify backup init gist GIST_ID
codexify backup push
```

Gist files are flattened with a manifest so directories round-trip. A gist takes no empty file: their names are kept in a list, which version 0.5.2 and older do not read. Repository and gist data replace the local allow-list by default. Use additive mode to retain local allow-listed files absent remotely:

```sh
codexify backup pull             # show diff, ask, mirror restore
codexify backup pull --additive  # show diff, ask, additive restore
codexify backup import --yes     # non-interactive restore
```

A restore neither replaces nor deletes a file that tells git what to ignore here: a `.gitignore`, the file it links to, the one that `core.excludesFile` names, or a configuration that git reads, even for a checkout that is still empty. It lists those that differ from the backup; to take one from there, delete it here first. It adds a new `.gitignore` unless that one would expose a file that git ignores here. Once the files are there, it asks git again, and puts everything back if something would no longer be ignored, or if it changed a file that the new rules ignore. It does the same when it cannot go on, as with a full disk or a file that cannot be written. Whatever else it replaces or deletes is copied to `~/.codexify/backups` first. If a restore is interrupted, run `codexify backup pull` again: it finishes the work the way it began, so an additive restore still deletes nothing, turns your notifications and hooks back on, and gives back a file that it had changed when the new rules ignore it. Until then nothing is pushed, as the configuration is a mix of two; `status` and `doctor` tell you.

Before push, absolute home paths become the escaped portable `$CODEXIFY_HOME$` token and local Codexify callbacks are removed. Previous user notification settings and unrelated hooks are retained. Literal token text and binary assets round-trip safely; paths are expanded and callbacks reattached after restore. A secret scan blocks push and prints only file, line, and finding type—never the matched value. It is a heuristic, so always review what you back up. Two names that are one file where they are written, such as `File` and `file` on macOS, stop a push before anything is sent, and a restore puts back what it changed. The `config.toml`, `*.config.toml` and `hooks.json` at the top must be valid, for a push as for a restore; files with those names in a skill are copied as they are. Public gists are rejected; a secret gist is unlisted, not encrypted. Prefer a private repository for confidential configuration.

Automation is explicit and bounded:

```sh
codexify backup auto on     # best-effort 2-second launch-time push
codexify backup hooks on    # async Stop hook, 5-second timeout
codexify backup hooks off
codexify backup auto off
codexify backup off
```

Backup failures never prevent Codex from launching. They are silent at that moment, so `codexify backup status` shows the last successful push and the last failure with its reason, and `codexify doctor` fails while the latest one failed. Git runs without your commit signing, hooks, or line-ending conversion, and an automatic push never prompts for credentials. Concurrent push/pull operations are serialized on macOS and Linux; an overlapping operation fails promptly instead of altering the shared Git cache. A failed Git push can be retried: each one starts from what the remote holds, and never sends a commit that an earlier attempt could not.

## Project sync with Conforme

Codexify deliberately does not own project configuration. It forwards arguments and exit status to Conforme:

```sh
codexify sync
codexify sync --dry-run
codexify sync --from claude --only cursor,codex
```

See [Conforme's documentation](https://github.com/maxgfr/conforme) for supported agents and project formats.

## Diagnostics and state

```sh
codexify status
codexify doctor
codexify config
codexify --version
```

`doctor` also checks notification callback arguments, `hooks.json` and inline
TOML hooks. It flags missing executables and interpreter script paths that are
relative to the session working directory. For Codex's native diagnostics, use
`codexify codex doctor`.

Codexify owns only `~/.codexify`. Every write to `~/.codex/config.toml` or `~/.codex/hooks.json` is parsed structurally, backed up under `~/.codexify/backups`, written through a same-directory temporary file, synced, and atomically renamed. Comments, ordering, existing file permissions, unknown TOML keys, and non-Codexify hooks are preserved. Direct writes refuse to replace symbolic links.

## Uninstall and restore

Detach managed configuration before uninstalling:

```sh
codexify notify off
codexify backup off
codexify reset
codexify purge
brew uninstall codexify
```

`purge` restores captured model and notification settings, detaches notification and backup hooks, then deletes `~/.codexify`. Historical `.bak` files inside that directory are removed and cannot be recovered afterward. `codex`, its authentication, sessions, history, and all unrelated configuration remain untouched.

If a write was interrupted or manual recovery is needed, inspect `~/.codexify/backups/` and copy the desired timestamped file back to `~/.codex/`.

## Development

Rust 1.88 or newer is required.

```sh
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-features
cargo build --release --locked
```

Releases are automated with semantic-release on pushes to `main`. Conventional commits determine the version: `feat:` creates a minor release, `fix:` or `perf:` creates a patch, and a `BREAKING CHANGE:` footer creates a major release. Documentation, test, CI, refactor, and chore commits normally run the workflow without publishing. A release updates the crate version and changelog, creates the GitHub tag and a draft release, then builds all four platform binaries and publishes the release only after every artifact is attached. If a run fails after preparing a version or tag, use the manual **Recover Release** workflow with that `v<version>` tag.

See [CONTRIBUTING.md](CONTRIBUTING.md) and [AGENTS.md](AGENTS.md). Codexify is MIT licensed.
