# Linux services

Picogent ships two systemd units. `picogent.service` is the multi-user daemon;
`picogent-credential-broker.service` is installed separately in each user's
systemd user-unit directory. Install the binary as `/usr/bin/picogent` before
enabling either unit.

## System daemon

Create the dedicated `picogent` service account and the `picogent` client
group. Add only approved users to the client group. Install
`packaging/linux/daemon.toml` as `/usr/local/etc/picogent/daemon.toml`, owned
by root and not writable by group or other. The configured `allowed_group`
must exist; the sample uses `picogent`, which must match `Group=` in
`picogent.service`.

When upgrading from a build that used `/etc/picogent`, move the existing
`daemon.toml` and any system `picogent.toml` into `/usr/local/etc/picogent`
before starting the new daemon. Picogent reads the shared Unix config root
only, so administrator security ceilings must be present there to remain
active.

Install and start the unit:

```sh
sudo install -D -m 0644 packaging/linux/picogent.service /etc/systemd/system/picogent.service
sudo install -D -m 0644 packaging/linux/daemon.toml /usr/local/etc/picogent/daemon.toml
sudo systemctl daemon-reload
sudo systemctl enable --now picogent.service
```

The unit creates `/run/picogent` for the group-restricted Unix socket and
`/var/lib/picogent` for per-UID databases and daemon state. Membership changes
are reconciled when the service restarts; restart the service after changing
the allowed group. Workspace ACLs remain the administrator's responsibility.

Strong Linux workers require Bubblewrap, cgroup v2, and a delegated subtree
with the memory and process controllers writable by the daemon. The unit sets
`Delegate=yes`; Picogent still checks the controls when it launches a worker
and refuses sandboxed work if the required controls are unavailable. A user
may narrow the administrator policy but cannot relax it. The packaged
`daemon.toml` sets the global scheduled-run limit; security ceilings can be
added in its `[security]` table.

## Per-user credential broker

For each user who selects OS keyring storage, install and enable the user unit:

```sh
install -D -m 0644 packaging/linux/picogent-credential-broker.service \
  "$HOME/.config/systemd/user/picogent-credential-broker.service"
systemctl --user daemon-reload
systemctl --user enable --now picogent-credential-broker.service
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

Check the services with `systemctl status picogent.service` and
`systemctl --user status picogent-credential-broker.service`. Group membership,
workspace access, daemon policy, and credential backend are independent gates;
starting the units does not grant those permissions.
