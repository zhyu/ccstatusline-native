# AGENTS.md

## Purpose

This repository is a strict native fast path for a useful subset of
`ccstatusline`, not an independent status-line design. Its compatibility target
is pinned in `src/lib.rs` and is currently `ccstatusline@2.2.34`.

The central invariant is:

> Render natively only when every output-affecting configuration value is
> implemented and tested; otherwise preserve stdin, delegate to the pinned
> reference implementation, and keep diagnostics off stdout.

Never accept a setting merely because the current fixture appears unaffected.
Unknown configuration is unsupported until its semantics are understood.

## Repository map

- `src/config.rs`: configuration parsing and fast-path eligibility.
- `src/status.rs`: Claude Code status-input interpretation.
- `src/context.rs`: transcript-derived context length and model-window fallback.
- `src/widgets.rs`: widget values.
- `src/render.rs` and `src/ansi.rs`: layout, Powerline styling, width, and
  truncation.
- `src/terminal.rs`: width overrides, direct TTY probing, ancestor discovery,
  and true-headless behavior.
- `src/git.rs` and `src/effort.rs`: data providers used by widgets. Git owns
  both the branch-only fast path and the shared rich snapshot/cache.
- `src/fallback.rs`: pinned reference invocation and stdin/stdout preservation.
- `src/app.rs`: CLI dispatch, warnings, TUI delegation, and renderer selection.
- `tests/fixtures/`: checked-in nonsensitive configs, status inputs, and golden
  outputs.
- `.github/workflows/`: Ubuntu/macOS checks and release publication.

Keep generated packages, downloaded upstream sources, benchmark output, and
other reproducible artifacts out of the repository.

## Supported surface

Keep the detailed table in `README.md` synchronized with the validator and
implementation. The initial widgets are:

- `vim-mode`
- `context-bar`
- `flex-separator`
- `model`
- `thinking-effort`
- `current-working-dir`
- `git-branch`
- the exact `custom-command` intrinsic
  `ccstatusline-native --git-summary`
- `session-cost`, `cache-hit-rate`, `compaction-counter`
- `session-usage` and `weekly-usage`, payload-only (below)

Support is option-specific. A widget name being present in the list does not
make every field or metadata value valid. In particular, do not weaken checks
for generic bold/dim/merge/hide behavior, arbitrary custom commands, or unknown
fields until the corresponding rendering path is implemented.

The pin covers version 3 and version 4 configuration. ccstatusline 2.2.30
writes version 4 settings: any reference run migrates a v3 file in place
(version bump plus unified `metadata.hide` lists), and a TUI save additionally
materializes `defaultPaddingSide`, `terminalWidthCacheTtlSeconds`, and
`customCommandCacheTtlSeconds`. Both shapes are supported. The v4 audit
decisions are:

- `defaultPaddingSide` (`both`/`left`/`right`) is implemented.
- `terminalWidthCacheTtlSeconds` is accepted in range; the reference spends it
  only on a negative-only width-probe cache, which the native renderer
  replaces with a fresh probe on every invocation.
- `customCommandCacheTtlSeconds` must remain `0` when the Git-summary
  intrinsic is present, because the native intrinsic always renders fresh
  output instead of serving the reference's session cache.
- Global and per-widget `numberFormat` settings are still unsupported.
- `excludeFromAutoAlign` is accepted as a verified no-op while
  `powerline.autoAlign` is restricted to `false`.
- For `git-branch`, the only supported metadata key is the `hide` list, and
  only its `no-git` state has meaning in the reference; legacy hide flags
  (`hideNoGit`, ...) stay unsupported because the reference migrates them on
  first load.

The 2.2.34 pin bump audited 2.2.31..2.2.34 against the supported surface:

- `flexMode` and `compactThreshold` are retired upstream and ignored whatever
  their value; a known width always keeps `RESERVED_COLUMNS` (5) free, and a
  width at or below the reserve still truncates.
- `CCSTATUSLINE_CONTEXT_WINDOW_SIZE` ranks above the live window size for
  `context-bar`, and the model/fallback chain no longer needs a transcript.
  A non-ASCII override value delegates.
- Final output turns a space right after a Private Use Area icon (not a
  Powerline separator) into U+2002 instead of U+00A0.
- New options stay unsupported: per-widget `metadata.label`, `context-bar`
  `display: "line"`, `thinking-effort` `brackets`/`levelColors`/`bracketColor`,
  and `git-branch` `fishStyle`.

The usage widgets are the one deliberate divergence from the pinned oracle,
chosen by the maintainer: the native renderer never calls Anthropic's usage
API or reads credentials, so it renders `session-usage` and `weekly-usage`
from the payload's `rate_limits` only, even where the reference would fetch
(missing bucket, or a session idle for more than three minutes). A missing
bucket renders a placeholder of the same shape (empty bar, `--%`) unless
`hide` lists `no-data`. Do not add
widgets whose data comes only from that API, such as `fable-weekly-usage`,
and do not delegate to the reference merely to refresh usage data. Any
other delegation of such a configuration runs the reference, which may fetch,
so keep render-time `NeedsFallback` paths for these layouts rare.
`context-bar` is the second deliberate divergence: with a positive payload
`used_percentage` and `total_input_tokens` and no window override, it
measures against the auto-compact window recovered from that percentage
(see README) instead of the full window. Configured windows
(`src/autocompact.rs`) are only candidates checked against the payload, so
keep that module in step with Claude Code's documented precedence, not
ccstatusline's. Fixtures whose percentage implies the
full window still match the oracle byte for byte.

The native renderer is the production path; the reference fallback exists so
a new TUI layout can be previewed before it is ported. The support report,
also printed after the TUI saves an unsupported layout, flags widgets that
make ccstatusline contact an external service (`config::external_service`);
re-derive that list from the reference on every pin bump.

Differential tests for them must run the reference with a scratch `HOME`,
`CLAUDE_CONFIG_DIR`, and a failing `security` on `PATH`, so it can never use
real credentials or write to the real `~/.cache/ccstatusline`.

The Git-summary exception is deliberately narrow. `commandPath` must equal
`ccstatusline-native --git-summary`; `timeout` may be absent or `1000`, and
`preserveColors` may be absent or `false`. `maxWidth`, `rawValue`, `metadata`,
and other custom-command-specific behavior remain unsupported; an empty
metadata object is equivalent to omission. Keep the validator, README table,
fixture, and intrinsic dispatch synchronized.

## Adding a widget or option

Use this sequence for every compatibility addition:

1. Run `ccstatusline-native --support-report` and retain the reported JSON
   paths as the scope of the change.
2. Create the smallest nonsensitive version 3 config and status-input fixture
   that exercises those paths. Include terminal width, working directory, and
   relevant environment assumptions with the fixture or test.
3. Query the pinned behavior oracle. Prefer an installed reference, then:

   ```sh
   bunx -y ccstatusline@2.2.34 --config tests/fixtures/example-settings.json
   # or
   npx --yes ccstatusline@2.2.34 --config tests/fixtures/example-settings.json
   ```

   The reference persists migrated settings back to whatever file `--config`
   names (a v3 file comes back as v4), so always point it at a scratch copy.
   `scripts/compare-reference.sh` already does this; a checked-in fixture must
   never be handed to the reference directly.

   Capture raw stdout bytes. Exercise absent/null/empty values, raw and styled
   variants, wide and narrow widths, and multiple lines when those cases can
   affect the feature.
4. If outputs cannot distinguish the semantics, fetch the exact published
   package on demand into a temporary directory—for example with
   `npm pack ccstatusline@2.2.34 --pack-destination "$TMPDIR"`—and inspect the
   smallest relevant source area. Do not commit the archive or extracted code,
   and do not add ccstatusline as a submodule, subtree, or runtime source
   dependency.
5. Implement the smallest complete behavior. Add parsing/validation first so
   partially supported variants continue to fall back.
6. Add focused unit tests, checked-in golden bytes or hashes, and differential
   coverage against the oracle observations. Automated tests must not require
   network access or Bun/npm. Use `scripts/compare-reference.sh` for a manual
   raw-byte comparison before updating an oracle hash.
7. Update the supported-surface documentation and the copyable report wording
   when necessary.

If matching requires a large cross-cutting subsystem, keep the setting
unsupported and document the reason rather than shipping a plausible-looking
approximation.

For a new rich Git field, extend the shared `GitSnapshot` instead of adding a
Git or shell process per displayed value. Preserve the single porcelain-v2
query, byte-oriented `-z` parser, field order, and zero-hiding behavior unless a
new documented contract explicitly changes them. Add parser fixtures for
renames, partial staging, conflicts, detached and unborn HEAD, linked
worktrees, no upstream, and stale local tracking refs as applicable. Active
operation markers are worktree-specific and must remain uncached.

The compact Git summary is an owned helper-output contract presented through
ccstatusline's standard `custom-command` widget. Its compatibility check is
therefore the reference renderer executing the exact helper, not an attempt to
compose several upstream Git widgets. New first-class ccstatusline widgets must
still follow the normal pinned-oracle workflow above.

## Output and fallback rules

- stdout is a protocol channel. A successful render contains status-line bytes
  only; never log, warn, or add a trailing explanation there.
- Normal fallback warnings go to stderr. Interactive TUI warnings are printed
  after the delegated TUI exits.
- Buffer stdin before validation and replay exactly those bytes to fallback.
- Capture fallback stdout and publish it only when the child succeeds.
- Invoke fallback with an argument vector, not through a shell.
- Keep the package version pinned in every fallback path and in compatibility
  reports.
- Treat `--git-summary` as a terminal helper action: it consumes status JSON,
  prints one plain Git-summary line, and must never load the ccstatusline config
  or invoke fallback. Native rendering of the exact custom command calls the
  same provider in-process. These two rules prevent recursion when the
  JavaScript fallback executes the helper.
- Cache rich Git state by normalized worktree root and worktree-specific Git
  directory. Invalidate immediately when `HEAD` or the index changes, apply
  the exact helper-owned five-second TTL to state not represented by those
  files, do not cache failures, and read operation markers fresh. Until the
  helper can receive another TTL without loading config, the validator must
  reject `gitCacheTtlSeconds` values other than `5` for configurations that
  contain the intrinsic. Likewise reject `customCommandCacheTtlSeconds` values
  other than `0` there, because the reference would serve the helper's stdout
  from its session cache while the native intrinsic always renders fresh
  output.
- Never invent a missing runtime datum. Implement the pinned reference's tested
  absent-data behavior when it has one; otherwise delegate. Terminal width is a
  defined example: after every probe fails, render with no effective width,
  one-space Powerline flex separators, and no width truncation.
- Transcript-derived context supports Claude Code's canonical UTC ISO
  timestamps. Missing, unreadable, empty, and partially appended JSONL files
  follow the pinned zero/skip behavior; structurally incompatible eligible rows
  must delegate instead of producing a plausible context value.
- Unicode text that `ansi::requires_reference_width` classifies as divergent
  must delegate unless differential tests prove and implement matching width.

Terminal-width changes must preserve this order: valid `CCSTATUSLINE_WIDTH`,
valid exported `COLUMNS`, direct standard-stream or `/dev/tty` ioctl, up to
eight ancestor TTYs, then `tput`. Invalid overrides fall through. Never place a
TTY name into a shell command. Keep PTY integration coverage for piped stdin,
all-piped stdio with a TTY-owning ancestor, and a genuinely headless process.

## Verification

Before committing:

```sh
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --locked
```

For rendering changes, also compare exact output against the pinned reference.
ANSI escape sequences, non-breaking spaces, reset placement, final newlines,
Unicode display width, truncation, and line-to-line color indexes are observable
behavior. Prefer byte comparisons and hashes over visual inspection.

Do not put user transcripts, repository paths containing sensitive information,
or private configuration values in fixtures. Synthetic status JSON is enough.

## Releases

The release workflow is serialized because both nightly and tagged builds can
mutate GitHub release state. Its checks job must succeed before any archive is
built. Archives include the binary, `README.md`, `LICENSE`, and
`THIRD_PARTY_NOTICES.md`.

The Homebrew formula is built from the `nightly` release produced from `main`,
but it does not follow it automatically. The `update-ccstatusline-native`
workflow in `zhyu/homebrew-tap` owns formula generation, runs only when
dispatched by hand (scheduled runs were dropped because transient failures
sent mail, and this repository changes rarely), and verifies the public
archive against its published SHA-256 before committing. It skips, while
still reporting success, a nightly published less than two minutes earlier,
so dispatch it once the release run has finished and that window has passed,
then confirm the tap gained an `Update ccstatusline-native` commit. Keep this repository
free of cross-repository credentials; changes to artifact names or layout must
be coordinated with the tap-owned updater.
