# Migrating to `signature` 3.0 – analysis and plan

Status: **deferred**. The project stays on `signature = "2.2"` until `ssh-agent-lib` supports `ssh-key` 0.7.

Last reviewed: 2026-12-10.

## Background

Commit `6776b0b` (Dependabot) bumped `signature` 2.2.0 -> 3.0.0 in `Cargo.toml`. The build then failed:

```
error[E0599]: no method named `try_sign` found for struct `PrivateKey`   (src/bitwarden/agent.rs)
note: there are multiple different versions of crate `signature` in the dependency graph
```

## Root cause

- The app uses `signature::Signer` only to call `ssh_key::PrivateKey::try_sign` (`src/bitwarden/agent.rs`).
- `ssh-key` 0.6.7 implements the **2.x** `Signer` trait. Importing the 3.0 trait gives a different trait, so the method isn't found.
- `ssh-key` 0.6 does not re-export `signature`, and has no inherent sign method that avoids the trait.
- `ssh-agent-lib` 0.6.0 is the newest release and exposes `ssh-key` 0.6 types in its API. `ssh-key` itself now has a stable 0.7.0 (built on `signature` 3 and `rsa` 0.10), but the agent library does not use it yet.
- The Bitwarden SDK 3.0.0 crates already use `signature` 3.0.0 (via `ed25519-dalek` 3 / `ed25519` 3, the new RustCrypto generation). Both versions coexist in `Cargo.lock`; that is harmless.

## Current state

`Cargo.toml`: `signature = "2.2"`. Build, `just pre-commit` and `just pre-push` pass.

Since this analysis, RSA signing in `src/bitwarden/agent.rs` no longer goes through `ssh-key`: it uses `rsa` 0.10 directly (and its re-exported `signature` 3 traits), see [RSA_SIGNING_FIX](RSA_SIGNING_FIX.md). The direct `signature = "2.2"` dependency is still needed for non-RSA keys, which sign through `ssh_key::PrivateKey::try_sign`.

## Security implications of staying on 2.2

- `signature` is a trait-only crate (no cryptography), so the version itself has no direct security effect. No advisory is reported against `signature` by `cargo audit` (checked 2026-12-10).
- Real exposure: the `ssh-key` 0.6 stack (`ecdsa` 0.16, `p256` 0.13, `rsa` 0.9, `ed25519-dalek` 2.x) receives fixes more slowly now that the ecosystem moves to the new generation. Two advisories are currently tied to it: RUSTSEC-2023-0071 (`rsa` 0.9, mitigated in the agent, see [SECURITY](../SECURITY.md)) and RUSTSEC-2026-0620 (`curve25519-dalek` 4.1.3 via `ed25519-dalek` 2.x).
- Cost of two `signature` versions: slightly longer compile time and bigger binary.

## Options considered

| Option | Verdict |
|---|---|
| Stay on 2.2 and wait for upstream | **Chosen** |
| `ssh-key` 0.7.0 + git version of `ssh-agent-lib` | Rejected: git dependencies block publishing to crates.io, and no `ssh-agent-lib` revision built on `ssh-key` 0.7 was found |
| Replace `ssh-agent-lib` with `russh` (`russh::keys::agent::server`) | Possible: russh 0.61.x uses upstream `ssh-key` 0.7 and the new RustCrypto stack, no git dep. But it is a heavy dependency, has a different API, and requires rewriting the agent layer; behaviour parity is hard to guarantee |
| `ssh-agent` (sekey) crate | Rejected: unmaintained since 2022 |
| Sign without the trait (e.g. via `ed25519-dalek` / `rsa` directly) | Rejected for Ed25519 and other key types (re-implements signing, risks behaviour change). Done for RSA only, because `ssh-key` 0.6.7 cannot sign RSA at all, see [RSA_SIGNING_FIX](RSA_SIGNING_FIX.md) |

## Blocker

`ssh-agent-lib` has not released a version built on `ssh-key` 0.7 (latest: 0.6.0, released 2026-05-21; checked 2026-12-10). Upstream: <https://github.com/wiktor-k/ssh-agent-lib>. No issue/PR for `ssh-key` 0.7 was found; consider opening one.

## Trigger to resume

A published `ssh-agent-lib` release depending on `ssh-key` 0.7 (stable `ssh-key` 0.7.0 is already out). Check:

```bash
cargo info ssh-key
cargo info ssh-agent-lib
cargo search ssh-key
```

## Implementation plan (when unblocked)

1. Branch `chore/ssh-key-0.7`. Run `just pre-commit` and `just pre-push` first for a clean baseline.
2. In `Cargo.toml`:
   - `ssh-agent-lib` -> new release
   - `ssh-key` -> 0.7 (keep features `std`, `ed25519`, `rsa`)
   - `signature` -> `"3.0"`
3. `cargo update`, then confirm a single `signature` version where expected:
   `cargo tree -d | grep -A3 signature` (ideally only 3.x).
4. `cargo build` and fix API changes, mainly in `src/bitwarden/agent.rs` (`Signer`/`try_sign`, `PrivateKey`, `Signature`, `PublicCredential`, `AgentError`) and key parsing in `src/bitwarden/`. Read the `ssh-key` 0.7 and `ssh-agent-lib` changelogs first.
   - `ssh-key` 0.7.0 builds RSA keys from `p` and `q` correctly and uses `rsa` 0.10. Re-run the RSA tests against `ssh_key::PrivateKey::try_sign`; if they pass, remove the `rsa_private_key()` / `sign_rsa()` workaround and the direct `rsa` dependency, but keep honouring the RSA SHA-256/512 sign flags.
   - `cargo audit` should then no longer report `rsa` 0.9.10 (RUSTSEC-2023-0071).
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
