# SSH Agent Socket Path Design & Best Practices

This document evaluates where `vault-conductor` should place its SSH agent Unix domain socket (`SSH_AUTH_SOCK`) and PID file across personal interactive, personal headless, and CI/container workflows.

---

## Current Behaviour

[`src/file_manager.rs`](../src/file_manager.rs) places runtime files inside a UID-verified `0700` session directory (`$XDG_RUNTIME_DIR/vault-conductor` when `$XDG_RUNTIME_DIR` is set and non-empty, otherwise `/tmp/vc-<uid>` when `$XDG_RUNTIME_DIR` is unset or empty). An invalid non-empty `$XDG_RUNTIME_DIR` (for example, a relative path or insecure permissions such as `0755`) causes path resolution to fail rather than falling back to `/tmp`; fix the directory permissions/path, unset `$XDG_RUNTIME_DIR`, or pass a valid `--runtime-dir`:

- Socket: `<runtime_dir>/agent.sock` (`0600`)
- State file: `<runtime_dir>/state.json` (`0600`, written atomically by the foreground agent after bind, recording PID, OS process-instance identity, socket path, runtime dir, start time, and version)
- Lock file: `<runtime_dir>/agent.lock` (`0600`, advisory `flock` held for the lifetime of the agent and never unlinked)

In [`src/bitwarden/client_wrapper.rs`](../src/bitwarden/client_wrapper.rs), the socket is bound inside the already-verified `0700` directory and restricted with `set_permissions(..., 0o600)` as defense-in-depth. SSH agent sockets carry no protocol-level authentication; filesystem permissions are the sole security boundary.

Global `--runtime-dir` and `--socket` flags allow explicit overrides across `start`, `stop`, `status`, `socket-path`, and `env`. For legacy upgrades from `/tmp/vc-$USER-ssh-agent.{pid,sock}`, read-only detection warns on leftover files and refuses to start a second agent while a legacy socket is live.

---

## Comparing `/tmp/...` vs `$HOME/.ssh/...`

### Placing the socket directly in `/tmp` (`/tmp/vc-$(whoami)-ssh-agent.sock`)

**Pros:**
- Short path (never hits the Unix domain socket `sun_path` limit of 108 bytes on Linux / 104 bytes on macOS).
- `/tmp` is almost always a local, writable filesystem (even in ephemeral containers and CI runners where `$HOME` may be read-only, missing `.ssh`, or on NFS).

**Cons (security & reliability):**
- **Predictable name in a world-writable directory**: On multi-user hosts, another local user can pre-create `/tmp/vc-<target>-ssh-agent.sock` and block the agent from starting (`EADDRINUSE` DoS).
- **TOCTOU permission window**: Calling `Listener::bind` before `set_permissions(0o600)` leaves a brief window where the socket has `umask`-derived permissions in a shared directory.
- **Tmp cleaners**: Long-running agents can have idle sockets or PID files removed by `systemd-tmpfiles-clean` or `tmpreaper`.

### Placing the socket in `$HOME/.ssh/` (`$HOME/.ssh/vc-ssh-agent.sock`)

**Pros:**
- **Directory isolation**: `$HOME/.ssh` is normally `0700`, preventing other local users from traversing the directory, pre-creating the socket, or racing `bind()`.
- **No `/tmp` cleanup**: Idle sockets are not swept by system temp cleaners.

**Cons:**
- **Path length limit**: Long `$HOME` paths (common in corporate/CI environments) combined with `/.ssh/vc-ssh-agent.sock` can approach or exceed the 104–108 byte `sun_path` limit and fail `bind()`.
- **Non-local or read-only `$HOME`**: Unix sockets cannot be created on some network filesystems (e.g., NFS) or in containers with a read-only `$HOME`.
- **Directory creation**: Fresh containers/CI runners often lack `$HOME/.ssh`, requiring `vault-conductor` to create it with `0o700`.

---

## OpenSSH Best Practice

OpenSSH `ssh-agent` never places a predictable socket filename directly inside world-writable `/tmp`:

- **Default (`ssh-agent`)**: creates a random `0700` directory via `mkdtemp` (e.g. `/tmp/ssh-XXXXXXXXXX/agent.<ppid>`) and binds the socket inside it.
- **Fixed socket (`ssh-agent -a <path>`)**: SSH best practice is to place fixed sockets inside a **`0700` user-owned directory** — **`$XDG_RUNTIME_DIR`** on systemd Linux, or **`$HOME/.ssh/`**.

**Summary by threat model:**
- On **single-user devboxes, ephemeral containers, and CI runners**, keeping `/tmp/vc-$(whoami)-ssh-agent.sock` has minimal practical risk.
- On **shared / multi-user hosts**, placing a predictable socket directly in `/tmp` violates OpenSSH best practice.

---

## Recommended Design for All Three Worlds

To support **personal interactive**, **personal headless**, and **CI workflows** cleanly with a single mechanism, use a **two-step runtime directory + `0700` fallback**, plus an explicit override:

### 1. Default socket & PID path resolution

1. **If `$XDG_RUNTIME_DIR` is set** (personal interactive & systemd-based headless Linux):
   ```text
   $XDG_RUNTIME_DIR/vault-conductor/agent.sock
   $XDG_RUNTIME_DIR/vault-conductor/state.json
   $XDG_RUNTIME_DIR/vault-conductor/agent.lock
   ```
   - Already `0700`, user-owned, local `tmpfs` (never NFS), short path (`/run/user/1000/...`), and automatically cleaned on logout/reboot.

2. **Otherwise, fall back to a `0700` per-UID directory in `/tmp`** (CI workflows, containers, macOS, non-systemd headless):
   ```text
   /tmp/vc-<uid>/agent.sock
   /tmp/vc-<uid>/state.json
   /tmp/vc-<uid>/agent.lock
   ```
   - Before binding, create `/tmp/vc-<uid>` with mode `0700` and **verify it is a non-symlink directory owned by the current UID with mode `0700`** (prevents another local user from pre-creating it or swapping it with a symlink).
   - Provides the **same multi-user isolation as `$HOME/.ssh`** while keeping the path short (< 30 bytes) and working even when `$HOME` is read-only, missing `.ssh`, or on NFS.

3. **Global `--runtime-dir <dir>` and `--socket <path>` flags**:
   - Let CI pipelines or systemd units pin exact paths without guessing. Both are forwarded to the spawned background child; `--runtime-dir` must be `0700` owner-only and `--socket`'s parent directory must be owner-only with no group/other bits.

### Comparison Matrix

| Scenario | `$XDG_RUNTIME_DIR` → `/tmp/vc-<uid>/` | `$HOME/.ssh/` |
|---|---|---|
| **Personal interactive** | Uses `/run/user/$UID/` (`tmpfs`, auto-cleaned) | Leaves stale sockets on crash; long `$HOME` risks 108B limit |
| **Personal headless / containers** | Works even if `$HOME` is read-only or NFS | Fails on NFS/read-only `$HOME`; `.ssh` may not exist |
| **CI workflows** | Short path, always writable, `0700` isolated | Long runner paths can hit 108B limit |
| **Multi-user security** | `0700` UID-verified dir (OpenSSH-grade) | `0700` dir (also safe) |

### Script & CI Ergonomics

Because the default path resolves dynamically between `$XDG_RUNTIME_DIR/vault-conductor/` and `/tmp/vc-<uid>/`, scripts and CI jobs are cleanest if they either:
- pass `--runtime-dir <dir>` / `--socket <path>` explicitly, **or**
- query the active socket path via `vault-conductor socket-path` (e.g. `export SSH_AUTH_SOCK="$(vault-conductor socket-path)"`), `eval "$(vault-conductor env)"`, or `vault-conductor status --json`.
