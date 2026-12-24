# FreeBSD system daemon

The system service runs as the dedicated, unprivileged `zij` account. It
does not create jails or change workspace ACLs. Administrators choose which
users can connect and grant the service account read and traversal access only
to workspaces it must serve. The service account is not the authenticated
user's OS identity. FreeBSD system-daemon mode therefore denies workspace
mutations, shell execution, and workspace-capable MCP servers until a
user-owned Capsicum execution helper is available. Users who need workspace
writes can select their per-user daemon with `ZIJ_DAEMON_ENDPOINT=user`; its
sessions and scheduled tasks use separate state.

## Install and start

Install a FreeBSD build of the binary at `/usr/local/bin/zij`, then create
separate service and client groups and the service account:

```sh
pw groupadd zij
pw groupadd zij-clients
pw useradd zij -g zij -d /var/empty -s /usr/sbin/nologin
pw groupmod zij-clients -m alice,bob
```

Install the administrator-owned policy, service script, and configuration:

```sh
install -d -o root -g wheel -m 0755 /usr/local/etc/zij
install -o root -g wheel -m 0644 packaging/freebsd/daemon.toml \
  /usr/local/etc/zij/daemon.toml
install -o root -g wheel -m 0555 packaging/freebsd/rc.d/zij \
  /usr/local/etc/rc.d/zij
```

Set `allowed_group` in `/usr/local/etc/zij/daemon.toml` to
`zij-clients`, matching `zij_clients_group` below. The service
account and client group remain separate so adding a client does not grant
that account the service user's filesystem ownership.

Add to `/etc/rc.conf`:

```sh
zij_enable="YES"
zij_user="zij"
zij_group="zij"
zij_clients_group="zij-clients"
```

Then start and inspect the service:

```sh
service zij start
service zij status
```

The RC script creates `/var/run/zij` for the group-admitted socket and
`/var/db/zij` for daemon-owned, per-UID state. Restart Zij Agent after
changing client-group membership; the daemon captures its admitted UID set at
startup. The global configuration in `/usr/local/etc/zij` sets security
ceilings that per-user configuration cannot widen.

If the system service is not running, a normal Zij Agent invocation starts or
connects to the current OS user's daemon. That fallback does not provide the
multi-user service account, group-admitted socket, or service-owned state
namespace.

## Grant workspace access

Workspace access is an explicit filesystem ACL. Zij Agent never edits the ACL.
Before granting access, inspect the ACL type and the path's existing policy
with `getfacl`. The following example applies only to filesystems using
POSIX.1e ACLs; use the equivalent NFSv4 ACL entries for filesystems configured
with NFSv4 ACLs.

For a POSIX ACL filesystem, grant the service account traversal on any private
parent directory without granting directory listing, then grant read access to
existing workspace files and directories:

```sh
setfacl -m u:zij:--x /home/alice
find /home/alice/project -x -type d \
  -exec setfacl -m u:zij:r-x {} +
find /home/alice/project -x -type f \
  -exec setfacl -m u:zij:r-- {} +
```

Review the resulting ACLs and verify the service account can access the
workspace before using Zij Agent:

```sh
getfacl /home/alice /home/alice/project
su -m zij -c 'test -r /home/alice/project'
```

Repeat the workspace ACL grant when the workspace is on another filesystem,
when an approved symlink target is outside the workspace, or when another
directory in the path prevents traversal. Do not grant access to an entire
home directory to make one workspace usable.

To revoke active access, first stop and fence the workspace so Zij Agent closes
workers holding its descriptors, then remove the service account's ACL entries
using the syntax for that filesystem's ACL type:

```sh
zij --directory /home/alice/project workspace revoke
```

After restoring the ACL, re-enable the workspace:

```sh
zij --directory /home/alice/project workspace restore
```

## Sandbox profile and limits

FreeBSD uses Capsicum for built-in filesystem workers; jail creation and
management stay with the administrator. The current profile can confine the
supported filesystem tools to granted workspace descriptors. It does not
kernel-block worker-created network sockets and does not enforce a per-worker
process-count ceiling. Status and task execution report these limits. Tasks
with egress, shell, MCP, or other unsupported grants are unavailable under
this profile, and an administrator's stronger minimum-sandbox policy can deny
the reduced profile entirely.

No FreeBSD per-user credential and execution helper is packaged yet. If OS
keyring storage is selected without a running per-user helper, keyring
operations fail closed; Zij Agent does not fall back to config-file secrets.
Use the config-file credential backend for unattended runs until a per-user
helper service is installed and enabled.

For details on the OS service and ACL commands, see `daemon(8)`, `rc.subr(8)`,
`getfacl(1)`, and `setfacl(1)` on the installed FreeBSD release.
