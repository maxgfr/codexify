## [0.5.1](https://github.com/maxgfr/codexify/compare/v0.5.0...v0.5.1) (2026-12-22)


### Bug Fixes

* **backup:** find Hugging Face tokens, and no key in a word ([7d9da87](https://github.com/maxgfr/codexify/commit/7d9da876007d25693ea7f1a44457575f42497855))
* **backup:** never publish what a .gitignore excludes ([cb151db](https://github.com/maxgfr/codexify/commit/cb151dbadf83c50d4104c970ed4f6447ee7f5401))
* **backup:** stop a push that holds a password in a URL ([db2f4a0](https://github.com/maxgfr/codexify/commit/db2f4a06bc34bd45ae112f06d7bf4a498472849b))

# [0.5.0](https://github.com/maxgfr/codexify/compare/v0.4.0...v0.5.0) (2026-12-22)


### Bug Fixes

* **deps:** update serde_json past three advisories ([cd0c119](https://github.com/maxgfr/codexify/commit/cd0c119b8ed648fedad61264c26eaa108994ecfe))
* **notify:** keep what the user changed and restore the rest exactly ([fe17af6](https://github.com/maxgfr/codexify/commit/fe17af6d063f31fd67ee98c50a614e4f777f9c43))


### Features

* **backup:** complete backups that recover and report by themselves ([9359bd1](https://github.com/maxgfr/codexify/commit/9359bd10f0729771d007e67938a42e4814d7e595))

# [0.4.0](https://github.com/maxgfr/codexify/compare/v0.3.0...v0.4.0) (2026-12-06)


### Features

* resolve automatic model profiles from the Codex catalog ([d079891](https://github.com/maxgfr/codexify/commit/d0798917e7ff52c62074a3dc0afc766a53b5cfe1))

## Unreleased

### Added

- Catalog-backed automatic model selectors resolve the quality and balanced
  families using Codex's own priority and supported reasoning levels; custom
  profiles can also follow any family or the catalog recommendation.
- `models list` and `models refresh` expose picker-visible catalog metadata
  without printing raw model instructions or authentication details.
- `profile run <name> [CODEX_ARGS...]` launches a temporary profile without
  changing global Codex settings.

### Changed

- Convert unchanged built-in presets to version-independent selectors while
  preserving pinned models, desired reasoning levels, custom profiles and
  deleted presets. No version-specific model IDs are needed for future releases.

# [0.3.0](https://github.com/maxgfr/codexify/compare/v0.2.6...v0.3.0) (2026-12-06)


### Features

* modernize Codexify and automatically refresh default profiles ([adabb4a](https://github.com/maxgfr/codexify/commit/adabb4ae1c32eb8d8b3f8b0e6aae650d45235efc))

### Detailed changes

### Added

- Explicit `codexify codex [ARGS...]` delegation for native commands including
  `codex doctor`.
- Diagnostics for notification callback arguments and inline TOML hooks.

### Changed

- Default quality uses GPT-6.2 Astra (xhigh), balanced uses GPT-6.2 Sol
  (high), and fast uses GPT-6.2 Sol (medium). Unchanged built-in presets
  automatically migrate on the next profile command while custom profiles
  are preserved. `profile reset <preset>` restores automatic management.
- Refresh locked dependencies, remove the unmaintained `chrono` dependency,
  and declare the actual Rust 1.88 minimum.
- Refresh GitHub Actions and test the minimum Rust version in CI.
- Interpret `--caffeine` only as a leading wrapper option; preserve literal
  occurrences in forwarded arguments.

### Fixed

- Preserve TOML comments, previous notification callbacks, existing file
  permissions, and unrelated hook handlers during edits and backup.
- Restore model settings on purge and detach stale owned hooks.
- Fall back to normal Codex launches when state or the keep-awake backend is
  unavailable.
- Fix secret gist creation and reject public gist uploads.
- Prevent overlapping backups, retry interrupted Git pushes, and avoid
  restoring empty, malformed, or stale snapshots.
- Keep backup transport progress off hook stdout and improve private backups,
  secret scanning, and symbolic-link handling.

## [0.2.6](https://github.com/maxgfr/codexify/compare/v0.2.5...v0.2.6) (2026-10-29)


### Bug Fixes

* use GPT-6 models for every default preset ([24ad846](https://github.com/maxgfr/codexify/commit/24ad846f54b727ec19ee262b92668e9432e1b13b))

## [0.2.5](https://github.com/maxgfr/codexify/compare/v0.2.4...v0.2.5) (2026-10-29)


### Bug Fixes

* refresh default Codex models and accept max/ultra effort ([c1f7c96](https://github.com/maxgfr/codexify/commit/c1f7c967d7008617bc2fc3f7224d84c8e068e69b))

## [0.2.4](https://github.com/maxgfr/codexify/compare/v0.2.3...v0.2.4) (2026-08-26)


### Bug Fixes

* keep native Ghostty notifications ([a178e7e](https://github.com/maxgfr/codexify/commit/a178e7ef24cc37cd458ba3b905037d772aa75b05))

## [0.2.3](https://github.com/maxgfr/codexify/compare/v0.2.2...v0.2.3) (2026-08-26)


### Bug Fixes

* diagnose broken Codex hook commands ([2d1ea94](https://github.com/maxgfr/codexify/commit/2d1ea9435aae184c23dff098b85b6908dcabe6ce))

## [0.2.2](https://github.com/maxgfr/codexify/compare/v0.2.1...v0.2.2) (2026-08-26)


### Bug Fixes

* preserve terminal application badges ([dc8a8e0](https://github.com/maxgfr/codexify/commit/dc8a8e0c7a02f0e5d8d3adfe9af3babce3991f8c))
## [0.2.1](https://github.com/maxgfr/codexify/compare/v0.2.0...v0.2.1) (2026-08-25)


### Bug Fixes

* mark Ghostty tabs for notifications ([367a17b](https://github.com/maxgfr/codexify/commit/367a17b04d234ff9c5d54aae98533433578371a8))

# [0.2.0](https://github.com/maxgfr/codexify/compare/v0.1.0...v0.2.0) (2026-08-25)


### Features

* automate releases with semantic-release ([f6b29af](https://github.com/maxgfr/codexify/commit/f6b29af2e65f5f473d497c4612b1bca27e85213b))

# Changelog

All notable changes follow [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and semantic versioning.

## [0.1.0] - 2026-08-25

### Added

- Transparent Codex launcher with exact argument and exit-code forwarding.
- Editable quality, balanced, and fast model profiles with native-config reset.
- Reliable completion and approval notifications across terminal and OS backends.
- Reversible structured edits for Codex TOML and JSON hooks.
- Persistent and one-shot keep-awake modes.
- Allow-listed private-repository and secret-gist config backup with secret scanning.
- Bounded backup automation and hook integration.
- Exact Conforme delegation, status, diagnostics, config paths, and safe purge.
- Linux/macOS CI, four-platform release artifacts, checksums, and Homebrew distribution.

[0.1.0]: https://github.com/maxgfr/codexify/releases/tag/v0.1.0
