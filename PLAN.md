# Garnet: a cloud-backed jj backend with a FUSE mount

Status: in progress. Phases 0 and 1 are implemented; see the checkboxes below.

## Goal

A jujutsu (jj) backend whose source of truth is an S3-style object store, with
CitC-style workspaces: any machine can `gn mount` a workspace by id and get an
instant, lazily fetched working copy that is continuously snapshotted back to
the store. Several clients can mount and edit the same workspace at once. The
design must scale to millions of commits and files, and must sync to and from
a git remote for archival and restoration.

## Decisions made

| Topic | Decision |
|---|---|
| Storage abstraction | `object_store` crate (`Arc<dyn ObjectStore>`); S3 in production, tempdir or in-memory in tests |
| Object ids | Native 32-byte BLAKE3 IDs; external commit IDs are aliases. A fresh store is required for the BLAKE3 format. |
| Operation log | Shared immutable operation graph with one head set per Garnet workspace ID |
| Sharing between workspaces | Workspace-ID mappings exposed as jj remote bookmarks, with explicit fetch and push |
| Same workspace on several clients | Each mount subscribes to changes in that workspace’s heads; no periodic head listings |
| FUSE layer | jj-fuse callbacks adapted into a library, on `fractal-fuse` only (io_uring; Linux 6.14+, `fuse.enable_uring=Y`); no fallback |
| Git sync | Gitoxide object access and fetch; system Git for remote push |
| CLI | Our own binary: `jj-cli` 0.47.1 ported into `garnet-cli` (Apache-2.0), with the `gn` subcommands and store factories built in |
| jj version | Upstream `jj-lib` 0.47.x from crates.io; `jj-cli` is forked at 0.47.1; no dependency on the jj-fuse fork |
| Mount tests | Run inside the development sandbox, which now exposes `/dev/fuse` |
| Working copy | Always a mount. There is no on-disk working copy and no command that creates one |
| CLI command set | jj's commands minus anything that needs files on local disk or jj's own git backend: no `run`, `file edit`, `sparse`, `git`, `gerrit`, external diff editors, directory-mode diff tools, or multi-workspace management |
| State directory | `.gn` at the workspace root, not `.jj`; it holds the daemon socket, and `garnet-api` has the workspace loader that connects to it, on stock `jj-lib` |
| Daemon socket | `<mount>/.gn/daemon.sock`, inside the mounted filesystem itself |
| Daemon protocol | tarpc with length-delimited bincode frames over the Unix socket. The RPC clients implement jj’s store interfaces. |
| Permissions | `.owner` files per directory, KDL, listing SSH signing keys with `read`, `write`, `create` and `own`. Each file grants or restricts relative to its parent. Checking is the job of store implementations that wrap the low-level stores; the object-store-backed stores do not check |
| Agents and permissions | Signing keys stay the only principal that is checked. An agent is a name for a set of keys, listed in `.agents/<username>/keys.kdl`; `.owner` files may name an agent instead of a key. Changing a `keys.kdl` needs `own` |

## Background findings

- jj-fuse (https://github.com/Ralith/jj-fuse) is a single-binary crate
  (`src/main.rs`, ~50 KB) licensed MIT/Apache-2.0/Zlib. It pins a one-commit
  fork of jj from May 2026 that adds `Backend::get_file_metadata`; upstream
  does not have that method and has since split jj-lib into several crates.
- jj-fuse limitations to fix in the port:
  - every `write()` rewrites the whole file as a new blob;
  - every `read()` at an offset streams from byte 0;
  - every close/flush/mkdir/unlink commits a jj transaction;
  - no `setattr` (chmod, ftruncate), no mtimes;
  - no conflicted trees;
  - all created files go into the repo (no ignore handling);
  - it never notices when another process moves `@`;
  - attribute TTL is 60 s with no invalidation.
- `fractal-fuse` 0.6 provides `FuseNotifier` (`inval_entry`, inode
  invalidation), which shared workspaces need.
- Stock `jj git` commands only work with jj's built-in git backend, and
  upstream jj shells out to `git` for push/fetch (it dropped libgit2).
- `git2` 0.21 has an `unstable-sha256` feature and `Odb::new_ext(ObjectFormat)`.
- The sandbox has `/dev/fuse` and `fusermount3`. `/sys/module` is not visible
  inside it, so whether `fuse.enable_uring` is on is still unverified.

## Architecture

### Crates

| Crate | Role |
|---|---|
| `garnet-repo` | Repository/workspace interfaces and generic jj `RepoLoader` adapter |
| `garnet-store` | `S3Backend` and `S3OpStore` implement jj’s backend and operation store. Owns object formats, packs and mmap cache; provides ranged file reads to FUSE. |
| `garnet-acl` | `.owner` file parsing and evaluation, signing keys and commit signatures. No I/O, no enforcement |
| `garnet-agents` | Agent profiles under `.agents/<username>/` (`info.kdl`, `icon.png`), read from a revision. Planned: `keys.kdl`, and the username-to-keys map that `garnet-acl` evaluates agent subjects against |
| `garnet-git` | translates between SHA-1 or SHA-256 Git and native objects; fetch/import and push |
| `garnet-fuse` | Filesystem core plus the `fractal-fuse` io_uring binding. The core is a tree of inodes over the checked-out tree; written contents sit in sparse scratch files until a snapshot uploads them. Reconciling concurrent edits from several mounts is still planned |
| `garnet-api` | tarpc service, serde wire types, and the client-side jj store and workspace implementations. |
| `garnet-daemon` | Library: opens the workspace from the store, runs the filesystem through `garnet-fuse`, serves `garnet-api` on the socket |
| `garnet-cli` | The `gn` binary (forked `jj-cli`); `gn mount` runs the daemon library, and other workspace commands connect through `garnet-api` |

### Store layout

```
<prefix>/
  content/<aa>/<rest>                 standalone records or manifests
  packs/data/<aa>/<rest>              capped immutable packs, mapped whole
  packs/index/<nibble>/<run-id>       id -> (pack, offset, len, type, Git size)
  chunks/<aa>/<rest>                  independently addressed raw shards
  blob-index/<aa>/<rest>              immutable AVL nodes indexing CDC chunks
  ops/operations/<aa>/<rest>          rkyv operations (content-addressed, repo-wide)
  ops/views/<aa>/<rest>               rkyv views (content-addressed, repo-wide)
  graph/segments/<hash>               jj commit-graph index segments (immutable, shared)
  graph/ops/<op-id>                   per-operation index pointers
  workspaces/<ws-id>/op_heads/<op-id> operation heads for one workspace
  workspaces/<ws-id>/info             rkyv display name and creation time (IDs use jj reverse hex)
  workspaces/by-name/<name>             name-to-ID lookup for live workspaces
  refs/<provider>/<format>/<key>      immutable forward alias → native commit ID
  refs/<provider>/of/<id>/<format>    lazy reverse alias → provider key
```

### Objects and ids

- Commit IDs hash the versioned native encoding, including ordered parents, tree
  merge terms and labels, change ID, identities, message bytes, ordered extension
  headers and required native signature. In v2 each ordered root term is a
  (content-tree ID, history-tree reference) pair. Garnet signatures cover the unsigned native record;
  imported Git signatures are separate, opaque metadata.
- Content directories and history directories are name-sorted trees of immutable
  `GND2` pages under `content/tree/` and `content/history/`, respectively. The
  root is an ordinary page. Branches route by first filename and carry subtree
  entry counts for pagination. In a single pass over sorted rows, the writer
  keeps one unfinished page per level. Completed pages feed their links up to
  the next level. Cuts use a rolling hash over eight level-specific filename
  tokens (child first names above the leaves), subject to entry-count and byte bounds;
  changing only a value cannot move a boundary. Leaves interleave literal rows
  with `(old leaf ID, start ordinal, count)` extents. A leaf is written in full
  when a patch would not save bytes or would exceed eight patch hops. Page
  IDs hash length-framed resolved names and values in separate content and
  history domains, followed by the final row count. No count is needed up front.
  Patching and checkpointing preserve identity. The format requires a fresh import.
  Callers can look up a name or request an ordinal range. jj's full-tree API
  still assembles the whole logical listing when requested.
- Each history entry stores two origins: the commit that changed
  this path (web), and the commit that changed its contents (FUSE mtime). Changing
  executable mode or moving unchanged bytes preserves the latter. Writers match
  unique removals and additions per parent, including whole directory moves;
  copies and ambiguous identical files start a new origin. Directories additionally store a child history
  reference. Each reference carries an owner: `Here` binds to
  its enclosing owner (the commit at the root), or an explicit ancestor ID.
  Reusing a subtree binds its old owner; rewriting a directory makes only new
  values `Here`. This covers provenance in the signature without a hash cycle.
  V1 commit IDs and signature preimages remain readable. Their path queries
  use ancestry, and a new child reconstructs any missing parent history roots
  without rewriting the parent. Conflicted commits also sign a history root for
  the combined logical directory (canonical jj `same-change=accept`), so dating
  a conflict does not require a read-time history walk. `gn file last-change
  [--content] [-r REV] PATH`, web directory attribution, and clean FUSE inode
  mtimes all use the same repository query.
- Tree IDs hash sorted entries including modes, native references and file sizes.
  Every blob ID is BLAKE3 of `Garnet:resolved-blob:1\0` followed by its
  resolved bytes, independent of CDC boundaries, edit history, or storage cap.
- Trees, pack indexes, operations, views and head records use versioned rkyv
  archives. Tree entries carry file sizes (no fetch for `stat`). Every blob in
  `content/blob/` uses the same checked `GNCB` rkyv archive: a literal byte
  pool interleaved with up to 64 references to byte ranges in other blobs.
  A leaf can consist entirely of literals. Index nodes use whole-child ranges
  and no literals. Previous blob formats are not readable.
- FastCDC v2020 selects a leaf target **once per file**: 4 KiB through 64 KiB
  inclusive, 32 KiB above that and below 8 MiB, 1 MiB from 8 MiB to below
  256 MiB, and 4 MiB from 256 MiB up. The minimum is half the target capped
  at 1 MiB; the maximum is twice the target. Sized inputs stream directly;
  lengthless readers spool at most the first 256 MiB to select the same tier.
  Index groups cut on child content IDs at
  fanouts 16–64. The writer hashes resolved bytes incrementally at each active
  level. Readers fetch only overlapping descendants and can return literal
  slices directly from the mapped archive.
- A literal FastCDC leaf is one stored object, even for an 8 MiB payload plus
  its archive headers. Metadata packs target 4 MiB independently of blob writes.
- When a base is available, reuse exact leaf IDs. For changed leaves, index
  aligned 16-byte seeds in up to two nearby parent leaves and scan the new
  bytes for exact copy runs in any order. Compare the multi-region patch,
  prefix/suffix patch, and literal encoding by serialized size. Store
  literals instead if the larger of removed/inserted bytes exceeds 25% of the
  larger input, if patch depth would exceed eight, or if a patch is no smaller
  on the wire. Index references propagate the maximum depth without adding to
  it. Readers check child length, height, depth, and slice bounds. Git import,
  FUSE snapshots, and edits to existing files in the web editor pass the base
  file ID. Git object IDs are derived separately at the interoperability boundary.

### Object lookup

Look up cached pack locations, then try the direct `content/` key. On a miss,
load newly published index runs for the object's ID shard. The reader maps the
entire capped pack and slices out the record; large-file reads fetch only the
shards they intersect. Native `file://` stores map the backing inode directly;
remote stores download immutable objects to the local Garnet cache before
mapping. Head listings bypass the cache. Background repacking and deletion
of standalone copies are not implemented.

### Operation logs and workspaces

- Operations and views are shared; heads are per workspace, using jj's
  add-new-then-delete-old scheme. No conditional writes are required.
- A workspace is fully described by the store URL and its id; `@` comes from
  the workspace's head operation. No working-copy state lives on the client.
- A new workspace has an empty working-copy commit above the root. A fork
  starts from the source workspace's operation, reusing its commit index.

### Shared workspace semantics

- Each mount daemon snapshots dirty state as a jj operation amending `@`:
  when the mount has been idle for two seconds (at the latest 30 seconds
  after a change while writes keep coming), on fsync, and on shutdown.
  Closing a file uploads nothing.
- A daemon snapshot waits while a `gn` command is under way (a
  connection that has taken the working-copy lock and is still open), since
  a command expects the working copy not to move between its snapshot and
  its checkout. An fsync waits with it.
- The daemon's snapshot commits keep the commit's author, carry the
  mounting user as committer, and are signed with that user's key. A mount
  does not start without `user.name`, `user.email` and a signing key that
  works without prompting. Every commit written through a mount must be
  signed: the daemon refuses an unsigned `write_commit`, and the command
  line defaults to `signing.behavior = "force"`.
- Each daemon subscribes to its workspace’s `op_heads/` and re-reads the head set on a notification or reconnect. Read-only mounts follow a superseding head; genuinely divergent heads are left for jj to reconcile.
- Reconciling `@`: when two clients amended the same commit, do a three-way
  tree merge against the common predecessor, write one successor, abandon the
  other. This replaces jj's default outcome (a divergent change).
- A checkout (by a command, or when following another mount's head) leaves
  alone the paths that have changes in no snapshot and counts them as
  skipped, as jj does on disk; the next snapshot puts them on top of the
  new tree. A changed file gets a new inode, so a file held open keeps
  showing what it had.
- Paths matched by `.gitignore` are local to each client: they live in
  scratch files, are never snapshotted, and are gone after unmounting. The
  rules are applied when a path is created or renamed and again, for paths
  no snapshot has recorded, at each snapshot.
- Writes that are in no snapshot are lost if the daemon crashes.
- Not stored: hard links, extended attributes, ownership, and permission
  bits other than a file's execute bit. Conflicted files are shown but
  cannot be opened, moved or edited yet.
- Planned guarantees for several writable mounts of one workspace: eventual
  convergence after notifications are delivered; non-overlapping edits merge
  cleanly; overlapping edits become jj conflicts shown as markers; no
  cross-client POSIX locks.

### Workspace bookmarks

- `gn fetch` records selected bookmarks or the working copy of another workspace
  in the current workspace's view. `gn push` updates mapped named bookmarks.
- The source workspace is identified by full ID; its remote alias and bookmark
  names need not match the source workspace's display name or local bookmarks.

### Local state directory

- There is no on-disk working copy, so `.gn` never exists on a real
  filesystem: it is the virtual directory at the root of a mount.
- A client's local state (a pointer to the store and log, plus the rebuildable
  commit index) lives in a cache directory owned by the mount daemon.
- `jj-lib` hardcodes `.jj` in its default workspace loader and on-disk
  working copy. Garnet uses neither: `garnet-api` has the loader, which looks
  for `.gn/daemon.sock`, so `jj-lib` comes unmodified from crates.io.
- Headless RPC/CLI integration tests use an ordinary directory. `gn mount`
  requires a kernel mount and never falls back to a headless daemon.

### Mount daemon

- A mount presents a virtual `.gn` directory at its root. It is not part of
  the repository tree and is never snapshotted.
- The daemon listens on `<mount>/.gn/daemon.sock`. It binds its listener
  through the mount; the adapter creates a reserved socket inode on `MKNOD`.
- Access: file mode 0600 plus an `SO_PEERCRED` check that the peer is the
  daemon's user.
- Protocol: the tarpc service `garnet_api::Daemon`, as length-delimited
  bincode frames. Views and operations use serde adapters over the stored
  field representations; no rkyv envelopes cross the socket. Whole-file
  RPCs are limited by the frame size. Requests are multiplexed; `hello`
  checks the protocol version. Inside the daemon, FUSE obtains owning
  slices of immutable file data via `garnet_repo::RawBackend`.
- The command line has no direct access to the object store. `garnet-api`
  implements jj-lib's traits on top of the service, and its workspace loader
  assembles them into an ordinary jj `Workspace`:

  | jj-lib trait | Requests |
  |---|---|
  | `Backend` | `read_file`, `read_symlink`, `read_tree`, `read_commit`, `write_file`, `write_symlink`, `write_tree`, `write_commit`, `commit_signing_data`, `backend_gc` |
  | `OpStore` | `read_view`, `write_view`, `read_operation`, `write_operation`, `resolve_operation_id_prefix`, `op_store_gc` |
  | `OpHeadsStore` | `get_op_heads`, `update_op_heads` |
  | `WorkingCopy` | `wc_state`, `wc_lock`, `wc_snapshot`, `wc_check_out`, `wc_reset`, `wc_rename_workspace`, `wc_finish`, `wc_unlock` |

- Working-copy requests: `wc_lock` takes the lock for the connection and
  returns the operation and tree at that moment; `wc_snapshot` flushes dirty
  buffers and returns the tree; `wc_check_out` swaps the mounted tree and
  returns counts of changed paths; `wc_reset` changes the recorded base
  without touching files; `wc_finish` records the new operation and releases
  the lock. `shutdown` takes a final snapshot and stops the daemon.
- The lock belongs to the connection, so a crashed `gn` process releases
  it when its socket closes. Everything but `wc_state` and `wc_lock` requires
  it.
- A command signs the commits it writes itself: it asks for the bytes to
  sign (`commit_signing_data`), signs them, and sends the signature with
  `write_commit`, which the daemon requires. The daemon has the mounting
  user's signing configuration too, for the snapshots it commits.
- The commit index is not served over the socket. The daemon reports its
  local state directory in `hello`, and clients on the same machine read and
  extend jj's index files there directly.
- Current limits: a file's contents travel in one message (1 GiB cap); copy
  tracking is not carried; `gn git` commands open the store themselves,
  using the URL the daemon reports.

### Git sync

- The CLI owns fetch/push transactions, including bookmark updates and any commit
  rewrites. Mounted workspace transactions use the ordinary jj store interfaces;
  the daemon exposes no Git-sync or commit-rewrite RPC.
- Fetch writes reachable branch history through jj's `Store`. Local clones
  are read directly; network transports use a scratch repository of the
  advertised object format. Separate caches handle SHA-1 and SHA-256.
- Import a local clone with `gn git fetch --remote /absolute/path/to/repo` from the mounted workspace.
- Push reads jj objects and projects them back into Git. Fetch rejects a commit
  if its jj representation cannot reproduce the original Git bytes. An export
  adds a Garnet header when Git alone cannot represent jj metadata. External
  ID mappings are published only after their objects.
- New writes use native records. For Git sync with an old Git-ID-based store,
  import its Git archive into a fresh store; there is no in-place migration.
- Gitoxide handles fetch over SSH and HTTP(S); HTTPS fetch uses rustls. Local
  pushes use conditional ref updates; remote pushes use Git with explicit leases.
- An archive holds all commits reachable from bookmarks with ids and change
  ids intact. Operation logs and workspace state exist only in the store.

### Permissions

- A directory may hold a `.owner` file: a KDL list of SSH signing keys and
  what each may do there. `read` and `write` cover existing entries, `create`
  covers new ones, and `own` covers the `.owner` file itself.
- A file states changes relative to its parent directory: `grant` and
  `restrict` entries for a key or for `*` (everyone). An entry naming a key
  wins over `*`, which wins over the parent. An empty file changes nothing,
  and a tree with no `.owner` is unrestricted.

  ```kdl
  restrict * write create own
  grant "ssh-ed25519 AAAAC3Nz..." write create own name=daniel
  ```

- `garnet-acl` parses the files, evaluates the access of a path, and
  identifies the key behind a commit signature. It does no I/O.
- Enforcement is not part of the object-store-backed stores
  (`garnet-store`): they assume whoever holds the credentials may do
  anything. A store implementation that wraps a low-level store is where
  checks belong.
- Planned: a daemon-like server that clients reach over the network instead
  of the bucket. It holds the store credentials, authenticates clients by
  their SSH key, refuses reads a key is not allowed, and accepts a commit
  only if its signer holds `write`, `create` or `own` for every path it
  changes, judged against the parent commit's `.owner` files. A key granted
  `read` can read older commits too.

### Agents and permissions

Planned; none of this is implemented. Today a profile is self-declared data
with no keys, and `.owner` files name only keys.

- Keys remain the only principal that is checked. An agent is a name for a
  set of keys, so a signature still identifies a key, and the key identifies
  at most one agent.
- `.agents/<username>/keys.kdl` lists the agent's SSH signing keys, apart
  from `info.kdl` and `icon.png`, which stay ordinary files:

  ```kdl
  key "ssh-ed25519 AAAAC3Nz..."
  key "ssh-ed25519 AAAAC3Nz..." name=laptop
  ```

- An `.owner` entry may take an agent as its subject. Entries naming a key
  keep working.

  ```kdl
  restrict * write create own
  grant "@release-bot" write create
  ```

- Precedence, per key and permission: an entry naming the key, then an entry
  naming the key's agent, then `*`, then the parent directory.
- `garnet-acl` stays free of I/O and evaluates keys. `Policy` is given a map
  from username to keys alongside the `.owner` files; the enforcing layer
  builds it with `garnet-agents`. `garnet-agents` depends on `garnet-acl`
  for `Key`, and the names `.agents` and `keys.kdl` are constants of
  `garnet-acl`, beside `OWNER_FILE`.
- The map comes from the same tree as the `.owner` files: the parent
  commit's. Otherwise a commit could add its signer to an agent and use the
  agent's access at once.
- `Change::requires` asks for `own` in `.agents/<username>` for any change
  (added, modified or removed) to `.agents/<username>/keys.kdl`, as it does
  for `.owner`. Only that exact depth counts: a `keys.kdl` elsewhere, or
  deeper in an agent's directory, is an ordinary file. Removing an agent's
  directory removes its `keys.kdl`, so it needs `own` too.
- So a key with `create` in `.agents` can register a profile, which has no
  keys until a key with `own` there adds `keys.kdl`. An agent rotates its
  own keys only where `.agents/<username>/.owner` grants it `own`.
- A commit is refused if its `keys.kdl` adds a key that another agent holds
  in the parent tree. Without this, an agent could claim someone else's key
  and void their access. If a merge still ends up with one key under two
  agents (each side claimed it), the key belongs to neither.
- Everything fails closed. An agent that is unknown, or whose `keys.kdl` is
  missing, malformed or conflicted, has no keys, so entries granting to it
  grant nothing. This depends on the tree and so is not an `.owner` parse
  error; `gn acl show` warns about it instead.
- Restricting an agent only means something below a `restrict *`: a key
  taken out of the agent, or a new key, is judged as `*`. The same holds for
  restricting a key today.
- `kind` (`human` or `machine`) stays descriptive and has no bearing on
  access.
- Attribution: a commit whose signer is one of an agent's keys can be shown
  as verified for that agent.
- Open: which key signs commits made through the web (for one, **Create
  Agent**). That key is the one that needs `create` in `.agents`.
- The `garnet-web` README (profiles "don't grant access") and the
  `garnet-agents` crate docs ("not authenticated identities") need rewording
  once keys exist.

## Milestones

### Phase 0: Scaffold

- [x] Create the Cargo workspace with the four crates
- [x] Pin `jj-lib` / `jj-cli` 0.47.x, `object_store` 0.14, `fractal-fuse` 0.6
- [x] Add jj-fuse's licence texts and attribution for the adapted callbacks
- [x] Set up check commands: `cargo fmt`, `cargo test` (clippy is not installed in the sandbox)
- [x] Add a test helper that builds a repo on an in-memory or tempdir store
- [x] Port `jj-cli` into `garnet-cli` with its own `.gn` workspace loader; `jj-lib` is unpatched
- [x] Smoke test: mount the `fractal-fuse` hello example in the sandbox to confirm io_uring FUSE works there

### Phase 1: Store

- [x] Store URL handling (`s3://`, `file://`, `memory://`) via `object_store::parse_url_opts`; credentials from the environment
- [x] Store factory registration, including injection of a prebuilt `Arc<dyn ObjectStore>` for tests
- [x] Object serialisation with native BLAKE3 hashing for commits, trees, files and symlinks
- [x] Native tree format carrying file sizes; round-trip to git tree bytes
- [x] jj metadata conventions matching jj's git backend (change-id header, conflict trees, root commit, empty tree)
- [x] `Backend` implementation over the loose tier
- [x] `OpStore` implementation, including id prefix resolution by key-prefix listing
- [x] `OpHeadsStore` implementation namespaced by workspace id
- [x] Opening a workspace from the store with only a local cache directory (`local::open_workspace`)
- [x] Tests: ordinary jj commands (new, describe, squash, op log, undo) through the `gn` binary, against a daemon (`crates/garnet-cli/tests/cli.rs`)
- [x] Tests: two writers on one store produce divergent operations that jj merges (library level)

### Phase 2: Git bridge

- [x] Build Gitoxide with SHA-1 and SHA-256 support and verify lossless round trips.
- [x] Translate object IDs at the Git boundary; support pluggable external commit aliases
- [x] Pass the destination directly with `gn git fetch --remote <URL>` or `gn git push --remote <URL>`
- [x] Fetch into a local scratch pack, then bulk import into the store
- [x] Import Git branches as local bookmarks, keeping endpoint positions separately for safe pushes.
- [x] Push with the same safety checks as `jj git push` (expected remote positions)
- [x] Support Git network authentication without linking OpenSSL into Garnet.
- [x] Tests: round trip against a local bare SHA-256 repository; ids and change ids are identical after restore
- [x] Tests: the pushed archive opens with stock git (`--object-format=sha256`)
- [ ] Manual check: push a SHA-256 repository to GitHub
- [x] Full-history SHA-1 import test against a local ripgrep mirror (set `GARNET_TEST_GIT_REPO` and run `cargo test -p garnet-git --test roundtrip full_history_import -- --ignored`)
- [x] Check whether stock jj can open a SHA-256 git repository

### Phase 3: Scale

- [x] Capped pack writer and whole-pack mmap reader
- [x] Sharded pack index with immutable runs; lazy fetch and local caching
- [ ] `gn repack`: loose to packs, publish index runs, delete loose; safe under concurrency
- [x] Bulk import writes packs directly
- [x] Chunked storage: manifest format, bounded reads, and shard reuse
- [x] Bounded local disk cache and in-memory mapping cache
- [ ] Concurrent and batched fetches; `Backend::concurrency` tuned
- [ ] Commit-graph index: upload and download jj index segments and per-operation pointers
- [ ] New workspaces fork an existing operation so the index is extended incrementally
- [ ] Synthetic benchmark: 1M commits and 1M files on a tempdir store
- [ ] Acceptance: import the Linux kernel (about 1.3M commits); measure `gn log`, revsets, and object reads

### Phase 4: Shared bookmarks

- [x] Workspace-ID source mappings for named bookmarks and working-copy commits
- [x] `gn fetch` and `gn push` with stale-position rejection
- [x] Tests: two workspaces exchange bookmark targets; a stale push is rejected

### Phase 5: Read-only mount

- [x] Adapt jj-fuse's read-only callbacks to upstream jj 0.47 and `fractal-fuse` 0.6
- [x] Split the filesystem core from the `fractal-fuse` binding so it is testable without a kernel mount
- [x] `gn -S <url> [-W <workspace>] mount <path>`; leave the mount empty when no workspace is selected
- [ ] `gn workspace list` (there is no unmount command: `gn mount` runs in the foreground and unmounts when interrupted)
- [x] Ranged reads through chunk manifests (regular-file sizes come from file IDs)
- [x] File handles retain only a standalone mapping or a shard manifest
- [ ] Serve files immediately while the commit-graph index downloads in the background
- [x] Tests: core-level tests on an in-memory store (`cargo test -p garnet-fuse`)
- [x] Tests: read-only kernel mount in the sandbox (`cargo test -p garnet-daemon --test api -- --ignored`)
- [ ] Benchmark: mount and recursive grep on the kernel import

### Phase 6: Writable mount

- [x] Mutable inode tree in the filesystem core; a checkout updates it in place and keeps unsnapshotted changes
- [x] Per-file sparse scratch files for written contents; untouched ranges read from the store; upload at snapshot time and on fsync, not on close
- [x] `create`, `write`, `truncate`, `setattr` (mode, size), mtimes
- [x] `mkdir`, `unlink`, `rmdir`, `rename` (including exchange and no-replace), `symlink`
- [x] Snapshots write only changed files and directories; a moved directory is one tree entry
- [x] Debounced snapshots (idle timer, fsync, unmount) committed by the daemon as signed amendments of `@`
- [x] A mount requires an author and a signing key; unsigned commits are refused
- [x] Ignored paths kept in local scratch files per `.gitignore` (not kept across unmounts)
- [x] Snapshot on clean shutdown; writes in no snapshot are lost on a crash
- [x] Tests: write-path semantics, ignored paths never reach the store, checkout keeps local changes (`cargo test -p garnet-fuse`)
- [x] Tests: kernel-mount write tests in the sandbox (`cargo test -p garnet-daemon --test writes -- --ignored`, `cargo test -p garnet-cli --test cli -- --ignored`)
- [ ] Reuse the unchanged shards of a large file instead of uploading it whole
- [ ] Keep ignored paths across unmounts
- [ ] Bound how long an fsync waits for a long-running command

### Phase 7: Shared workspace

- [x] Subscribe to workspace head changes (memory, filesystem, or configured external S3 relay); no polling
- [x] On a foreign head: update inodes in place, keeping unsnapshotted local changes on top (no merge yet: a path changed on both sides keeps the local version)
- [ ] `@` reconciliation by three-way tree merge; single successor, no divergence
- [ ] Conflicted trees materialised as conflict markers; resolution by editing the file
- [x] Kernel sees changed entries without `FuseNotifier`: lookups are revalidated and a changed file gets a new inode
- [x] Follow a superseding `@` on another mount without running a command there
- [ ] Tests: two filesystem cores on one in-memory store (disjoint files, disjoint hunks, overlapping lines, concurrent `gn new`)
- [ ] Tests: two kernel mounts of one workspace in the sandbox
- [ ] Tests: convergence under sustained concurrent writes

### Phase 8: jj inside the mount

- [ ] Prototype: bind a Unix socket through the mount at `.gn/daemon.sock` and confirm clients can connect after cache pressure
- [x] Virtual `.gn` directory at the mount root, hidden from snapshots, so jj commands find the repo
- [x] Daemon protocol: tarpc service in `garnet-api`, version handshake, peer-credential check
- [x] `garnet-daemon`: opens the workspace and serves the socket through the mount
- [x] jj-lib `Backend`, `OpStore`, `OpHeadsStore` and workspace loader as daemon clients
- [x] Connection-scoped working-copy lock
- [x] Custom `WorkingCopy` that speaks the protocol: `check_out` swaps the root tree
- [x] `snapshot` flushes real file changes
- [ ] Chunked or streamed file contents instead of one message per file
- [x] `gn mount` starts the daemon in the foreground and unmounts on Ctrl-C or SIGTERM
- [x] Switch workspace and checkout without re-mounting; route `local/` workspace heads to a secondary provider
- [x] Fork a secondary workspace back into the primary provider without copying repository objects
- [x] Tests: `new`, `describe`, `squash`, `undo`, `op log` through the `gn` binary against a daemon
- [x] Tests: the same inside a kernel mount (`cargo test -p garnet-cli --test cli -- --ignored`)
- [ ] Tests: `gn git fetch` and `gn git push` through the binary inside a kernel mount

### Phase 9: Housekeeping

- [ ] Garbage collection for objects, packs and chunks, honouring `keep_newer`
- [ ] Operation-log compaction for old snapshot operations
- [ ] Best-effort lease to reduce duplicate merge operations
- [ ] Lazy ranged reads of commit-graph segments if the index download proves too slow
- [ ] User documentation: setup, kernel requirements, semantics, costs

### Phase 10: Permissions

- [x] `garnet-acl`: `.owner` parsing with `grant` and `restrict`, evaluation of a path's access, SSH keys and commit signatures
- [x] `gn acl show [-r <rev>] [<path>]`, with tests headless and in a kernel mount
- [ ] Network server that wraps a store and checks permissions (not started; design under Architecture)
- [ ] `keys.kdl` in `garnet-agents`: parse, list an agent's keys, build the username-to-keys map
- [ ] Agent subjects in `.owner` files; `Policy` evaluates them against a supplied map
- [ ] `Change::requires` asks for `own` on `.agents/<username>/keys.kdl`
- [ ] Check for refusing a `keys.kdl` change that adds a key another agent holds
- [ ] `gn acl show` resolves agent subjects and warns about ones with no keys
- [ ] Decide which key signs web edits

## Open items

None. Unverified assumptions are tracked as tasks: io_uring FUSE in the sandbox
(Phase 0), Gitoxide SHA-256 and the GitHub push (Phase 2).

## Risks and costs

- S3 live following requires an external notification relay. Head listing costs scale with notifications and reconnects, not idle time.
- Operation log growth: each snapshot writes an operation, view, commit and trees.
- Merge churn: two clients may both merge the same heads; converges once writes pause.
- First mount downloads the commit-graph index (estimated 100-150 MB per million commits).
- Large binaries edited in place are read back in full to compute the BLAKE3 ID.
- Gitoxide does not yet implement native network push; network pushes require Git on PATH.
- Files over a git host's size limit will be rejected on push; LFS is out of scope.
- No immediate cross-client consistency; that would need a coordinating service in front of the store. The store layout would not change if one were added.
