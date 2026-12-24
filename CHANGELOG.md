## [0.5.3](https://github.com/maxgfr/codexify/compare/v0.5.2...v0.5.3) (2026-12-24)


### Bug Fixes

* **backup:** check what a killed restore had changed ([5fb2e2d](https://github.com/maxgfr/codexify/commit/5fb2e2d0ef1bd86e11818dea1251e4342db8d1ba))
* **backup:** keep the skills that an old backup has only a name for ([910d48d](https://github.com/maxgfr/codexify/commit/910d48de01dae7248de6ce705db6048918753536))
* **backup:** make only whole home paths portable ([b420778](https://github.com/maxgfr/codexify/commit/b420778ea876aaf21cbebecd6086558a03707afe))
* **backup:** restore onto the configuration as it is after the answer ([ce211c6](https://github.com/maxgfr/codexify/commit/ce211c6005092f72af5b152df7086d07540f3903))
* **backup:** save the empty files of a backup to a gist ([2439a4d](https://github.com/maxgfr/codexify/commit/2439a4d49c7ad9e26ea0c138ee9193b8c8486267))
* **notify:** keep a curly quote inside the PowerShell string ([cf4d1b1](https://github.com/maxgfr/codexify/commit/cf4d1b1655c1bb34956571566247116bc2cc100d))
* **purge:** never delete the Codex home with the state directory ([9a2a013](https://github.com/maxgfr/codexify/commit/9a2a01364d714225495116ec95775cb82ee3904c))
* **purge:** refuse an argument instead of deleting everything ([50e54dc](https://github.com/maxgfr/codexify/commit/50e54dc08d56ec200e6ca06f9400d6b876a2b259))

## [0.5.2](https://github.com/maxgfr/codexify/compare/v0.5.1...v0.5.2) (2026-12-23)


### Bug Fixes

* **backup:** ask each checkout itself, and leave its rules alone ([24cc1b0](https://github.com/maxgfr/codexify/commit/24cc1b02b0045d240a8d9d67948034c94ff9fc60))
* **backup:** ask git once for all that it excludes ([bf2082f](https://github.com/maxgfr/codexify/commit/bf2082f70dc895256bc82e547301e871a0e65ba0))
* **backup:** check only the files that Codex reads itself ([ec52de4](https://github.com/maxgfr/codexify/commit/ec52de4cbb9046c91904c4647a80af1a129c67f6))
* **backup:** finish a restore that was interrupted ([0f051f6](https://github.com/maxgfr/codexify/commit/0f051f6b648db31d1196d0ffcf89e02999c038cc))
* **backup:** finish an interrupted restore the way it began ([3dc1673](https://github.com/maxgfr/codexify/commit/3dc1673b40c5b5496f3e77b3ac4e995e6918eee4))
* **backup:** keep apart the names that look alike ([5037576](https://github.com/maxgfr/codexify/commit/503757602e28aa6c5695f55d521be6a4949c2994))
* **backup:** keep the rules that protect what a restore leaves ([9fd9582](https://github.com/maxgfr/codexify/commit/9fd9582a57c8de16a47488b44587e7fa3506f3a7))
* **backup:** leave everything that git reads its rules from ([eef48d4](https://github.com/maxgfr/codexify/commit/eef48d41dae5d54172a478e5d1dcc829c79690a7))
* **backup:** let a new configuration wait for the push that is running ([d0e9ca5](https://github.com/maxgfr/codexify/commit/d0e9ca58cea386a715422a8ad1b1387f84ff91ed))
* **backup:** look for exposed files in every version of a gist ([5a81225](https://github.com/maxgfr/codexify/commit/5a81225864c8653626746ca483810649ae343a3a))
* **backup:** lose no file where two names are one ([2e6f536](https://github.com/maxgfr/codexify/commit/2e6f536ad98d82206a3f310ca39d6bbb0397f651))
* **backup:** plan a restore with the rules as they will be ([5772155](https://github.com/maxgfr/codexify/commit/577215558738849eff15d9d227bd34999dc05ecf))
* **backup:** push again after a checkout was a submodule ([58b717c](https://github.com/maxgfr/codexify/commit/58b717cb243e9ab2558db75d50d5280fe8ab0137))
* **backup:** push only what was checked, and all of it ([8a82484](https://github.com/maxgfr/codexify/commit/8a824846098c9abf878c9d0b4c48e4042c91d698))
* **backup:** refuse a backup whose names meet, or whose hooks cannot be attached ([bc8a113](https://github.com/maxgfr/codexify/commit/bc8a11307bb55bc4e378ed7e58ec7348bc714152))
* **backup:** refuse a file named as a secret that no rule mentions ([7b66efb](https://github.com/maxgfr/codexify/commit/7b66efbb4254838879e2c5a5adfe8ed107512273))
* **backup:** report no success that did not happen ([f5039d3](https://github.com/maxgfr/codexify/commit/f5039d3549f7383e77d09307d3fd69c3f28d5f2a))
* **backup:** take only a full name as a word about a secret ([0976a19](https://github.com/maxgfr/codexify/commit/0976a193e7e7351e41f46df2aafcb1003b09d1f4))
* **backup:** take only a whole value for a placeholder ([5b8e145](https://github.com/maxgfr/codexify/commit/5b8e14538061e718cae0b39f29d0769fe1419b85))
* **backup:** tell a literal password from a placeholder ([084914d](https://github.com/maxgfr/codexify/commit/084914d2137c52694f50770fdfb11cdc1f5cb032))
* **backup:** tell a password from an expression by what is around it ([1525942](https://github.com/maxgfr/codexify/commit/15259429ad463ac7f29f377a4a3825d364df4170))
* **backup:** undo a restore that stops on any error ([bdcfa66](https://github.com/maxgfr/codexify/commit/bdcfa6618c56cef220194bcee033e8ca5d6a7cb5))
* **docs:** warn about a restore with a version before 0.5.1 ([15b5d9e](https://github.com/maxgfr/codexify/commit/15b5d9ea333479f21a6077422da40c933b5d41d7))
* keep the line of a configuration out of its parse error ([d17efb6](https://github.com/maxgfr/codexify/commit/d17efb6c83cb1280d3de55a569d36f22fc3ceb18))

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
