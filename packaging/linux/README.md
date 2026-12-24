# Linux services

Zij Agent ships two systemd units. `zij.service` is the multi-user daemon;
`zij-credential-broker.service` is installed separately in each user's
systemd user-unit directory. Install the binary as `/usr/bin/zij` before
enabling either unit.

## System daemon

Create the dedicated `zij` service account and the `zij` client
group. Add only approved users to the client group. Install
`packaging/linux/daemon.toml` as `/usr/local/etc/zij/daemon.toml`, owned
by root and not writable by group or other. The configured `allowed_group`
must exist; the sample uses `zij`, which must match `Group=` in
`zij.service`.

When upgrading from a build that used `/etc/zij`, move the existing
`daemon.toml` and any system `zij.toml` into `/usr/local/etc/zij`
before starting the new daemon. Zij Agent reads the shared Unix config root
only, so administrator security ceilings must be present there to remain
active.

Install and start the unit:

```sh
sudo install -D -m 0644 packaging/linux/zij.service /etc/systemd/system/zij.service
sudo install -D -m 0644 packaging/linux/daemon.toml /usr/local/etc/zij/daemon.toml
sudo systemctl daemon-reload
sudo systemctl enable --now zij.service
```

The unit creates `/run/zij` for the group-restricted Unix socket and
`/var/lib/zij` for per-UID databases and daemon state. Membership changes
are reconciled when the service restarts; restart the service after changing
the allowed group. Workspace ACLs remain the administrator's responsibility.

Strong Linux workers require Bubblewrap, cgroup v2, and a delegated subtree
with the memory and process controllers writable by the daemon. The unit sets
`Delegate=yes`; Zij Agent still checks the controls when it launches a worker
and refuses sandboxed work if the required controls are unavailable. A user
may narrow the administrator policy but cannot relax it. The packaged
`daemon.toml` sets the global scheduled-run limit; security ceilings can be
added in its `[security]` table.

## Per-user credential broker

For each user who selects OS keyring storage, install and enable the user unit:

```sh
install -D -m 0644 packaging/linux/zij-credential-broker.service \
  "$HOME/.config/systemd/user/zij-credential-broker.service"
systemctl --user daemon-reload
systemctl --user enable --now zij-credential-broker.service
```

To have the user's systemd manager start the broker at boot without waiting
for a TUI to open, an administrator can enable lingering for that account:

```sh
sudo loginctl enable-linger USERNAME
```

The broker runs as that user and connects to the system daemon over its Unix
socket. It does not unlock the keyring. Keyring-backed provider operations
fail closed while the broker is disconnected or the keyring is locked; they do
not fall back to config-file secrets. Tasks that need those credentials cannot
run successfully until the user's keyring is available. Users who need
unattended tasks before an unlock should keep provider secrets in the selected
config-file backend instead of selecting keyring storage.

Check the services with `systemctl status zij.service` and
`systemctl --user status zij-credential-broker.service`. Group membership,
workspace access, daemon policy, and credential backend are independent gates;
starting the units does not grant those permissions.
