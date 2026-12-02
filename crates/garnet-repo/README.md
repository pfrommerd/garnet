# Garnet repository and workspace access

A repository owns its immutable objects and operation graph. Each workspace has a
16-byte ID written in jj’s reverse-hex ChangeId format (32 digits, `k`–`z`). The
ID is the key in `workspaces/<id>/op_heads/`; `workspaces/<id>/info` stores the
display name and UTC creation time in a versioned rkyv record.
jj's internal working-copy name is `default` in each log. An unopened workspace
does not need a local checkout path. Older name-keyed workspaces are not migrated.

`Repository` and `Workspace` in this crate compose jj's store traits. The
object-store implementation is in `garnet-store` and takes a configured
`Arc<S>` where `S: MappableObjectStore`. The `repo_loader` adapter
provides jj with an optional checkout path but never uses paths to discover or
open workspaces.

## Switching and offline forks

Run `garnet mount <STORE_URL> <MOUNT_POINT> --workspace live` in one terminal.
In another terminal, from the mount:

```sh
garnet workspace list
garnet workspace switch another
garnet workspace switch another --revision <FULL_COMMIT_ID>
garnet workspace switch live
garnet workspace fork-local offline
garnet workspace switch offline
```

`switch` selects an existing workspace without replacing the mount. The optional
`--store <URL>` selects a different repository. With `--revision`, the mounted
files show that commit read-only; no shared working-copy commit moves. Without
it the mount follows the target's recorded `@`. If a target has genuinely
divergent operation heads, resolve them before switching.

`workspace list` reports ID, display name, and reachability for both live and
local workspaces, whichever workspace is mounted. It attempts to list the live
store on demand; on failure or timeout it shows cached live entries as
`unreachable`. Use the full ID when multiple entries have the same name.

An offline fork is a workspace in the same repository. Opening it selects its
local head log and directs jj writes to its local replica. The mount keeps the
same repository as its `RawBackend`: it can map a blob by content ID from an
opened replica or from the live store, without a workspace or commit argument.

`fork-local` copies the repository's immutable object data and verifies the
checkout before making the fork available. It copies the whole object namespace
in this implementation; allow enough time and disk space. A fork's heads and
new objects are local. Going back to `live` does not publish offline work.
Tracked FUSE files are still read-only; repository reads, diffs, and command-line
metadata changes work offline. There is no fork publish command yet.

The fork survives a daemon restart. If you used `--state-dir /path/to/state`,
you can mount it without connecting to the original store with
`garnet mount file:///path/to/state/offline/<WORKSPACE_ID>/objects /path/to/mount --workspace <WORKSPACE_ID>`.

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
