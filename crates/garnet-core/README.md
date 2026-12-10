# Garnet repository and workspace access

A repository owns its immutable objects and operation graph. Each workspace has a
16-byte ID written in uppercase reverse hex (32 digits, `K`–`Z`). The
ID is the key in `workspaces/<id>/op_heads/`; `workspaces/<id>/info` stores the
display name and UTC creation time in a versioned rkyv record. New name-to-ID
reservations are stored under `workspaces/by-name/` in the owning provider. Names can contain slash-separated segments (for example, `team/api`). Each name is encoded as one key component, so `team` and `team/api` can coexist. Use the original name with `-W`, including its slashes.
jj's internal working-copy name is `default` in each log. An unopened workspace
does not need a local checkout path. Older name-keyed workspaces are not migrated.

`Repository` and `Workspace` in this crate compose jj's store traits. The
object-store implementation is in `garnet-store` and takes a configured
`Arc<S>` where `S: MappableObjectStore`. The `repo_loader` adapter
provides jj with an optional checkout path but never uses paths to discover or
open workspaces.

Commands use the session's repository for workspace catalog operations.
Only `gn workspace switch` needs mount controls; it cannot be used with `-S`.
Workspaces share jj stores but have independent operation heads. On a
mount, object and operation I/O, catalog operations, commit aliases and index
maintenance all use the session's socket. Graph queries run against private
index snapshots supplied by the daemon. The CLI needs neither the backing
store URL nor access to the daemon's state directory.

Use `gn -S <URL>` (or `gn --store <URL>`) for direct store access without a
daemon. `gn workspace create demo -S file:///path/to/store` creates a workspace
with an empty working-copy commit above the root. A store with exactly one
reachable entry can be opened directly at that workspace. There is no
filesystem checkout to snapshot or update.
Use `-R <mount-path>` instead to target a mounted workspace.

Use `file:///path/to/repo.gndb` to keep repository objects in a single redb
database instead of a directory. Garnet opens it in `MultiWriter` mode so the
CLI and a mount daemon can use it concurrently on a local filesystem. Garnet
keeps workspace locks and change notifications in a sibling `repo.gndb.coord`
directory; local indexes and caches remain separate. Existing directory stores
are not converted automatically.

Workspace remotes map local aliases to full workspace IDs. See
[workspace bookmarks](../garnet-cli/docs/bookmarks.md#workspace-remotes).
There is no repository-wide trunk head. Before upgrading an old store, use
the old client to create a named workspace from any trunk head you want to
keep accessible. Existing named workspace heads keep their IDs and storage paths.

Git transport and scratch Git objects stay on the client. Import writes files,
symlinks, trees and commits using jj's `Store`. A commit must serialize back
to its original Git bytes before its mapping is published. For example, a
non-UTF-8 message is rejected with the source commit ID. A failed fetch does
not advance bookmarks.

Fetch preserves the Git author and both Git timestamps, including their time
zone offsets. The native committer uses the importing user's name and email,
and the native record is signed with the configured signing backend/key.
The signature covers the flat `git-committer`, optional `git-signature`, and
`git-extra-metadata` fields. These preserve the exact committer line, opaque
Git signature (without verification), and details such as `-0000`, folded
headers and header order. Rewriting a commit does not copy these fields.

Push selects a Git object per destination. If the commit without a Garnet
signature header exists there, push uses its SHA, including any original Git
signature. Otherwise it adds `garnet-signature-v1` with only the hex-encoded
native signature. Adding a header or changing a parent changes the SHA, so
this new object cannot carry the old Git signature. A network push checks
objects reachable from advertised refs; servers need not expose unreachable
objects. Push leases remember the exact SHA observed for each remote branch;
fetch again if the client lease cache was deleted.

The native signature signs Garnet bytes, not Git bytes. A fresh import of an
exported commit signs a new native record rather than treating the exported
signature as proof about that new record. Native IDs need not match across
independent imports.

## Switching and workspace providers

Run `gn -S <STORE_URL> mount <PATH>` in one terminal. The mount starts
empty, with only its control socket. Add `-W <workspace>` to start with an
existing workspace selected. From an existing mount (or with `-R <mount>`),
`gn mount <PATH>` uses that mount's store and selected workspace.
In another terminal, from the mount:

```sh
gn w l
gn w create live           # start at the root; the mount stays empty
gn w switch live           # attach here
gn w fork another          # fork live without switching
gn w switch ano            # unambiguous name or ID prefix
gn w fork local/experiment # keep the new workspace head in the secondary provider
gn w switch local/exp
gn w abandon               # abandon local/experiment; the mount is empty again
gn w switch live
```

`switch` selects an existing workspace without replacing the mount. The optional
`--target-store <URL>` selects a different repository for the mount. With `--revision`, the mounted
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
gn -S s3://team/repo mount ./mnt --local s3://my-bucket/garnet-heads
```

Mounts using the same primary URL and secondary URL see the same local workspaces.
The secondary store keeps a separate namespace for each primary repository URL.

## Ignored build files

`garnet-fuse` reads `.gitignore` in the checkout, including rules in nested
directories. For Cargo, add `/target/` to the root `.gitignore` before the
first build. New build artifacts stay readable and writable in the mount,
but are not snapshotted and disappear when it unmounts. Already tracked
files stay tracked.

To keep build artifacts between mounts, put Cargo's target directory on the
host instead, for example `CARGO_TARGET_DIR="$HOME/.cache/gnx-target" cargo build`.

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
