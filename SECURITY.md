# Security Policy

Vault Conductor is an SSH agent that retrieves SSH keys from Bitwarden Secrets
Manager and serves them to local SSH clients over a Unix domain socket. We take
the protection of access tokens, private keys, and the agent interface
seriously.

## Supported Versions

Security fixes are currently provided for the latest released `0.x` version of
Vault Conductor. Users should upgrade to the latest stable release whenever
possible. Older releases may not receive security updates.

We aim to minimize breaking changes and configuration changes, but a security
fix may require them when necessary to protect users.

## Reporting a Vulnerability

**Please do not open a public GitHub issue, discussion, or pull request for a
security vulnerability.** Do not include access tokens, private keys, or other
secrets in a report.

The preferred reporting channel is GitHub's private vulnerability reporting:

**[Report a vulnerability privately](https://github.com/pirafrank/vault-conductor/security/advisories/new)**

If private vulnerability reporting is unavailable, contact the maintainer
through the [repository owner's GitHub profile](https://github.com/pirafrank)
and request a private security contact. Please do not disclose sensitive
details until a private channel has been established.

Please include, where possible:

- A concise description of the vulnerability and its potential impact.
- The affected version, commit, operating system, and installation method.
- Reproduction steps or a minimal proof of concept.
- Relevant configuration, logs, or stack traces after removing all secrets.
- Any suggested mitigation or fix.

Reports involving local privilege escalation, unauthorized access to the Unix
socket, access-token exposure, private-key leakage, or unsafe Bitwarden API
behavior are especially important. If a report is time-sensitive, say so in
the submission.

We will try to acknowledge a report as fast as possible. We will investigate the
issue, keep the reporter informed when practical, and coordinate remediation
and disclosure timing. We may credit reporters in the security advisory unless
they request anonymity.

## Security Model and User Responsibilities

- The SSH agent socket defaults to `/tmp/vc-$(whoami)-ssh-agent.sock` and is
  created with owner-only (`0600`) permissions. Verify the permissions and
  parent-directory security on your system. Never expose the socket through a
  network service or make it accessible to other local users.
- Treat `BWS_ACCESS_TOKEN` as a credential with access to the configured
  Bitwarden Secrets Manager resources. Store it only in a protected secret
  store or configuration file, restrict configuration files to the owning user
  (mode `0600` — on Unix, Vault Conductor refuses to load config files with
  permissions wider than `0600`), and rotate the token if exposure is suspected.
- Environment variables can be visible to other processes or users depending
  on the operating system and process-monitoring permissions. Avoid them when a
  suitably protected configuration or secret-management mechanism is available.
- Retrieved private keys are held in the agent process memory while in use.
  Protect the host and process from unauthorized access, and do not run the
  agent under a shared account.
- Keep the operating system, Vault Conductor, Rust dependencies, and Bitwarden
  components up to date. Avoid forwarding the agent through an untrusted SSH
  host.
- Rust reduces the risk of memory-safety defects such as buffer overflows, but
  it does not eliminate application, dependency, configuration, or host-level
  security risks.

## Dependency Security Monitoring

Vault Conductor uses [GitHub Dependabot](https://github.com/pirafrank/vault-conductor/network/updates)
to check Rust dependencies weekly and propose grouped updates, including
security-related updates where supported. The repository also runs a scheduled
weekly [`cargo audit`](https://github.com/RustSec/cargo-audit) check through
GitHub Actions and audits dependency changes in pull requests and selected
pushes.

These automated checks reduce risk but do not replace keeping installations
current or privately reporting vulnerabilities discovered by users.

## Post-Quantum Cryptography (PQC)

When evaluating SSH key algorithms (such as RSA vs. Ed25519) in the context of
post-quantum cryptography, it helps to separate **session encryption** from
**authentication**:

- **"Harvest now, decrypt later" (HNDL) does not apply to SSH agent keys.**
  Vault Conductor only produces authentication signatures; it does not perform
  session key exchange. Protecting recorded SSH traffic from future quantum
  decryption is handled by the SSH client and server negotiating a hybrid PQ key
  exchange (for example, `mlkem768x25519-sha256` or `sntrup761x25519-sha512`).
- **RSA, Ed25519, and ECDSA share the same long-term quantum exposure for
  authentication.** Once a cryptographically relevant quantum computer (CRQC)
  exists, Shor's algorithm breaks both RSA and elliptic-curve signatures
  (Ed25519 and ECDSA). Switching from RSA to Ed25519 improves classical
  security, ergonomics, and avoids RSA-specific pitfalls (as well as ECDSA's
  `crypto-bigint 0.5.5` dependency path noted below), but it is **not** a
  post-quantum mitigation by itself.
- **No widely adopted PQ SSH user-key standard exists yet.** OpenSSH and
  `ssh-key` do not yet ship a finalized, broadly supported PQ authentication
  signature algorithm (for example, ML-DSA, SLH-DSA, or a hybrid scheme).

### Practical Recommendations

- **Today:** Prefer Ed25519 keys for simplicity, speed, and smaller attack
  surface. RSA keys remain supported and are signed using constant-time
  `rsa 0.10.0`.
- **For PQC readiness:** Enable hybrid PQ key exchange on your SSH client and
  server (for example, OpenSSH 9.9+/10.x defaults such as
  `mlkem768x25519-sha256`), and track upstream OpenSSH and `ssh-key` support for
  PQ authentication keys.
- **Operational hygiene:** Keep the Unix socket owner-only (`0600`) and avoid
  forwarding the agent to untrusted hosts.

## Known Dependency Advisories

As of the current `main` branch (`0.3.1`), `cargo audit` reports **4
vulnerabilities** and **2 unmaintained warnings**. None represent an urgent
exposure under the default local-agent deployment model.

Three of the four vulnerabilities (`RUSTSEC-2023-0071`, `RUSTSEC-2026-0620`, and
`RUSTSEC-2026-0387`) come from `ssh-key 0.6.7` (direct and via
`ssh-agent-lib 0.6.0`). Upstream `ssh-agent-lib` has published a pre-release
(`0.7.0-rc.0`, 2026-12-21) built on `ssh-key 0.7`, which removes those flagged
transitive crates once adopted. Rather than shipping a stable release on a
brand-new pre-release dependency, `vault-conductor` will integrate
`ssh-agent-lib 0.7.0` once its **stable** release is published (note that
`vault-conductor` already declares `rust-version = "1.89.0"`, above
`ssh-agent-lib 0.7.0-rc.0`'s MSRV of `1.88`). See
[SIGNATURE_3_MIGRATION](docs/SIGNATURE_3_MIGRATION.md) for details.

| Advisory | Crate (current) | Type | Issue / PR | Status |
| --- | --- | --- | --- | --- |
| [RUSTSEC-2023-0071](https://rustsec.org/advisories/RUSTSEC-2023-0071.html) | `rsa 0.9.10` (`0.10.0` also present) | Vulnerability | [#13](https://github.com/pirafrank/vault-conductor/issues/13) ([update comment](https://github.com/pirafrank/vault-conductor/issues/13#issuecomment-8007784117)), [PR #77](https://github.com/pirafrank/vault-conductor/pull/77) | Signing mitigated (`rsa 0.10.0`); blocked on stable `ssh-agent-lib 0.7.0` |
| [RUSTSEC-2026-0620](https://rustsec.org/advisories/RUSTSEC-2026-0620.html) | `curve25519-dalek 4.1.3` (`5.1.0` also present) | Vulnerability | [#74](https://github.com/pirafrank/vault-conductor/issues/74) ([assessment](https://github.com/pirafrank/vault-conductor/issues/74#issuecomment-7624517237)), [#75](https://github.com/pirafrank/vault-conductor/issues/75) (closed), [PR #78](https://github.com/pirafrank/vault-conductor/pull/78) | Mitigated (stable `rustc` + serial backend); blocked on stable `ssh-agent-lib 0.7.0` |
| [RUSTSEC-2026-0387](https://rustsec.org/advisories/RUSTSEC-2026-0387.html) | `crypto-bigint 0.5.5` (`0.7.12` also present) | Vulnerability | [#67](https://github.com/pirafrank/vault-conductor/issues/67) ([assessment](https://github.com/pirafrank/vault-conductor/issues/67#issuecomment-8007170501)) | ECDSA path only; blocked on stable `ssh-agent-lib 0.7.0` / `ssh-key 0.7` |
| [RUSTSEC-2026-0459](https://rustsec.org/advisories/RUSTSEC-2026-0459.html) | `libsqlite3-sys 0.37.0` | Vulnerability | [#68](https://github.com/pirafrank/vault-conductor/issues/68) ([assessment](https://github.com/pirafrank/vault-conductor/issues/68#issuecomment-8007120363)) | `state_file: None` used; blocked on `bitwarden` / `rusqlite >= 0.41` |
| [RUSTSEC-2026-0543](https://rustsec.org/advisories/RUSTSEC-2026-0543.html) | `chrono 0.4.46` | Unmaintained | [#72](https://github.com/pirafrank/vault-conductor/issues/72) ([assessment](https://github.com/pirafrank/vault-conductor/issues/72#issuecomment-8007013246)), [`7a3dfd5`](https://github.com/pirafrank/vault-conductor/commit/7a3dfd5) | Removed from `build.rs`; blocked on `bitwarden`, `serde_with`, `schemars` |
| [RUSTSEC-2024-0449](https://rustsec.org/advisories/RUSTSEC-2024-0449.html) | `unsafe-libyaml 0.2.11` | Unmaintained | [#69](https://github.com/pirafrank/vault-conductor/issues/69) ([assessment](https://github.com/pirafrank/vault-conductor/issues/69#issuecomment-8007021868)), [PR #61](https://github.com/pirafrank/vault-conductor/pull/61) | Parses owner-only `0600` config; needs migration off `serde_yaml` |
| [RUSTSEC-2026-0097](https://rustsec.org/advisories/RUSTSEC-2026-0097.html) | `rand 0.8.8` / `0.10.5` (previously `0.8.5` / `0.9.2`) | Unsound (resolved) | [#51](https://github.com/pirafrank/vault-conductor/issues/51) ([comment](https://github.com/pirafrank/vault-conductor/issues/51#issuecomment-8008158580)), [#52](https://github.com/pirafrank/vault-conductor/issues/52) ([comment](https://github.com/pirafrank/vault-conductor/issues/52#issuecomment-8008146442)), [PR #57](https://github.com/pirafrank/vault-conductor/pull/57) | Fixed in `9d8655d` (`v0.3.1`); no longer reported by `cargo audit` |

### RUSTSEC-2023-0071 (`rsa`)

`cargo audit` reports [RUSTSEC-2023-0071](https://rustsec.org/advisories/RUSTSEC-2023-0071.html),
the Marvin Attack, for `rsa 0.9.10`. The fixed version is `rsa >= 0.10.0`.

- **Signing path mitigated:** `src/bitwarden/agent.rs` signs RSA PKCS#1 v1.5
  requests (`rsa-sha2-256` / `rsa-sha2-512`) directly with `rsa 0.10.0`, which
  is constant-time and not affected. It no longer calls `ssh-key`'s `rsa 0.9`
  signing path.
- **Still present transitively:** `rsa 0.9.10` remains in `Cargo.lock` solely as
  a transitive dependency of `ssh-key 0.6.7` (direct and via
  `ssh-agent-lib 0.6.0`). At runtime, `ssh-key` only parses keys and the agent
  never verifies signatures.
- **Unit tests:** The RSA unit tests in `src/bitwarden/agent.rs` still
  cross-verify signatures against `ssh-key`'s verifier (`rsa 0.9`), which only
  runs during tests and operates on ephemeral test keys.
- `rsa 0.10.0` is also used by Bitwarden's cryptographic dependencies
  (`bitwarden-crypto 3.0.0`).

The advisory concerns timing leakage during RSA private-key operations and
requires an attacker to observe many operations. The flagged `rsa 0.9.10` will
disappear from the dependency tree once `ssh-agent-lib` moves to a stable
release built on `ssh-key 0.7` / `rsa 0.10`. Keep the default owner-only socket
permissions, avoid forwarding the agent to untrusted hosts, prefer Ed25519 keys
where possible, and rerun `cargo audit` after dependency updates.

Track the project-specific assessment and remediation work in
[issue #13](https://github.com/pirafrank/vault-conductor/issues/13)
([latest status and PQC update](https://github.com/pirafrank/vault-conductor/issues/13#issuecomment-8007784117)).
The direct `rsa 0.10.0` signing fix was merged in
[PR #77](https://github.com/pirafrank/vault-conductor/pull/77).

### RUSTSEC-2026-0620 (`curve25519-dalek`)

[RUSTSEC-2026-0620](https://rustsec.org/advisories/RUSTSEC-2026-0620.html) is an
arithmetic bug in the AVX-512 scalar multiplication backend of `curve25519-dalek`
(fixed in `>= 5.1.0`). It only matters when that backend is compiled in and the
CPU supports AVX-512 IFMA and VL. It does not affect the portable (serial) or AVX2
backends, or non-x86 platforms. Its impact is incorrect scalar multiplication
on attacker-chosen points (worst case: a valid signature under an attacker-chosen
public key appears invalid; no key extraction or signature forgery).

Two versions are in the dependency tree:

- `curve25519-dalek 5.1.0`, through Bitwarden's `ed25519-dalek 3.0.0`: the fixed version.
- `curve25519-dalek 4.1.3`, through `ssh-key 0.6.7` → `ed25519-dalek 2.2.0`, used for
  Ed25519 SSH keys. No fixed 4.x release exists, so `cargo audit` keeps reporting it.
  With a stable compiler (this project pins one in `rust-toolchain.toml`), 4.1.3
  never selects its AVX-512 backend; that requires a nightly compiler.

As an additional safeguard, x86_64 builds force the serial backend for both
versions with `--cfg=curve25519_dalek_backend="serial"`:

- in `.cargo/config.toml`, for local builds from a clone of this repository;
- in `matrix.jsonc`, for the x86_64 targets of the release and cross-build workflows.
  Those workflows set `RUSTFLAGS`, which overrides `.cargo/config.toml`, so the flag
  is passed through each target's optional `rustflags` field.

Release binaries up to and including v0.3.1 were built without this flag, but on
generic x86_64 targets with a stable compiler. Under those conditions neither
version compiles in the AVX-512 code, so those binaries are not expected to be
affected. Rotating SSH keys is not needed because of this advisory.

If you build from source yourself:

- `RUSTFLAGS` (for example from a packaging tool such as `makepkg`) and
  `CARGO_ENCODED_RUSTFLAGS` replace the flags in `.cargo/config.toml`. Add
  `--cfg=curve25519_dalek_backend="serial"` to them yourself.
- `cargo install` from crates.io does not read this repository's
  `.cargo/config.toml`. A stable compiler with the default target CPU is not
  affected; avoid nightly toolchains and `-C target-cpu=native` (or explicitly
  enabled AVX-512 target features) unless you also pass the flag above.

The `4.1.3` finding will go away once `ssh-agent-lib` moves to a stable release
built on `ssh-key 0.7` / `ed25519-dalek 3` (tracked in
[ssh-agent-lib PR #119](https://github.com/wiktor-k/ssh-agent-lib/pull/119) and
locally in [issue #74](https://github.com/pirafrank/vault-conductor/issues/74):
[assessment comment](https://github.com/pirafrank/vault-conductor/issues/74#issuecomment-7624517237),
[upstream PR note](https://github.com/pirafrank/vault-conductor/issues/74#issuecomment-7625093280),
[placeholder note](https://github.com/pirafrank/vault-conductor/issues/74#issuecomment-8007351381)).
The `5.0.0` → `5.1.0` upgrade and serial-backend mitigation were merged in
[PR #78](https://github.com/pirafrank/vault-conductor/pull/78) (closing
[issue #75](https://github.com/pirafrank/vault-conductor/issues/75),
[resolution comment](https://github.com/pirafrank/vault-conductor/issues/75#issuecomment-7624523625)).

### RUSTSEC-2026-0387 (`crypto-bigint`)

[RUSTSEC-2026-0387](https://rustsec.org/advisories/RUSTSEC-2026-0387.html)
reports multiple timing variability issues in `crypto-bigint` operations
intended to be constant-time (patched in `>= 0.7.6`).

Two versions are in the dependency tree:

- `crypto-bigint 0.7.12` (patched), through `rsa 0.10.0` (used directly for RSA
  signing and via `bitwarden-crypto 3.0.0`) and `crypto-primes 0.7.2`.
- `crypto-bigint 0.5.5` (affected), through `ssh-key 0.6.7` →
  `p256 0.13.2` / `p384 0.13.1` / `p521 0.13.3` → `ecdsa 0.16.9` /
  `primeorder 0.13.6` → `elliptic-curve 0.13.8`.

Ed25519 and RSA signing paths do not use `crypto-bigint 0.5.5`. However, ECDSA
SSH keys (P-256, P-384, P-521) still sign through `ssh-key 0.6.7`'s `ecdsa`
stack. Practical exposure is reduced by the default owner-only (`0600`) Unix
socket; prefer Ed25519 keys where possible and avoid forwarding the agent to
untrusted hosts. Removing `0.5.5` is blocked on stable `ssh-agent-lib 0.7.0` /
`ssh-key 0.7`. Tracked in
[issue #67](https://github.com/pirafrank/vault-conductor/issues/67)
([dependency-path comment](https://github.com/pirafrank/vault-conductor/issues/67#issuecomment-8007170501)).

### RUSTSEC-2026-0459 (`libsqlite3-sys`)

[RUSTSEC-2026-0459](https://rustsec.org/advisories/RUSTSEC-2026-0459.html)
covers SQLite CVE-2026-119375 in bundled `libsqlite3-sys 0.37.0` (patched in
`>= 0.39.0`, shipped with `rusqlite 0.41`). It is pulled in transitively via
`bitwarden 2.1.0` → `bitwarden-state 3.0.0` → `rusqlite 0.39.0` (with the
`bundled` feature enabled).

The vulnerability allows uninitialized page-cache memory disclosure only when a
process opens a crafted SQLite database together with a sibling `-wal` file
whose page size differs. Vault Conductor passes `state_file: None` in
`AccessTokenLoginRequest` (`src/bitwarden/client_wrapper.rs`), so it does not
open a SQLite state file. Updating `libsqlite3-sys` is blocked on upstream
`bitwarden` / `bitwarden-state` upgrading `rusqlite` to `>= 0.41`. Tracked in
[issue #68](https://github.com/pirafrank/vault-conductor/issues/68)
([dependency-path comment](https://github.com/pirafrank/vault-conductor/issues/68#issuecomment-8007120363)).

### RUSTSEC-2026-0543 (`chrono`, unmaintained)

[RUSTSEC-2026-0543](https://rustsec.org/advisories/RUSTSEC-2026-0543.html) is an
informational unmaintained warning for `chrono` (all versions). Vault Conductor
migrated its own `build.rs` usage from `chrono` to `jiff`
(commit [`7a3dfd5`](https://github.com/pirafrank/vault-conductor/commit/7a3dfd5)).
`chrono 0.4.46` remains in `Cargo.lock` solely as a transitive dependency via
`bitwarden 2.1.0` (`bitwarden-core`, `bitwarden-auth`, `bitwarden-sm`,
`bitwarden-organizations`), `serde_with 3.25.0`, and `schemars 1.2.3`. Removing
it is blocked on those upstream crates moving off `chrono`. Tracked in
[issue #72](https://github.com/pirafrank/vault-conductor/issues/72)
([dependency-path comment](https://github.com/pirafrank/vault-conductor/issues/72#issuecomment-8007013246)).

### RUSTSEC-2024-0449 (`unsafe-libyaml`, unmaintained)

[RUSTSEC-2024-0449](https://rustsec.org/advisories/RUSTSEC-2024-0449.html) is an
informational unmaintained warning for `unsafe-libyaml 0.2.11` (all versions),
pulled in by direct dependency `serde_yaml 0.9.34+deprecated`.

Vault Conductor uses `serde_yaml` in `src/config.rs` only to parse the local
configuration file (not untrusted external input), and on Unix refuses to load
config files with permissions wider than `0600`
([PR #61](https://github.com/pirafrank/vault-conductor/pull/61)). Resolving this warning
requires migrating off `serde_yaml` to a maintained safe-Rust YAML parser (such
as `serde-saphyr` / `saphyr` or `noyalib`). Tracked in
[issue #69](https://github.com/pirafrank/vault-conductor/issues/69)
([dependency-path comment](https://github.com/pirafrank/vault-conductor/issues/69#issuecomment-8007021868)).

### RUSTSEC-2026-0097 (`rand`, resolved)

[RUSTSEC-2026-0097](https://rustsec.org/advisories/RUSTSEC-2026-0097.html)
affected `rand` versions `< 0.8.6`, `0.9.0–0.9.2`, and `0.10.0` when both the
`log` and `thread_rng` features are enabled and a custom `log::Log`
implementation calls `rand::rng()` / `rand::thread_rng()`.

`Cargo.lock` now contains only patched versions (`rand 0.8.8` and `rand 0.10.5`);
`rand 0.9.2` is no longer present, neither version enables the `log` feature,
and Vault Conductor uses `env_logger` rather than a custom logger calling `rand`.
Fixed in [PR #57](https://github.com/pirafrank/vault-conductor/pull/57)
(commit [`9d8655d`](https://github.com/pirafrank/vault-conductor/commit/9d8655d),
included in `v0.3.1`). `cargo audit` no longer reports this advisory; issues
[#51](https://github.com/pirafrank/vault-conductor/issues/51)
([resolution comment](https://github.com/pirafrank/vault-conductor/issues/51#issuecomment-8008158580))
and [#52](https://github.com/pirafrank/vault-conductor/issues/52)
([resolution comment](https://github.com/pirafrank/vault-conductor/issues/52#issuecomment-8008146442))
are closed.

## Disclosure Process

For a confirmed vulnerability, we will assess severity and affected versions,
develop and test a fix privately where practical, and publish an updated
release and GitHub security advisory. We will request a CVE when appropriate.
Disclosure timing will be coordinated with the reporter and may be adjusted
to account for exploitability, available mitigations, and the time users need
to update.
