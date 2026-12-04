# Garnet web

```sh
# In a separate terminal, if a workspace isn't already mounted:
gn mount s3://bucket/repo /path/to/mount

# From inside a mounted workspace (or use gn -R /path/to/mount web)
gn web

# Browse the workspace catalog without mounting a workspace
gn web --store s3://bucket/repo
# Or a directory-based store:
gn web --store file:///path/to/store
```

By default `gn web` listens on `127.0.0.1` and prints the chosen port. To browse
from another machine, use `gn web --ip 0.0.0.0 --host garnet.example.org --port 3000`
and open `http://garnet.example.org:3000/` (the name must resolve to the server).
`--ip` sets the IPv4 or IPv6 bind address; `--host` sets the hostname accepted by
the browser server. It defaults to the bind address, or loopback for wildcard binds. The browser has no authentication:
anyone who can reach that port can read the repository and submit workspace issue edits.

Use the switcher to the left of the tabs to choose a workspace and a revision
without changing the mount. Hover a workspace or use its right arrow to browse that workspace’s bookmarks in the adjacent pane. The **+** below the workspace list creates an empty workspace from the repository root.
Use ↑/↓ to navigate the filtered rows, → to enter the bookmark pane, ← to return to the workspace, and Enter to select. The fork icon beside each workspace copies that workspace’s current state. Starting from a mount selects its current workspace
and recorded `@`; opening a store directly leaves the selection empty until you choose a workspace.
Use `gn --store URL -W NAME web` to start in a specific workspace, or `gn -W NAME web`
from a mount to override its selection for this command. `--workspace` accepts names and IDs,
including unambiguous prefixes.
If the default revision is missing or
conflicted, select a bookmark explicitly. Code, History, and Issues share the same target syntax:

| Target | Code URL (replace `tree` with `history` or `issues` for the other tabs) |
| --- | --- |
| Workspace working copy | `/tree/<WS-ID>` |
| Workspace bookmark | `/tree/<WS-ID>/<bookmark>` |
| Pinned commit, no workspace | `/tree/<commit-id>` |
| Pinned commit with workspace context | `/tree/<commit-id>?workspace=<WS-ID>` |

File paths follow the target directly: `/tree/<commit-id>/src/main.rs`,
`/tree/<WS-ID>/main/src/main.rs`, or `/tree/<WS-ID>/@/src/main.rs` for the working copy.
The `@` distinguishes a working-copy directory from a bookmark of the same name.
Encode a slash inside a bookmark name as `%2F`, e.g. `feature%2Fui`.
Workspace and bookmark URLs follow their current revisions. A commit URL stays pinned;
**Workspace → Selected commit** adds workspace context without changing the commit or file.
History includes the selected working-copy commit even when it is empty. The **Working Copy** control beside the file breadcrumbs is a muted badge when the displayed commit is the working copy. At another commit, use **Switch** to edit it, **New** to create an empty child, or **Rebase** to move the current change onto it. These actions affect the selected workspace; browsing alone does not take snapshots or reconcile operation heads. Each directory renders its README beneath the file list. Markdown files open in **Preview**; choose **Code** for the highlighted source or the pencil to edit a text file. **Commit changes** saves the file against the displayed workspace and revision. A stale edit leaves the draft open. Markdown file, issue, and comment editors share **Write** and **Rendered preview** tabs; previewing does not save.

Search the selected revision from the header. Choose **Files**, **Issues**, or **Commits** in the sidebar, or type a filter such as `:type: issue :status: open :tag: backend :author: dan.pfrommer timeout`. Filters are highlighted inline and can be edited as ordinary text. Type `:` to see filter types, then type the second colon for value suggestions. Use ↑/↓ and Enter to choose a suggestion. Moving the caret does not open filter help. Multiple tag filters require all listed tags. Quotes preserve literal phrases; slash-delimited patterns enable regex search. File searches support `path:`, `-path:`, and `language:`; commit searches support `author:`, `id:`, and `change:`. Search results link to their immutable revision. File cards show neighboring lines and issue cards show the matching description or comment. Explicit file searches exclude the issue folder. Issue searches use the ordinary file index scoped to that folder.

**Issues** stores each thread as `.issues/<issue-id>.md` at the repository root. Its ID is a [TypeID](https://github.com/jetify-com/typeid) with the `issue_` prefix, for example `issue_01h5fskfskefp8qwnsyz5hj55t`. **All**, **Open**, and **Closed** update the highlighted status filter. In the issue editor, Space turns a tag into a pill; quote multi-word tags. At the bottom of a thread, **Close issue** or **Reopen issue** sits beside **Comment**. Expand **Delete issue** below the editor to confirm deletion. New issues and comments carry the configured jj identity and timestamp. Comments follow the description in display order; each has its own `---`-fenced header (`type: comment`, `author`, `created`, `id`) followed by its Markdown body. Editing a comment preserves its claimed author. The thread uses jj history to show `(edited)` and names the introducing committer or latest editor when their recorded identity differs from the claimed author.

The same threads are available from the CLI without running `gn web`:

```sh
gn issue new --title 'Parser glitch' --body 'Steps to reproduce' --tag backend
gn i ls status:open tag:backend
gn i s <issue-id-prefix>
gn i e <issue-id-prefix> --title 'Parser rejects empty input'
gn i comment <issue-id-prefix> --body 'Confirmed on main'
```

`list`, `show`, `new`, and `edit` have aliases `ls`, `s`, `n`, and `e`. Omit the fields on `new` or `edit` to open the configured editor: the first line is the title, followed by the Markdown description. Use `-r` to select a revision. Writes print the full issue ID and resulting commit ID.

Issue and file edits amend the selected change, preserving its change ID, description, and other files. Local bookmarks and descendant changes follow the rewrite. If the working copy moves, the mount checks out its updated tree. Reload before saving a changed file, a moved bookmark, or a superseded pinned revision.

The CLI supplies a repository session for catalog discovery and scoped jj loaders.
The browser uses jj-lib for all repository access and has no dependency on the
Garnet daemon client or object-store implementation. Topcoat renders the HTML;
its UI button and badge are vendored and adapted to the embedded stylesheet,
so no Node, Tailwind, or Topcoat CLI is needed to build or run Garnet.
