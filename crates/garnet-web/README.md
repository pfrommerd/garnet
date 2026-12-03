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
without changing the mount. Starting from a mount selects its current workspace
and recorded `@`; opening a store directly selects a reachable workspace.
If the default revision is missing or
conflicted, select a bookmark explicitly. Use **History** to open a commit. Drilldown
links pin a commit ID so they don't move with a bookmark or a working copy.
Browsing does not take snapshots or reconcile operation heads.

Search the selected revision from the header. Choose **Files**, **Issues**, or **Commits** in the sidebar, or type a filter such as `type:issue status:open tag:backend author:dan.pfrommer timeout`. Click a pill to remove it. Multiple tag pills require all listed tags. Quotes preserve literal phrases; slash-delimited patterns enable regex search. File searches support `path:`, `-path:`, and `language:`; commit searches support `author:`, `id:`, and `change:`. Search results link to their immutable revision. File cards show neighboring lines and issue cards show the matching description or comment. Explicit file searches exclude the issue folder. Issue searches use the ordinary file index scoped to that folder.

**Issues** stores each thread as a Markdown file under `.issues/`. **All**, **Open**, and **Closed** update the status pill. In the issue editor, Space turns a tag into a pill; quote multi-word tags. At the bottom of a thread, **Close issue** or **Reopen issue** sits beside **Comment**. Expand **Delete issue** below the editor to confirm deletion. New issues and comments carry the configured jj identity and timestamp. Comments follow the description in display order; each has its own `---`-fenced header (`type: comment`, `author`, `created`, `id`) followed by its Markdown body. Editing a comment preserves its claimed author. The thread uses jj history to show `(edited)` and names the introducing committer or latest editor when their recorded identity differs from the claimed author.

The same threads are available from the CLI without running `gn web`:

```sh
gn issue new --title 'Parser glitch' --body 'Steps to reproduce' --tag backend
gn i ls status:open tag:backend
gn i s <issue-id-prefix>
gn i e <issue-id-prefix> --title 'Parser rejects empty input'
gn i comment <issue-id-prefix> --body 'Confirmed on main'
```

`list`, `show`, `new`, and `edit` have aliases `ls`, `s`, `n`, and `e`. Omit the fields on `new` or `edit` to open the configured editor: the first line is the title, followed by the Markdown description. Use `-r` to select a revision. Writes print the full issue ID and resulting commit ID.

Filing against a workspace working copy keeps unrelated checkout changes out of the issue commit. Filing against a local bookmark advances that bookmark. Filing against a pinned commit or remote bookmark creates a child commit and opens that revision, without moving any bookmark. Reload before editing a changed issue or moved bookmark.

The CLI supplies a repository session for catalog discovery and scoped jj loaders.
The browser uses jj-lib for all repository access and has no dependency on the
Garnet daemon client or object-store implementation. Topcoat renders the HTML;
its UI button and badge are vendored and adapted to the embedded stylesheet,
so no Node, Tailwind, or Topcoat CLI is needed to build or run Garnet.
