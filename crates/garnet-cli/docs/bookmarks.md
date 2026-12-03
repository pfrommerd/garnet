# Bookmarks

## Introduction

Bookmarks are named pointers to revisions (just like branches are in Git). You
can move them without affecting the target revision's identity. Bookmarks
automatically move when revisions are rewritten (e.g. by `gn rebase`). You can
pass a bookmark's name to commands that want a revision as argument. For example,
`gn new main` will create a new revision on top of the `main` bookmark. Use
`gn bookmark list` to list bookmarks and `gn bookmark <subcommand>` to create,
move, or delete bookmarks. There is currently no concept of an
active/current/checked-out bookmark.

## Workspace remotes

`gn fetch` and `gn push` exchange bookmark positions between workspaces in the
same Garnet store. Configure mappings in your Garnet TOML configuration. Use
`gn w ls --full` to find the full workspace IDs. For example, replace both ID
placeholders below; `master` is an alias of your choosing:

```toml
[workspace-remotes."CONSUMER_ID".master]
workspace-id = "SOURCE_ID"
bookmarks = { main = "@", foo = "release" }
```

`main@master` records the source workspace's last **recorded working-copy
commit**. `foo@master` records its local `release` bookmark. Neither lookup
uses the workspace's display name.

```sh
gn fetch                         # all configured workspace remotes
gn fetch --remote master         # only master
gn fetch --remote master -b foo  # only foo@master
gn push --remote master -b foo   # local foo -> release in the source workspace
```

Fetch does not move local bookmarks or rebase commits. Push checks the
destination against its last fetched position, then records the successful
push locally. Without `-b`, push selects tracked bookmarks with writable
mappings. A working-copy mapping (`@`) is fetch-only. Use `gn git fetch` and
`gn git push` for external Git endpoints.

## Mapping to Git branches

Garnet maps bookmarks to Git branches. For example:

```sh
gn git fetch --remote /path/to/project.git
gn git push --remote /path/to/project.git --bookmark main
```

## Remotes and tracked bookmarks

Fetch imports each branch as a tracked bookmark. Garnet remembers the last seen
position separately for each Git URL or local path, so fetching one repository
does not forget branches from another. Use `gn bookmark list --all-remotes` to
see the endpoint-specific tracking labels (`url-…`). Use the Git URL or path,
not that label, for `gn git fetch --remote` and `gn git push --remote`.

A push updates tracked bookmarks by default. Pass `--bookmark NAME` to select a
bookmark explicitly or `--all` to include new ones. The local bookmark is the
desired position; its remote bookmark is the last position seen at that endpoint.

## Bookmark updates

Currently Garnet automatically updates local bookmarks when these conditions are
met:

 * When a commit has been rewritten (e.g, when you rebase) bookmarks and the
   working-copy will move along with it.
 * When a commit has been abandoned, all associated bookmarks will be deleted.

You could describe the updates as following along the change-id of the
current bookmark commit, even if it isn't entirely accurate.

## Pushing bookmarks: Safety checks

Before `gn git push` actually moves, creates, or deletes a remote bookmark, it
makes several safety checks.

1. `gn` will contact the remote and check that the actual state of the remote
   bookmark matches `gn`'s record of its last known position. If there is a
   conflict, `gn` will refuse to push the bookmark. In this case, you need to run
   `gn git fetch --remote <URL>` and resolve the resulting bookmark
   conflict. Then, you can try `gn git push --remote <URL>` again.

   If you are familiar with Git, this makes `gn git push` similar to `git
   push --force-with-lease`.

   There are a few cases where `gn git push` will succeed even though the remote
   bookmark is in an unexpected location. These are the cases where `gn git fetch`
   would not create a bookmark conflict and would not move the local bookmark, e.g.
   if the unexpected location is identical to the local position of the bookmark.

2. The local bookmark must not be [conflicted](#conflicts). If it is, you would
   need to use `gn bookmark move`, for example, to resolve the conflict.

   This makes `gn git push` safe even if `gn git fetch` is performed on a timer
   in the background (this situation is a known issue[^known-issue] with some
   forms of `git push --force-with-lease`). If the bookmark moves on a remote in a
   problematic way, `gn git fetch` will create a conflict. This should ensure
   that the user becomes aware of the conflict before they can `gn git push` and
   override the bookmark on the remote.

3. If the remote bookmark already exists on the remote, it must be
   [tracked](#remotes-and-tracked-bookmarks).

[^known-issue]: See "A general note on safety" in
    <https://git-scm.com/docs/git-push#Documentation/git-push.txt---no-force-with-lease>

## Conflicts

Bookmarks can end up in a conflicted state. When that happens, `gn status` will
include information about the conflicted bookmarks (and instructions for how to
mitigate it). `gn bookmark list` will have details. `gn log` will show the bookmark
name with a double question mark suffix (e.g. `main??`) on each of the
conflicted bookmark's potential target revisions. Using the bookmark name to look up
a revision will resolve to all potential targets. That means that `gn new main`
will error out, complaining that the revset resolved to multiple revisions.

Both local bookmarks (e.g. `main`) and the remote bookmark (e.g. `main@origin`) can
have conflicts. Both can end up in that state if concurrent operations were run
in the repo. The local bookmark more typically becomes conflicted because it was
updated both locally and on a remote.

To resolve a conflicted state in a local bookmark (e.g. `main`), you can move the
bookmark to the desired target with `gn bookmark move`. You may want to first either
merge the conflicted targets with `gn new` (e.g. `gn new main`), or you may want to
rebase one side on top of the other with `gn rebase`.

To resolve a conflicted state in a remote bookmark (e.g. `main@origin`), simply
pull from the remote (e.g. `gn git fetch`). The conflict resolution will also
propagate to the local bookmark (which was presumably also conflicted).

## Ease of use

The use of bookmarks is frequent in some workflows, for example, when
interacting with Git repositories containing branches. To this end,
one-letter shortcuts have been implemented, both for the `gn bookmark`
command itself through an alias (as `gn b`), and for its subcommands.
For example, `gn bookmark create BOOKMARK-NAME -r@` can be abbreviated as
`gn b c BOOKMARK-NAME -r@`.

[colocated-workspaces]: git-compatibility.md#colocated-jujutsugit-workspaces
