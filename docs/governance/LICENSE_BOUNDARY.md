# Directory License Matrix (License Boundary)

> Updated 2026-10-13: the product tiers are now **CLI free forever + App paid after a 14-day trial**.
> The public repo ships only the CLI; the GUI (egui shell + Tauri shell) has moved to the
> private maclean-pro repo seed (`maclean-production-v1.0/pro-app/`) and is no longer
> distributed as the free version.

## Public repository (Apache-2.0)

| Path | License | Commercial role | Notes |
|---|---|---|---|
| `apps/maclean-cli/` | Apache-2.0 | Public product (pure CLI binary `maclean`) | Free forever · scan / safe cleanup / restore / scheduled tasks / JSON output |
| `crates/maclean-types/` | Apache-2.0 | Public contract layer | Domain models / CLI envelope / error codes / feature flags |
| `crates/maclean-core/` | Apache-2.0 | Core engine | scanner / safety / cleanup / restore / backup / scheduler |
| `crates/maclean-storage/` | Apache-2.0 | Local persistence | JSON-first storage / migrations / repositories |
| `crates/maclean-platform/` | Apache-2.0 | Platform adapter contract | Trash / paths / registry / disks |
| `crates/maclean-cli/` | Apache-2.0 | CLI layer | Command parsing / envelope rendering / exit codes (Pro commands are contract placeholders) |
| `docs/` `scripts/` `assets/` `.github/` `homebrew/` | Apache-2.0 (docs/tooling) | Engineering assets | CLI distribution chain only |
| `LICENSE` `NOTICE` and other governance files | — | Governance | See `GOVERNANCE.md` |

## Private repository (Proprietary, outside the public repo)

| Path | License | Commercial role |
|---|---|---|
| `maclean-production-v1.0/pro-app/maclean-free/` | Proprietary (pending privatization) | App GUI (egui shell + license/updater/ui), paid after 14-day trial |
| `maclean-production-v1.0/pro-app/tauri/` | Proprietary (pending privatization) | Tauri 2 shell (Web UI + maclean-core kernel) |
| `maclean-license-client/` | Proprietary | App-side license client (activation / verification / offline grace) |
| `maclean-license-server/` | Proprietary | License server (payment webhook / issuance / device activation) |
| `crates/maclean-pro-intelligence/` | Proprietary | Pro analytics (planned in the private maclean-pro repo) |
| `crates/maclean-pro-history/` | Proprietary | Pro history |
| `crates/maclean-pro-forecast/` | Proprietary | Pro forecasting |
| `crates/maclean-pro-policy/` | Proprietary | Pro policy / premium rules |
| `crates/maclean-pro-automation/` | Proprietary | Pro automation (ScheduledAutomation) |
| `crates/maclean-pro-ai/` | Proprietary | Pro AI (AiExplanation) |
| `crates/maclean-pro-entitlement/` | Proprietary | License issuance / authoritative entitlement decisions |

## Boundary invariants

1. Public directories contain only Apache-2.0-redistributable content; private (Pro)
   directories never appear in the public repo (`maclean-license-server-v1.0/` and
   `maclean-production-v1.0/` are already excluded in `.gitignore`).
2. Commercial dependencies are **one-directional**: Pro → public. Public crates must not
   depend on private crates (enforced by a CI grep gate).
3. License private keys / signing material (keygen, secret.key, Stripe secrets) never
   enter the public repo.
4. Pro commands (history / growth / forecast / policy / automation) are contract
   placeholders in the public CLI; the implementation lives in the private Pro repo.
5. **CLI independence**: the CLI never breaks on an expired trial, a downed server, or a
   failed payment; it does not depend on the GUI, license server, or commercial SDK
   (MAC-CLI-001/004).
6. Boundary changes are decided and recorded by the owner (`GOVERNANCE.md`); adding a
   public crate requires updating this matrix.
