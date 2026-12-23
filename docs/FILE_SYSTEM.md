# File System Layout

File system structure used by the application at runtime.

```txt
$HOME
│
├── .config/vault-conductor/
│   └── config.yaml                # Configuration (<= 0600)
│
├── Library/Logs/vault-conductor/  # Logs dir (macOS, 0700)
│   └── vault-conductor.log        # Logs (0600)
│
└── .local/state/vault-conductor/logs/ # Logs dir (Linux, 0700)
    └── vault-conductor.log        # Logs (0600)

$XDG_RUNTIME_DIR/vault-conductor/  # Session dir when XDG_RUNTIME_DIR is set (0700)
│                                  # Fallback: /tmp/vc-<uid>/ (0700)
├── agent.sock                     # SSH agent Unix socket (0600)
├── state.json                     # Atomic runtime state & process identity (0600)
└── agent.lock                     # Lifetime advisory flock file (0600, never unlinked)
```

Global flags `--runtime-dir <DIR>` and `--socket <PATH>` allow overriding the session directory and socket path for CI or systemd setups.
