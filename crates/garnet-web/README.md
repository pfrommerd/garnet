# Garnet web

```sh
# In a separate terminal, if a workspace isn't already mounted:
gn -S s3://bucket/repo mount /path/to/mount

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

`gn web` pre-highlights eligible source views, commit diffs, and saved Markdown
fences (including README previews and issues). Warm results are reused by content
and language. The server gives new highlighting work a 5 ms wait budget per
response and adds at most 16 KiB of syntax tags. Busy workers, inputs over
128 KiB, and content that doesn't fit the budget use the existing browser worker.
Draft previews and search results still highlight in the browser. Without
JavaScript, fallback content remains readable as plain code. Start with
`GARNET_WEB_PREHIGHLIGHT=0 gn web` to use only the browser worker.

Use the switcher to the left of the tabs to choose a workspace and a revision
without changing the mount. Hover a workspace or use its right arrow to browse that workspace’s bookmarks in the adjacent pane. The **+** below the workspace list creates an empty workspace from the repository root.
Each pane shows up to nine entries and preloads the next nine as you scroll. Filtering searches the full list, including entries you haven’t scrolled to yet.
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

**Agents** uses the same target syntax with `/agents`. Each immediate directory
under `.agents/` defines one profile, with the directory name as its exact,
case-sensitive username. For example, `.agents/release-bot/info.kdl` contains:

```kdl
name "Release Bot"
email "releases@example.org"
kind "machine"
```

`name` and `email` are required; `kind` can be omitted or set to `human` or
`machine`. Invalid or conflicted profiles are omitted. Profiles are self-declared
repository data visible to anyone who can browse the revision; they don't grant
access or configure anything that Garnet executes.

Use **Create Agent** on a workspace revision to create `info.kdl` from the web.

Add an optional `icon.png` beside `info.kdl` (at most 256 KiB and 512 × 512 pixels,
not animated). `/agent/<commit-id>/<username>/icon` serves it from that revision
or returns the built-in PNG placeholder if the icon is missing or unusable.
Unknown usernames return `404`.

From the CLI, use `gn agents` (or `gn a`) to list profiles and
`gn agents show <username>` to look up one profile. Use `-r` to select a revision.

History, Browse, commit pages, and a change's version list use the selected
revision's roster for commit attribution. Use **Select** in History or on a
commit page to change the revision in the header without leaving the page or
changing the working copy. Press it again to restore the previous commit or
bookmark. A commit page lists every author and
the committer on separate rows, followed by the number of changed files and the
lines added and removed against the selected parent. Below it, a tree of only
the changed paths sits beside every changed file's unified diff, and clicking a
file in the tree jumps to its diff; directories
with a single changed child are shown as one node, such as `src/foo/bar`.
Authors and co-authors are matched by unique email, ignoring ASCII case.
Co-authors come from `Co-authored-by: Name <email>` trailers and Garnet's native
author credits. Edit `info.kdl` to add a `signing-key "<OpenSSH public key>"`
node for each signing key. A valid SSH commit signature attributes the signer
only if its key belongs to exactly one profile; otherwise the commit is shown as
committed by `unknown`, whatever committer it records. Unmatched authors use
their recorded names. Both get a placeholder icon.

File paths follow the target directly: `/tree/<commit-id>/src/main.rs`,
`/tree/<WS-ID>/main/src/main.rs`, or `/tree/<WS-ID>/@/src/main.rs` for the working copy.
The `@` distinguishes a working-copy directory from a bookmark of the same name.
Encode a slash inside a bookmark name as `%2F`, e.g. `feature%2Fui`.
Workspace and bookmark URLs follow their current revisions. A commit URL stays pinned;
**Workspace → Selected commit** adds workspace context without changing the commit or file.
History includes the selected working-copy commit even when it is empty. When viewing the current working copy, open **Working Copy** beside the file breadcrumbs and choose **Start a fresh commit here** to start an empty child commit. At another commit, the **Make Working Copy** menu offers **Switch** to edit it, **Start a fresh commit here** to create an empty child, or **Rebase** to move the current change onto it. These actions affect the selected workspace; browsing alone does not take snapshots or reconcile operation heads. Each directory renders its README beneath the file list. Markdown files open in **Preview**; choose **Code** for the highlighted source or the pencil to edit a text file. **Save Changes** saves the file against the displayed workspace and revision. File previews, diffs, Markdown fences, and the live editor all use Arborium in a local Web Worker. The server sends escaped plain code first, so line links and diffs work without JavaScript. The browser highlights each source version with multiline context and paints rows near the viewport. **Create new file** at the bottom of a directory opens an unsaved draft; naming the file selects its language. Use a row’s **⋯** menu to rename or delete a file or directory. Directory deletion includes its contents. A stale edit leaves the draft open. Markdown file, issue, and comment editors share **Write** and **Rendered preview** tabs; previews are rendered in the browser using the same Markdown renderer as saved pages. Draft text is not sent when typing or switching tabs.

Building `garnet-web` requires Node.js 18+ with npm and the Rust `wasm32-unknown-unknown` target (`rustup target add wasm32-unknown-unknown` with rustup). If your Rust distribution uses an external WASM linker (as in the Nix jail), put LLVM's `lld` on `PATH`. Run `cargo build -p garnet-web` from the workspace root. Cargo installs the locked npm dependencies, builds the Markdown preview and bundles the editor under its `OUT_DIR/browser/`. Changes to the inputs trigger a rebuild. The server embeds the resulting assets and needs neither npm nor a CDN at runtime. To test the generated preview, run `npm test` in that build's `OUT_DIR/browser/`.

Search the selected revision from the header. Use **Revisions** in the sidebar to apply a revset, or type `:in: "::@"` in the search box to search the working copy and its ancestors. Clear the field or remove the filter to restore the default scope. Choose **Files**, **Issues**, or **Commits** in the sidebar, or type a filter such as `:type: issue :status: open :tag: backend :author: dan.pfrommer timeout`. Filters are highlighted inline and can be edited as ordinary text. Type `:` to see filter types, then type the second colon for value suggestions. Use ↑/↓ and Enter to choose a suggestion. Moving the caret does not open filter help. Multiple tag filters require all listed tags. Quotes preserve literal phrases; slash-delimited patterns enable regex search. File searches support `path:`, `-path:`, and `language:`; commit searches support `author:`, `id:`, and `change:`. Search results link to their immutable revision. Matches in the same file share one card: each match is shown in the source viewer with two lines above and below, syntax highlighted, and nearby excerpts are merged; and issue cards show the matching description or comment. Explicit file searches exclude the issue folder. Issue searches use the ordinary file index scoped to that folder.

**Issues** stores each issue description as `.issues/<issue-id>/info.md` at the repository root. The old `.issues/<issue-id>.md` layout is no longer read; move each description to `info.md` inside its issue directory. Its ID is a [TypeID](https://github.com/jetify-com/typeid) with the `issue_` prefix, for example `issue_01h5fskfskefp8qwnsyz5hj55t`. **All**, **Open**, and **Closed** update the highlighted status filter. In the issue editor, Space turns a tag into a pill; quote multi-word tags. At the bottom of a thread, **Close issue** or **Reopen issue** sits beside **Comment**. New issues and comments carry the configured jj identity and timestamp. Each comment lives in `.issues/<issue-id>/<comment-id>.md`, with `author` and `created` in leading frontmatter followed by the Markdown body. Comment IDs use the `comment_` TypeID prefix and remain stable across edits. Threads display comments in TypeID order. Editing a comment preserves its claimed author. The thread uses jj history to show `(edited)` and names the introducing committer or latest editor when their recorded identity differs from the claimed author.

The same threads are available from the CLI without running `gn web`:

```sh
gn issue new --title 'Parser glitch' --body 'Steps to reproduce' --tag backend
gn i l status:open tag:backend
gn i s <issue-id-prefix>
gn i e <issue-id-prefix> --title 'Parser rejects empty input'
gn i comment <issue-id-prefix> --body 'Confirmed on main'
```

`list`, `show`, `new`, and `edit` have aliases `l`, `s`, `n`, and `e`. Omit the fields on `new` or `edit` to open the configured editor: the first line is the title, followed by the Markdown description. Use `-r` to select a revision. Writes print the full issue ID and resulting commit ID.

Issue and file edits amend the selected change, preserving its change ID, description, and other files. Local bookmarks and descendant changes follow the rewrite. If the working copy moves, the mount checks out its updated tree. Reload before saving a changed file, a moved bookmark, or a superseded pinned revision.

The CLI supplies a repository session for catalog discovery and scoped jj loaders.
The browser uses jj-lib for all repository access and has no dependency on the
Garnet daemon client or object-store implementation. Topcoat renders the HTML;
its UI button and badge are vendored and adapted to the embedded stylesheet,
so no Node, Tailwind, or Topcoat CLI is needed to build or run Garnet.

### Path history and mounted file times

For new native commits, every content-tree term has a signed last-change directory. The file browser shows when the **path** last changed; the mount uses the originating commit’s timestamp for the **contents**. Renaming an unchanged file (or a directory containing it) therefore changes the web row without resetting its mounted mtime. A permission-only edit also preserves the content timestamp. For Git imports the displayed time comes from the original Git committer, not the importer's signing time. For imported snapshots, moves are identified by unambiguous disappearing/appearing values; copies and ambiguous matches start a new origin.

```sh
gn file last-change -r master crates/core/main.rs            # path origin commit ID
gn file last-change --content -r master crates/core/main.rs  # content origin commit ID
```

V1 commits keep their IDs and signatures and use the historical lookup. To benchmark indexed reads of existing Git history, import it into a **fresh Garnet store**: fetching into a store that already has aliases for those commits will reuse them.

### Benchmark ripgrep tree navigation

Start `gn web` against a store containing ripgrep and copy the root URL for its `master` bookmark. With Chromium installed, run from the repository root:

```sh
# Isolated benchmark dependency; no change to the browser asset bundle.
npm install --prefix /tmp/tree-bench playwright-core@1.65.2
NODE_PATH=/tmp/tree-bench/node_modules CHROME=/path/to/chromium \
  node crates/garnet-web/browser/bench-tree.cjs http://127.0.0.1:PORT/tree/WORKSPACE/master
```

The script opens directory and file URLs in headless Chromium and clicks a previously closed sidebar folder on a fresh file page each round. Each full navigation starts from a blank page so tearing down the previous file does not skew its successor. It reports request-to-first-byte, body transfer, HTML size, and navigation-to-first-contentful-paint (click-to-DOM-update for the fragment). Page paint can overlap transfer; the columns are not additive. One warm-up round is discarded; `RUNS` defaults to 10. Record the build profile, ripgrep revision, and store transport when comparing runs.

Measured with ripgrep `3e85c6c1` (2,414 imported commits), the debug web binary, local `file://` storage, and ten warm Chromium navigations. The v1 column uses the ancestry-walk fallback; the v2 column uses a fresh import with signed history trees. Times are medians in milliseconds:

| Page | V1 first byte | V2 first byte | V1 first paint | V2 first paint |
| --- | ---: | ---: | ---: | ---: |
| Root directory | 1,325 | 25 | 1,368 | 52 |
| `crates/core/flags/` | 166 | 18 | 200 | 44 |
| `crates/core/flags/defs.rs` | 202 | 202 | 392 | 392 |

With syntax highlighting subsequently moved to the browser worker, `defs.rs` on the same indexed fixture took **34 ms** to first byte and **172 ms** to first paint (894 KiB of HTML, down from 1,254 KiB). First paint measures when code becomes visible, not when coloring completes.

For controlled comparisons, use a **disposable clone and benchmark store**. From a clean ripgrep Git clone with a configured Git identity:

```sh
git branch bench-root "$(git commit-tree 'master^{tree}' -m 'Identical tree without history')"
git switch -c bench-plain bench-root
cp crates/core/flags/defs.rs crates/core/flags/defs.txt
git add crates/core/flags/defs.txt
git commit -m 'Identical source without Rust highlighting'
gn -S "$BENCH_STORE" -W "$BENCH_WORKSPACE" git fetch --remote "$PWD"
```

Re-run the browser command with `SNAPSHOT=bench-root PLAIN=bench-plain`. Comparing `master` and `bench-root` holds the directory contents and README constant while removing ancestry; comparing `defs.rs` and `defs.txt` on `bench-plain` holds source bytes, line count, and workspace constant while changing syntax detection.

### Server-side highlighting comparison

For an A/B comparison, start one server normally and a second with
`GARNET_WEB_PREHIGHLIGHT=0` against the same store. A local debug-build run on the
same ripgrep revision used a synthetic commit adding 128 short Rust files and a
Markdown page with 24 Rust fences. The values below are **worker only → server
with worker fallback**, in milliseconds except for the HTML column. Time to
first byte is p95 over 48 warm requests sent in batches of eight, and browser
values are medians over six warm Chromium navigations per mode.

| View | First byte (p95) | First paint | First frame with visible code color | HTML (KiB) |
| --- | ---: | ---: | ---: | ---: |
| `logger.rs` | 3.1 → 2.8 | 28 → 28 | 152 → 21 | 33 → 35 |
| `defs.rs` (worker fallback) | 15.4 → 15.9 | 132 → 132 | 611 → 610 | 891 → 891 |
| Wide commit diff | 19.1 → 21.5 | 164 → 156 | 286 → 186 | 730 → 737 |
| Markdown with 24 fences | 3.7 → 9.4 | 36 → 40 | 172 → 26 | 100 → 114 |

The Markdown tail was slower despite earlier color. Cold requests can return
plain HTML while parsing warms the cache; large inputs need not warm it at all.
