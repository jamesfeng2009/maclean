# maclean CLI

**English** · [中文](README.zh-CN.md)

**Free & Open Source · Storage Intelligence Engine for your terminal**

maclean is a disk-cleanup and storage-intelligence CLI for developers. Every scanned item is tagged with **what happens if you delete it** (re-downloadable / recompilable / contains user data and needs confirmation), protected apps are blocked by a separate gate before deletion, caches are permanently removed, and large files go to the Trash. Written in Rust, available for macOS and Windows, and designed for scripts, CI/CD, scheduled tasks, and automation workflows.

## Product tiers

| Product | Licensing | Repository | Capabilities |
| --- | --- | --- | --- |
| **maclean CLI** (this repo) | **Free forever** · Apache-2.0 | `github.com/jamesfeng2009/maclean` | Scan / listings / classification / safe cleanup / restore / scheduled tasks / JSON output (self-contained build, no commercial service required) |
| **maclean App** (GUI) | **14-day full trial**, paid unlock after trial | `www.getmaclean.com/download` (website; private repo) | Visual cleanup / space history / growth trends / forecasting / smart policies / automation / advanced rules / local AI explanation |

- This public repo builds and distributes the **CLI** only: no GUI, no license server, no Stripe, no trial state machine. An expired trial, a downed server, or a failed payment **never affects the CLI**.
- The CLI and the App share the `maclean-core` cleanup engine, but the CLI does not inherit the commercial license gate.
- Pro commands (`history / growth / forecast / policy / automation`) are **contract placeholders** in the CLI (parsable, returning an error envelope); their implementation lives in the private Pro repo.
- Directory-level license matrix: `docs/governance/LICENSE_BOUNDARY.md`.

## Quick start

```
# Install from source
./scripts/install-cli.sh                 # install to ~/.local/bin
./scripts/install-cli.sh --system        # install to /usr/local/bin (needs sudo)

# Or Homebrew (tap is published; no `brew tap` needed first)
brew install jamesfeng2009/maclean/maclean

# Preview what would be cleaned (deletes nothing)
maclean clean --tab dev-cache --dry-run

# Confirm deletion (scripts must pass --yes explicitly)
maclean clean --tab dev-cache --yes --format jsonl

# Disk usage breakdown by category
maclean check-disk --breakdown --json
```

## Build & test

```
cargo build --workspace       # full build (3 library crates + CLI)
cargo test --workspace        # tests
cargo build --release         # release CLI binary
make package                  # CLI release artifacts (tar.gz + SHA256)
```

## Repository layout

```
maclean/
├── crates/
│   ├── maclean-types        public contract layer (domain models / envelope / error codes / features)
│   ├── maclean-core         core engine (scanner / safety / ops / scheduler)
│   └── maclean-cli          CLI contract (command parsing / envelope rendering / exit codes)
├── apps/
│   └── maclean-cli          public product (pure CLI binary, artifact name: maclean)
├── archive/                 archived contract skeletons (see archive/contract-crates-2026-11-08/README.md)
├── schemas/  examples/  tests/  docs/  scripts/
├── Cargo.toml  LICENSE  NOTICE  README.md
```

## Command overview

| Command | Capability |
| --- | --- |
| `scan [--tab <key>] [--deep]` | Scan cleanable items (read-only by default, cancellable with Ctrl+C) |
| `clean [--tab <key>] [--safe-only] [--dry-run] [--yes] [--scheduled]` | Cleanup (preview by default; goes through the same safety gates as the App) |
| `check-disk [--breakdown]` | Disk space / category breakdown overview |
| `list` | List available scan categories |
| `apps [--json]` | List installed apps (with PWA flags and protection status) |
| `uninstall <path|name> [--yes]` | Uninstall an app (app + associated data + cache; moved to Trash, restorable; preview by default) |
| `startup list \| disable <label> \| enable <label>` | macOS startup item management (reversible disable) |
| `optimize list-tasks \| run --task <id> [--yes]` | System optimization / maintenance tasks |
| `schedule [--install --days N] [--remove]` | Scheduled cleanup task management |
| `system-data` | System Data aggregate view (caches / logs / local snapshots / iOS backups / App Support) |
| `apfs list \| delete <target> [--yes]` | APFS local snapshots / simulator runtime management (the only CLI entry that truly deletes snapshots) |
| `backups [--restorable-only]` | Historical deletion list (for Trash restore) |
| `restore <id>` | Restore recoverable items by list entry |
| `log [--tail N] [--open]` | View logs |
| `dup-ignore <subcommand>` | Duplicate-file ignore rules |

<!-- E-14: the commands above cover system-data / apfs (list|delete) and dup-ignore that were missing earlier; the full command set is defined in docs/cli-contract.md. -->
These 15 public commands map one-to-one to the top-level variants in `args.rs`. Pro commands (`history / growth / forecast / policy / automation`) are contract placeholders; see Product tiers above.

## Platform status

| Platform | Status |
| --- | --- |
| macOS | Primary development platform. Build, test, and packaging (tar.gz + SHA256) run on CI. |
| Windows | Compilable and packagable to exe (CI produces artifacts), but **no real-device smoke test yet** — UAC-elevated deletion, restore points, and whether items truly land in the Recycle Bin still require manual verification. |

## Safety model

This program **deletes real user files**. The following are hard constraints; read them before changing anything:

- `app_protection.rs`: three protection tiers (Critical / RequiresOfficialUninstaller / DataProtected). Critical apps (Apple system apps, security software) cannot be deleted.
- `safety.rs` + `ops/mod.rs`: pre-deletion safety checks (symlinks / path traversal / protected directories / mount points / TOCTOU re-check), on the same layer as the App — the CLI cannot bypass them.
- Deletion tiers: caches → permanent delete; large files → Trash (recoverable).
- `clean` **previews by default and deletes nothing**: a non-interactive terminal without `--yes` refuses to run and returns an exit code. Failed items are **never reported as successes** (partial failures return a warning code and list each reason item by item).

When adding a new deletion path, ask first "could this path hit user data?", not "can this be cleaned up completely?".

## Script interface (stable contract)

- Structured output: `--format human|json|jsonl` (machine formats are always colorless and have no progress bar).
- Stable exit codes: `0` success / `1` failure / `2` argument error / `3` confirmation required / `4` user cancelled / `5` partial success / `6` serialization failure / `7` Ctrl+C.
- Full contract (fields, exit codes, compatibility rules): `docs/cli-contract.md`.

## License

Apache-2.0. The CLI is **free forever**; the GUI App offers a 14-day trial with paid unlock afterward. Licensing and purchase flow live in the private maclean-pro repo, not here. App download: `www.getmaclean.com/download`.

## Known gaps

- **Windows real-device smoke test** — UAC-elevated deletion, restore point creation/restore, and whether items truly go to the Recycle Bin. Compilation can be verified here, but not these behaviors.
- **Windows app protection** — `app_protection.rs` is implemented against macOS bundle IDs; there is no equivalent tiered protection on Windows targets yet.

## Quality gates

<!-- I-02: .github/workflows/ actually has five workflows; older text listed three. -->
Five CI workflows:

- `ci.yml` (macOS; push / PR / manual): `cargo fmt --check` → `cargo clippy --workspace --all-targets -D warnings` → `cargo test --workspace` → release build → version consistency → security (`cargo audit` / `cargo deny` / dependency review / leak scan).
- `windows-ci.yml` (Windows; push / PR / `v*` tag / manual): `cargo check --target x86_64-pc-windows-msvc --workspace --all-targets` → `cargo test --workspace` → release build with exe + smoke test → NSIS packaging → GitHub Release on tag.
- `release-macos.yml` (`v*` tag / manual): universal binary → Developer ID signing → notarization → tar.gz + SHA256 → GitHub Release / crates.io / R2 / website / Homebrew tap.
- `backfill-release.yml` (manual `workflow_dispatch` only): re-uploads already-published release artifacts per channel (R2 / website); no rebuild, no re-sign, no tag movement.
- `update-homebrew-tap.yml` (`workflow_call` from release / `release: published` / manual): backfills the `homebrew-maclean` Formula version and source tarball sha256.

<!-- H-07 / I-01: the version number's single source is the root Cargo.toml [workspace.package]. -->
The version's single source is the root `Cargo.toml` `[workspace.package] version`; every member uses `version.workspace = true`, and `scripts/bump-version.sh` bumps everything in one place. The CI `version-consistency` job verifies the root version, crate inheritance, Makefile evaluation, and the Homebrew formula tag are consistent; on tag push, `release-macos.yml` additionally checks the tag equals the root version.
