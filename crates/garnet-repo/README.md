# Garnet repository and workspace access

A repository owns its immutable objects and operation graph. Each workspace has a
16-byte ID written in jj’s reverse-hex ChangeId format (32 digits, `k`–`z`). The
ID is the key in `workspaces/<id>/op_heads/`; `workspaces/<id>/info` stores the
display name and UTC creation time in a versioned rkyv record. New name-to-ID
reservations are stored at `workspaces/by-name/<name>` in the owning provider.
jj's internal working-copy name is `default` in each log. An unopened workspace
does not need a local checkout path. Older name-keyed workspaces are not migrated.

`Repository` and `Workspace` in this crate compose jj's store traits. The
object-store implementation is in `garnet-store` and takes a configured
`Arc<S>` where `S: MappableObjectStore`. The `repo_loader` adapter
provides jj with an optional checkout path but never uses paths to discover or
open workspaces.

## Switching and workspace providers

Run `gn mount <STORE_URL> <MOUNT_POINT>` in one terminal. The mount starts
empty, with only its control socket. In another terminal, from the mount:

```sh
gn w ls
gn w create live           # fork trunk and attach here
gn w fork another          # fork live without switching
gn w switch ano            # unambiguous name or ID prefix
gn w fork local/experiment # keep the new workspace head in the secondary provider
gn w switch local/exp
gn w abandon               # abandon local/experiment; the mount is empty again
gn w switch live
```

`switch` selects an existing workspace without replacing the mount. The optional
`--store <URL>` selects a different repository. With `--revision`, the mounted
files show that commit read-only; no shared working-copy commit moves. Without
it the mount follows the target's recorded `@`. If a target has genuinely
divergent operation heads, resolve them before switching.

`workspace list` reports ID, display name, and reachability for both live and
local workspaces, whichever workspace is mounted. It attempts to list the live
store on demand; on failure or timeout it shows cached live entries as
`unreachable`. `@` marks the mounted workspace. The highlighted part of a
short ID is enough to select it; `--full` prints full IDs. Exact names take
precedence over prefix matches. Use an ID if multiple workspaces share a name.

`fork NAME` defaults to the mounted workspace; `--from TARGET` selects a
different source. `abandon [TARGET]` unregisters a workspace without deleting
its stored history. Abandoning the current workspace leaves the mount empty.

Names starting with `local/` route to a secondary workspace provider. For
example, `foo` and `local/foo` can coexist. Both read and write commits, files,
trees and operations in the primary repository; only their workspace metadata,
name indexes and head logs are stored separately. Local workspaces therefore
still need access to the primary repository.

By default the secondary store is private to the running daemon and its heads
are lost when it stops. For persistent heads use, for example:

```sh
gn mount s3://team/repo ./mnt --local s3://my-bucket/garnet-heads
```

Mounts using the same primary URL and secondary URL see the same local workspaces.
The secondary store keeps a separate namespace for each primary repository URL.

## Head notifications

Local filesystem stores use filesystem events; in-process memory stores use
broadcast notifications. The daemon subscribes before its initial head read,
and reads heads on events or after reconnecting, never periodically.

For S3, set `GARNET_HEAD_FEED_SOCKET` to the Unix socket of an external
notification relay. Each connection sends one line:

```text
watch s3://bucket/repo-prefix workspaces/<WORKSPACE_ID>/op_heads/
```

The second path is relative to the repository prefix. The relay must reply
`ready` only after registering the subscription, then send `changed` or `resync`
lines. Each subscriber needs its own delivery of matching events. Closing a
connection prompts Garnet to reconnect and re-read the heads after registration.
Garnet does not provision the relay or S3 notifications. Without a relay,
S3 mounts do not automatically follow foreign changes, and never fall back to
polling.
