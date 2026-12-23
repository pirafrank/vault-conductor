# Migrating to `signature` 3.0 – analysis and plan

Status: **deferred**. The project stays on `signature = "2.2"` until a **stable** `ssh-agent-lib` `0.7.0` release is published (built on `ssh-key` 0.7).

Last reviewed: 2026-12-22.

## Background

Commit `6776b0b` (Dependabot) bumped `signature` 2.2.0 -> 3.0.0 in `Cargo.toml`. The build then failed:

```text
error[E0599]: no method named `try_sign` found for struct `PrivateKey`   (src/bitwarden/agent.rs)
note: there are multiple different versions of crate `signature` in the dependency graph
```

## Root cause

- The app uses `signature::Signer` only to call `ssh_key::PrivateKey::try_sign` (`src/bitwarden/agent.rs`).
- `ssh-key` 0.6.7 implements the **2.x** `Signer` trait. Importing the 3.0 trait gives a different trait, so the method isn't found.
- `ssh-key` 0.6 does not re-export `signature`, and has no inherent sign method that avoids the trait.
- `ssh-agent-lib` 0.6.0 is the newest **stable** release and exposes `ssh-key` 0.6 types in its API. A pre-release `ssh-agent-lib` `0.7.0-rc.0` (published 2026-12-21, MSRV `1.88`) now exists and builds on `ssh-key` `^0.7` (stable `0.7.1` is out as of 2026-12-20), `ssh-encoding` `^0.4`, and `signature` `^3`, but stable `0.7.0` has not been released yet.
- The Bitwarden SDK 3.0.0 crates already use `signature` 3.0.0 (via `ed25519-dalek` 3 / `ed25519` 3, the new RustCrypto generation). Both versions coexist in `Cargo.lock`; that is harmless.

## Current state

`Cargo.toml`: `signature = "2.2"`. Build, `just pre-commit` and `just pre-push` pass.

Since this analysis, RSA signing in `src/bitwarden/agent.rs` no longer goes through `ssh-key`: it uses `rsa` 0.10 directly (and its re-exported `signature` 3 traits), see `rsa_private_key()` / `sign_rsa()` in [`src/bitwarden/agent.rs`](../src/bitwarden/agent.rs) and [SECURITY](../SECURITY.md). The direct `signature = "2.2"` dependency is still needed for non-RSA keys, which sign through `ssh_key::PrivateKey::try_sign`.

## Security implications of staying on 2.2

- `signature` is a trait-only crate (no cryptography), so the version itself has no direct security effect. No advisory is reported against `signature` by `cargo audit` (checked 2026-12-10).
- **No urgent security exposure on `main`:** although `cargo audit` still reports two advisories tied to the `ssh-key` 0.6 stack (`ecdsa` 0.16, `p256` 0.13, `rsa` 0.9, `ed25519-dalek` 2.x), both are already mitigated in practice:
  - `RUSTSEC-2023-0071` (`rsa` 0.9.10): RSA signing runs directly on constant-time `rsa` 0.10, and the agent does not call `rsa` 0.9 at runtime (see [SECURITY](../SECURITY.md)).
  - `RUSTSEC-2026-0620` (`curve25519-dalek` 4.1.3 via `ed25519-dalek` 2.x): the affected AVX-512 backend is not enabled on stable `rustc` (pinned in `rust-toolchain.toml`) and is explicitly disabled on x86_64 builds with `--cfg=curve25519_dalek_backend="serial"` (see [SECURITY](../SECURITY.md)).
- Cost of two `signature` versions: slightly longer compile time and bigger binary.

## Why wait for stable `ssh-agent-lib` `0.7.0` instead of `0.7.0-rc.0`

Although `vault-conductor` is a binary crate (no public library API leaking pre-release types), shipping a stable release such as `vault-conductor` 0.4.0 on `ssh-agent-lib` `0.7.0-rc.0` is not worth the churn:

- **No urgent security exposure on `main`** (both advisories above are already mitigated in practice).
- **Very fresh pre-release:** `0.7.0-rc.0` was published on 2026-12-21 with no GitHub release notes yet. If upstream ships further release candidates or API/behavior tweaks before `0.7.0` final, it would force unnecessary follow-up releases.
- **Clean release hygiene:** avoids introducing a pre-release SSH-agent protocol dependency into stable releases and SBOMs when there is no active runtime bug or unmitigated vulnerability to fix.
- **MSRV bump:** `ssh-agent-lib` `0.7.0-rc.0` raises the required Rust version to `1.88` (from `1.85.0`). Waiting lets the stable integration happen cleanly once `0.7.0` lands.

## Options considered

| Option | Verdict |
| --- | --- |
| Stay on 2.2 and wait for upstream | **Chosen** |
| `ssh-key` 0.7.0 + git version of `ssh-agent-lib` | Rejected: git dependencies block publishing to crates.io, and no `ssh-agent-lib` revision built on `ssh-key` 0.7 was found |
| Replace `ssh-agent-lib` with `russh` (`russh::keys::agent::server`) | Possible: russh 0.61.x uses upstream `ssh-key` 0.7 and the new RustCrypto stack, no git dep. But it is a heavy dependency, has a different API, and requires rewriting the agent layer; behaviour parity is hard to guarantee |
| `ssh-agent` (sekey) crate | Rejected: unmaintained since 2022 |
| Sign without the trait (e.g. via `ed25519-dalek` / `rsa` directly) | Rejected for Ed25519 and other key types (re-implements signing, risks behaviour change). Done for RSA only, because `ssh-key` 0.6.7 builds RSA keys with wrong primes and cannot sign RSA at all (see [`src/bitwarden/agent.rs`](../src/bitwarden/agent.rs)) |

## Blocker

`ssh-agent-lib` has not yet published a **stable** release built on `ssh-key` 0.7 (latest stable: `0.6.0`, released 2026-05-21; latest pre-release: `0.7.0-rc.0`, released 2026-12-21; checked 2026-12-22). Upstream: <https://github.com/wiktor-k/ssh-agent-lib>.

## Trigger to resume

A published **stable** `ssh-agent-lib` `0.7.0` (or newer) release depending on `ssh-key` 0.7 (stable `ssh-key` 0.7.1 is already out). Check:

```bash
cargo info ssh-key
cargo info ssh-agent-lib
cargo search ssh-key
```

## Implementation plan (when unblocked)

1. Branch `chore/ssh-key-0.7`. Run `just pre-commit` and `just pre-push` first for a clean baseline.
2. In `Cargo.toml`:
   - `rust-version` -> `"1.88.0"` (required by `ssh-agent-lib` 0.7; verify exact MSRV of the stable release)
   - `ssh-agent-lib` -> stable `0.7.x` release
   - `ssh-key` -> `0.7` (keep features `std`, `ed25519`, `rsa`)
   - `signature` -> `"3.0"`
   - Update `[dev-dependencies]` (`ssh-key = "0.7"` with `getrandom` and `rand_core = "0.10"`)
3. `cargo update`, then confirm a single `signature` version where expected:
   `cargo tree -d | grep -A3 signature` (ideally only 3.x).
4. `cargo build` and fix API changes, mainly in `src/bitwarden/agent.rs` (`Signer`/`try_sign`, `PrivateKey`, `Signature`, `PublicCredential`, `AgentError`) and key parsing in `src/bitwarden/`. Read the `ssh-key` 0.7 and `ssh-agent-lib` 0.7 changelogs first (including `Session::extension` default behavior and `Session::unknown_message`).
   - `ssh-key` 0.7 builds RSA keys from `p` and `q` correctly and uses `rsa` 0.10, and implements `signature::Signer<Signature>` for `(&RsaKeypair, Option<HashAlg>)`. Re-run the RSA tests against `ssh-key` directly; if they pass, remove the `rsa_private_key()` / `sign_rsa()` workaround and the direct `rsa` dependency, while keeping the RSA SHA-256/512 sign flag handling (and the 2048-bit minimum check if not enforced upstream).
   - `cargo audit` should then no longer report `rsa` 0.9.10 (RUSTSEC-2023-0071) or `curve25519-dalek` 4.1.3 (RUSTSEC-2026-0620).
5. Behaviour parity checks (must not change):
   - Ed25519 and RSA keys sign requests identically; RSA signature flags (SHA-256/512) still honoured.
   - Raw SSH-agent signature format returned (not OpenSSH `SshSig`).
   - Pubkey-mismatch keys are skipped; error mapping unchanged.
   - Manual test: start the agent, `ssh-add -L`, then `ssh -T git@github.com` (or `ssh-keygen -Y sign` through the agent socket) with an Ed25519 and an RSA key.
6. Keep the unit tests in `src/bitwarden/agent.rs` that sign a payload with a generated key and verify it with the public key, for Ed25519 and RSA.
7. Validate: `just pre-commit`, `just pre-push`, `cargo audit`, `cargo deny check`.
8. Update `CHANGELOG.md` / docs, then open a PR.

## Fallback if upstream stalls

Prototype a `russh`-based agent behind the same internal interface as `src/bitwarden/agent.rs`: implement list-identities and sign-request, compare wire output against the current implementation, then switch. Re-evaluate the dependency weight first.
