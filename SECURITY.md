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
  (for example, mode `0600`), and rotate the token if exposure is suspected.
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

## Known Dependency Advisories

There is **no urgent security exposure on `main`** (or in `vault-conductor` 0.4.0)
from the two advisories listed below: both are already mitigated in practice.
Upstream `ssh-agent-lib` published a pre-release (`0.7.0-rc.0`, 2026-12-21) built
on `ssh-key` 0.7, which will remove both flagged transitive dependencies once
adopted. Rather than shipping a stable release on a brand-new pre-release
dependency (which also raises MSRV to `1.88`), `vault-conductor` will integrate
`ssh-agent-lib` `0.7.0` once its **stable** release is published. See
[SIGNATURE_3_MIGRATION](docs/SIGNATURE_3_MIGRATION.md) for details.

### RUSTSEC-2023-0071 (`rsa`)

`cargo audit` reports [RUSTSEC-2023-0071](https://rustsec.org/advisories/RUSTSEC-2023-0071.html),
the Marvin Attack, for `rsa 0.9.10`. The fixed version is `rsa >= 0.10.0`.

- `rsa 0.9.10` is pulled in by `ssh-key 0.6.7`, which `ssh-agent-lib 0.6` requires.
  The agent no longer uses it for RSA private-key operations: RSA signing is done
  directly with `rsa 0.10.0`, which is not affected. The agent does not call `rsa 0.9`
  at runtime: `ssh-key` only parses keys, and the agent never verifies signatures.
  See [RSA signing fix](docs/RSA_SIGNING_FIX.md).
- `rsa 0.10.0` is also used by Bitwarden's cryptographic dependencies.

The advisory concerns timing leakage during RSA private-key operations and
requires an attacker to observe many operations. The flagged `rsa 0.9.10` will
disappear from the dependency tree once `ssh-agent-lib` moves to an `ssh-key`
release built on `rsa 0.10`. Keep the default owner-only socket permissions,
prefer Ed25519 keys where possible, and rerun `cargo audit` after dependency
updates.

Track the project-specific assessment and remediation work in
[issue #13](https://github.com/pirafrank/vault-conductor/issues/13).

### RUSTSEC-2026-0620 (`curve25519-dalek`)

[RUSTSEC-2026-0620](https://rustsec.org/advisories/RUSTSEC-2026-0620.html) is an
arithmetic bug in the AVX-512 scalar multiplication backend of `curve25519-dalek`
(fixed in `>= 5.1.0`). It only matters when that backend is compiled in and the
CPU supports AVX-512 IFMA and VL. It does not affect the portable (serial) or AVX2
backends, or non-x86 platforms.

Two versions are in the dependency tree:

- `curve25519-dalek 5.1.0`, through Bitwarden's `ed25519-dalek 3`: the fixed version.
- `curve25519-dalek 4.1.3`, through `ssh-key 0.6.7` → `ed25519-dalek 2.2`, used for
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

The `4.1.3` finding will go away once `ssh-agent-lib` moves to an `ssh-key`
release built on `ed25519-dalek 3`.

## Disclosure Process

For a confirmed vulnerability, we will assess severity and affected versions,
develop and test a fix privately where practical, and publish an updated
release and GitHub security advisory. We will request a CVE when appropriate.
Disclosure timing will be coordinated with the reporter and may be adjusted
to account for exploitability, available mitigations, and the time users need
to update.
