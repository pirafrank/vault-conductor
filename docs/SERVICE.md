# Systemd service

You can install `vault-conductor` as a Systemd service in userspace to make it run at boot.

## Install

Run the following:

```sh
mkdir -p ~/.config/systemd/user
vim ~/.config/systemd/user/vault-conductor.service
```

and paste the following customized for your environment (replace text in UPPERCASE):

```txt
[Unit]
Description=Vault Conductor SSH Agent
Documentation=https://github.com/pirafrank/vault-conductor
After=network.target

[Service]
Type=simple
ExecStart=/PATH/TO/vault-conductor --runtime-dir %t/vault-conductor start --fg
Restart=on-failure
RestartSec=5s
Environment="SSH_AUTH_SOCK=%t/vault-conductor/agent.sock"

[Install]
WantedBy=default.target
```

Then install with:

```sh
systemctl --user enable vault-conductor.service
systemctl --user daemon-reload
```

In shell profiles, you can resolve the active socket dynamically without `eval`:

```sh
export SSH_AUTH_SOCK="$(vault-conductor socket-path)"
```

For POSIX shells that prefer a direct export line, `eval "$(vault-conductor env)"` is also supported.

The shell's `XDG_RUNTIME_DIR` must match the service's runtime directory (typically `/run/user/$(id -u)` for `%t`). If your shell has a different environment (for example, `XDG_RUNTIME_DIR` is unset), pass the same explicit `--runtime-dir` value to both `socket-path` and `env`:

```sh
export SSH_AUTH_SOCK="$(vault-conductor --runtime-dir /run/user/$(id -u)/vault-conductor socket-path)"
# or
eval "$(vault-conductor --runtime-dir /run/user/$(id -u)/vault-conductor env)"
```

Alternatively, pass `--socket /PATH/TO/agent.sock` (inside a private directory owned by your user with no group/other permissions) to both the service `ExecStart` and client commands.

## Manage or disable

Manage with standard `systemctl` commands:

```sh
systemctl --user status vault-conductor.service
systemctl --user start vault-conductor.service
systemctl --user stop vault-conductor.service
```

## Check logs

```sh
journalctl --user -u vault-conductor.service -f
```

## Uninstall

```sh
systemctl --user disable vault-conductor.service
systemctl --user daemon-reload
rm -f ~/.config/systemd/user/vault-conductor.service
```
