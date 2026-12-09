# FreeBSD system daemon

The system service runs as the dedicated, unprivileged `picogent` account. It
does not create jails or change workspace ACLs. Administrators choose which
users can connect and grant the service account access only to workspaces it
must operate on.

## Install and start

Install a FreeBSD build of the binary at `/usr/local/bin/picogent`, then create
separate service and client groups and the service account:

```sh
pw groupadd picogent
pw groupadd picogent-clients
pw useradd picogent -g picogent -d /var/empty -s /usr/sbin/nologin
pw groupmod picogent-clients -m alice,bob
```

Install the administrator-owned policy, service script, and configuration:

```sh
install -d -o root -g wheel -m 0755 /usr/local/etc/picogent
install -o root -g wheel -m 0644 packaging/freebsd/daemon.toml \
  /usr/local/etc/picogent/daemon.toml
install -o root -g wheel -m 0555 packaging/freebsd/rc.d/picogent \
  /usr/local/etc/rc.d/picogent
```

Set `allowed_group` in `/usr/local/etc/picogent/daemon.toml` to
`picogent-clients`, matching `picogent_clients_group` below. The service
account and client group remain separate so adding a client does not grant
that account the service user's filesystem ownership.

Add to `/etc/rc.conf`:

```sh
picogent_enable="YES"
picogent_user="picogent"
picogent_group="picogent"
picogent_clients_group="picogent-clients"
```

Then start and inspect the service:

```sh
service picogent start
service picogent status
```

The RC script creates `/var/run/picogent` for the group-admitted socket and
`/var/db/picogent` for daemon-owned, per-UID state. Restart Picogent after
changing client-group membership; the daemon captures its admitted UID set at
startup. The global configuration in `/usr/local/etc/picogent` sets security
ceilings that per-user configuration cannot widen.

If the system service is not running, a normal Picogent invocation starts or
connects to the current OS user's daemon. That fallback does not provide the
multi-user service account, group-admitted socket, or service-owned state
namespace.

## Grant workspace access

Workspace access is an explicit filesystem ACL. Picogent never edits the ACL.
Before granting access, inspect the ACL type and the path's existing policy
with `getfacl`. The following example applies only to filesystems using
POSIX.1e ACLs; use the equivalent NFSv4 ACL entries for filesystems configured
with NFSv4 ACLs.

For a POSIX ACL filesystem, grant the service account traversal on any private
parent directory without granting directory listing, then grant access to
existing workspace files and directories and default access for new contents:

```sh
setfacl -m u:picogent:--x /home/alice
find /home/alice/project -x -type d \
  -exec setfacl -m u:picogent:rwx {} +
find /home/alice/project -x -type f \
  -exec setfacl -m u:picogent:rw- {} +
find /home/alice/project -x -type d \
  -exec setfacl -d -m u:picogent:rwx {} +
```

Review the resulting ACLs and verify the service account can access the
workspace before using Picogent:

```sh
getfacl /home/alice /home/alice/project
su -m picogent -c 'test -r /home/alice/project && test -w /home/alice/project'
```

Repeat the workspace ACL grant when the workspace is on another filesystem,
when an approved symlink target is outside the workspace, or when another
directory in the path prevents traversal. Do not grant access to an entire
home directory to make one workspace usable.

To revoke active access, first stop and fence the workspace so Picogent closes
workers holding its descriptors, then remove the service account's ACL entries
using the syntax for that filesystem's ACL type:

```sh
picogent --directory /home/alice/project workspace revoke
```

After restoring the ACL, re-enable the workspace:

```sh
picogent --directory /home/alice/project workspace restore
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

No FreeBSD per-user credential-broker service is packaged yet. If OS keyring
storage is selected without a running per-user broker, keyring operations fail
closed; Picogent does not fall back to config-file secrets. Use the config-file
credential backend for unattended runs until a per-user broker service is
installed and enabled.

For details on the OS service and ACL commands, see `daemon(8)`, `rc.subr(8)`,
`getfacl(1)`, and `setfacl(1)` on the installed FreeBSD release.
