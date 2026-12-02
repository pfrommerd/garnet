# Garnet: a cloud-backed jj backend with a FUSE mount

Status: in progress. Phases 0 and 1 are implemented; see the checkboxes below.

## Goal

A jujutsu (jj) backend whose source of truth is an S3-style object store, with
CitC-style workspaces: any machine can `jj mount` a workspace by id and get an
instant, lazily fetched working copy that is continuously snapshotted back to
the store. Several clients can mount and edit the same workspace at once. The
design must scale to millions of commits and files, and must sync to and from
a git remote for archival and restoration.

## Decisions made

| Topic | Decision |
|---|---|
| Storage abstraction | `object_store` crate (`Arc<dyn ObjectStore>`); S3 in production, tempdir or in-memory in tests |
| Object ids | SHA-256, using git's SHA-256 object format so ids match a SHA-256 git repository; stored in our own format |
| Operation log | One log per workspace, stored remotely under the workspace id |
| Sharing between workspaces | Shared bookmarks in the store, exposed as a jj remote named `cloud`, with explicit fetch and push |
| Same workspace on several clients | Serverless: clients poll and merge; overlapping edits become jj conflicts |
| FUSE layer | jj-fuse vendored and ported as a library, on `fractal-fuse` only (io_uring; Linux 6.14+, `fuse.enable_uring=Y`); no fallback |
| Git sync | `jj garnet git fetch|push` using libgit2 with a custom object database over the store |
| CLI | Our own binary: `jj-cli` 0.47.1 ported into `garnet-cli` (Apache-2.0), with the `garnet` subcommands and store factories built in |
| jj version | Upstream `jj-lib` 0.47.x from crates.io; `jj-cli` is forked at 0.47.1; no dependency on the jj-fuse fork |
| Mount tests | Run inside the development sandbox, which now exposes `/dev/fuse` |
| Working copy | Always a mount. There is no on-disk working copy and no command that creates one |
| State directory | `.gn` at the workspace root, not `.jj`; handled by our own workspace loader in `garnet-cli` (`workspace_dir.rs`), on stock `jj-lib` |
| Trunk log | `trunk/op_heads` at the top level of the store; there are no other shared logs |
| Daemon socket | `<mount>/.gn/daemon.sock`, inside the mounted filesystem itself |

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
| `garnet-store` | `Backend`, `OpStore`, `OpHeadsStore`, index sync, packs, cache, shared refs |
| `garnet-git` | libgit2 object database over the store; fetch/import and push |
| `garnet-fuse` | Filesystem core (inodes, trees, write buffers, reconciliation) plus the `fractal-fuse` binding |
| `garnet-cli` | jj binary with store factories, custom working copy, and the `garnet` / `mount` subcommands |

### Store layout

```
<prefix>/
  loose/<oid>                         individually addressed objects (interactive writes)
  packs/<pack-id>                     large immutable packs, read by ranged GET
  index/<shard>/<run-id>              id -> (pack, offset, len, type), sharded by id prefix
  chunks/...                          chunk manifests and chunks for large files
  ops/operations/<op-id>              operations (content-addressed, repo-wide)
  ops/views/<view-id>                 views (content-addressed, repo-wide)
  graph/segments/<hash>               jj commit-graph index segments (immutable, shared)
  graph/ops/<op-id>                   per-operation index pointers
  workspaces/<ws-id>/op_heads/<op-id> operation heads for one workspace
  trunk/op_heads/<op-id>              trunk log maintained by imports; workspaces fork from it
  git/remotes/<name>                  git remote URLs, shared by all clients
  refs/bookmarks/<name>/<seq>         shared bookmarks (versioned, create-only writes)
```

### Objects and ids

- Commit, tree, file and symlink ids are 32-byte SHA-256 hashes of the
  object's git serialisation, i.e. git's SHA-256 object format
  (`git init --object-format=sha256`). No SHA-1 anywhere.
- jj metadata uses the same conventions as jj's git backend (change-id commit
  header, conflict trees). An archive is readable by plain git. Stock jj
  cannot open it unless its git backend supports SHA-256 repositories (to be
  checked).
- Storage format is ours: tree entries carry file sizes (no fetch for `stat`),
  large files are chunked behind a manifest, small files are inline.
- Cost: a modified file is SHA-256 hashed in full at snapshot time.

### Object lookup

Local disk cache -> sharded pack index (lazily fetched, cached) -> loose key.
Nothing ever lists the object namespace. A repack step, runnable by any client
or a scheduled job, moves loose objects into packs, publishes index runs, and
then deletes the loose copies. Everything is immutable and content-addressed,
so concurrent repacks are safe.

### Operation logs and workspaces

- Operations and views are shared; heads are per workspace, using jj's
  add-new-then-delete-old scheme. No conditional writes are required.
- A workspace is fully described by the store URL and its id; `@` comes from
  the workspace's head operation. No working-copy state lives on the client.
- New workspaces fork an existing operation (by default the trunk head), so
  the commit-graph index is extended incrementally, never rebuilt.

### Shared workspace semantics

- Each mount daemon snapshots dirty state as a jj operation amending `@`, on a
  debounce timer and on fsync.
- Each daemon polls its workspace's `op_heads/`. On a foreign head it flushes,
  loads at head (jj merges the operations), reconciles `@`, then updates
  inodes and sends kernel invalidations for changed paths.
- Reconciling `@`: when two clients amended the same commit, do a three-way
  tree merge against the common predecessor, write one successor, abandon the
  other. This replaces jj's default outcome (a divergent change).
- Guarantees: eventual convergence within the debounce plus poll interval;
  non-overlapping edits merge cleanly; overlapping edits become jj conflicts
  shown as markers; no cross-client POSIX locks; ignored paths are local to
  each client; unflushed writes are lost on a crash.

### Trunk and workspace logs

- A workspace log records everything done in that workspace and nothing else.
- The trunk log has no working copy and belongs to no one. A new workspace's
  log starts at the trunk's current operation, so it begins with the trunk's
  bookmarks and history and can reuse its commit index.
- `garnet git fetch` updates the current workspace; `garnet git fetch --trunk`
  updates the trunk. Existing workspaces do not pick up trunk changes; that is
  what shared bookmarks (Phase 4) are for.

### Local state directory

- There is no on-disk working copy, so `.gn` never exists on a real
  filesystem: it is the virtual directory at the root of a mount.
- A client's local state (a pointer to the store and log, plus the rebuildable
  commit index) lives in a cache directory owned by the mount daemon.
- `jj-lib` hardcodes `.jj` in its default workspace loader and on-disk
  working copy. Garnet uses neither: `garnet-cli` has its own loader for
  `.gn` (`workspace_dir.rs`), so `jj-lib` comes unmodified from crates.io.

### Mount daemon

- A mount presents a virtual `.gn` directory at its root. It is not part of
  the repository tree and is never snapshotted.
- The daemon listens on `<mount>/.gn/daemon.sock`. It binds the socket through
  its own mount and keeps a descriptor open on it so the kernel never evicts
  the inode the binding is attached to. (To be proven early in Phase 8.)
- Access: file mode 0600 plus an `SO_PEERCRED` check that the peer is the
  daemon's user.
- Wire format: each message is a 4-byte big-endian length followed by a
  protobuf body; strictly request then response on one connection.
- Requests mirror jj's `WorkingCopy` interface:

  | Request | Effect | Response |
  |---|---|---|
  | `Hello {protocol_version}` | Version check | Workspace id, store URL, daemon version |
  | `State` | None | Current operation id and working-copy tree ids |
  | `Lock` | Takes the working-copy lock for this connection | Operation id and tree at lock time |
  | `Snapshot` | Flushes dirty buffers and writes the tree | New tree ids |
  | `CheckOut {commit_id}` | Swaps the mounted tree; invalidates kernel caches | Counts of changed paths |
  | `Reset {commit_id}` | Changes the recorded base without touching files | none |
  | `Finish {operation_id}` | Records the new operation; releases the lock | none |
  | `Shutdown` | Final snapshot, then unmount | none |

- The lock belongs to the connection, so a crashed jj process releases it when
  its socket closes. `Snapshot`, `CheckOut`, `Reset` and `Finish` require it.

### Git sync

- Push: libgit2 with a custom object database backed by the store; no local
  clone needed. Requires an unsafe layer over `libgit2-sys` (to be confirmed).
- The git remote must be a SHA-256 repository. libgit2's SHA-256 support is
  experimental (`git2` 0.21 feature `unstable-sha256`).
- Hosts: GitHub (per the project owner, December 2026; not yet confirmed by a
  test push), GitLab, Forgejo/Codeberg, or a self-hosted bare repository.
- Existing SHA-1 repositories cannot be imported with ids preserved; importing
  one re-hashes its history to SHA-256 (one-way conversion, new commit ids).
- Fetch/restore: libgit2 fetches into a local scratch pack, which is imported
  into store packs in bulk.
- Authentication goes through libgit2 callbacks (ssh-agent, credential
  helpers); full SSH config is not honoured.
- An archive holds all commits reachable from bookmarks with ids and change
  ids intact. Operation logs and workspace state exist only in the store.

## Milestones

### Phase 0: Scaffold

- [x] Create the Cargo workspace with the four crates
- [x] Pin `jj-lib` / `jj-cli` 0.47.x, `object_store` 0.14, `fractal-fuse` 0.6
- [ ] Add jj-fuse's licence texts and attribution for the vendored code
- [x] Set up check commands: `cargo fmt`, `cargo test` (clippy is not installed in the sandbox)
- [x] Add a test helper that builds a repo on an in-memory or tempdir store
- [x] Port `jj-cli` into `garnet-cli` with its own `.gn` workspace loader; `jj-lib` is unpatched
- [x] Smoke test: mount the `fractal-fuse` hello example in the sandbox to confirm io_uring FUSE works there

### Phase 1: Store

- [x] Store URL handling (`s3://`, `file://`, `memory://`) via `object_store::parse_url_opts`; credentials from the environment
- [x] Store factory registration, including injection of a prebuilt `Arc<dyn ObjectStore>` for tests
- [x] Object serialisation with git SHA-256 hashing for commits, trees, files and symlinks
- [x] Native tree format carrying file sizes; round-trip to git tree bytes
- [x] jj metadata conventions matching jj's git backend (change-id header, conflict trees, root commit, empty tree)
- [x] `Backend` implementation over the loose tier
- [x] `OpStore` implementation, including id prefix resolution by key-prefix listing
- [x] `OpHeadsStore` implementation namespaced by workspace id
- [x] Opening a workspace from the store with only a local cache directory (`local::open_workspace`)
- [ ] Tests: ordinary jj commands (new, describe, rebase, squash, op log, undo) through the `garnet` binary. These passed against the on-disk working copy; that mode was removed, so they return with the mount (Phase 8)
- [x] Tests: two writers on one store produce divergent operations that jj merges (library level)

### Phase 2: Git bridge

- [x] Build libgit2 with SHA-256 support (`git2` feature `unstable-sha256`); confirm fetch and push work against a SHA-256 remote
- [x] Verify whether `git2` exposes custom object databases; otherwise write the `libgit2-sys` layer
- [x] libgit2 object database backend reading from the store (read, read-header, exists)
- [x] `garnet garnet git remote add|remove|list`
- [x] Fetch into a local scratch pack, then bulk import into the store
- [x] Import maintains the trunk operation log and remote bookmarks (`garnet git fetch --trunk`)
- [x] Push with the same safety checks as `jj git push` (expected remote positions)
- [ ] Credential callbacks: ssh-agent and git credential helpers (written behind the `https`/`ssh` features; not yet compiled or run, because the sandbox has no OpenSSL)
- [x] Tests: round trip against a local bare SHA-256 repository; ids and change ids are identical after restore
- [x] Tests: the pushed archive opens with stock git (`--object-format=sha256`)
- [ ] Manual check: push a SHA-256 repository to GitHub
- [ ] One-way import of an existing SHA-1 repository by re-hashing (needed for the kernel benchmark)
- [x] Check whether stock jj can open a SHA-256 git repository

### Phase 3: Scale

- [ ] Pack format and writer; ranged-GET reader
- [ ] Sharded pack index with immutable runs; lazy fetch and local caching
- [ ] `jj garnet repack`: loose to packs, publish index runs, delete loose; safe under concurrency
- [ ] Bulk import writes packs directly; repack orders file contents by path
- [ ] Chunked large files: manifest format, chunked reads, dirty-chunk-only uploads
- [ ] Size-bounded local disk cache and in-memory LRU
- [ ] Concurrent and batched fetches; `Backend::concurrency` tuned
- [ ] Commit-graph index: upload and download jj index segments and per-operation pointers
- [ ] New workspaces fork an existing operation so the index is extended incrementally
- [ ] Synthetic benchmark: 1M commits and 1M files on a tempdir store
- [ ] Acceptance: import the Linux kernel (about 1.3M commits); measure `jj log`, revsets, and object reads

### Phase 4: Shared bookmarks

- [ ] Versioned ref entries under `refs/bookmarks/` with create-only writes
- [ ] Confirm create-only puts behave atomically on S3, tempdir and in-memory stores
- [ ] `cloud` remote in the view; tracking behaviour for local bookmarks
- [ ] `jj garnet fetch` and `jj garnet push` with stale-position rejection
- [ ] Tests: two workspaces on one store exchange work; a racing push is rejected

### Phase 5: Read-only mount

- [ ] Vendor jj-fuse into `garnet-fuse`; port to upstream jj 0.47 and `fractal-fuse` 0.6
- [ ] Split the filesystem core from the `fractal-fuse` binding so it is testable without a kernel mount
- [ ] `jj mount <url> <mountpoint> [--workspace <id>]`; create and print a workspace id when omitted
- [ ] `jj unmount` and `jj garnet workspace list`
- [ ] Ranged reads through chunk manifests; sizes from tree entries, no per-file fetch for `stat`
- [ ] Lazy inode creation, `forget`, bounded memory
- [ ] Serve files immediately while the commit-graph index downloads in the background
- [ ] Tests: core-level tests on an in-memory store
- [ ] Tests: kernel-mount tests in the sandbox
- [ ] Benchmark: mount and recursive grep on the kernel import

### Phase 6: Writable mount

- [ ] Per-open-file dirty-chunk buffers; upload on flush and fsync
- [ ] `create`, `write`, `truncate`, `setattr` (mode, size), mtimes
- [ ] `mkdir`, `unlink`, `rmdir`, `rename` (including exchange and no-replace), `symlink`
- [ ] Debounced snapshots (idle timer, fsync, unmount) instead of one per syscall
- [ ] Ignored paths routed to a local scratch overlay per `.gitignore`
- [ ] Snapshot on clean shutdown; documented loss window on crash
- [ ] Tests: write-path semantics, snapshot coalescing, ignored paths never reach the store
- [ ] Tests: kernel-mount write tests in the sandbox

### Phase 7: Shared workspace

- [ ] Poll the workspace's `op_heads/` with idle backoff and a configurable interval
- [ ] On a foreign head: flush, load at head, reconcile, diff, update inodes
- [ ] `@` reconciliation by three-way tree merge; single successor, no divergence
- [ ] Conflicted trees materialised as conflict markers; resolution by editing the file
- [ ] Kernel invalidation of changed entries and inodes via `FuseNotifier`
- [ ] Follow `@` when another client runs `jj new` / `jj edit` / `jj describe`
- [ ] Tests: two filesystem cores on one in-memory store (disjoint files, disjoint hunks, overlapping lines, concurrent `jj new`)
- [ ] Tests: two kernel mounts of one workspace in the sandbox
- [ ] Tests: convergence under sustained concurrent writes

### Phase 8: jj inside the mount

- [ ] Prototype: bind a Unix socket through the mount at `.gn/daemon.sock` and confirm clients can connect after cache pressure
- [ ] Virtual `.gn` directory at the mount root, hidden from snapshots, so jj commands find the repo
- [ ] Daemon protocol: length-prefixed protobuf messages, version handshake, peer-credential check
- [ ] Connection-scoped working-copy lock
- [ ] Custom `WorkingCopy` that speaks the protocol: `snapshot` flushes and returns the tree; `check_out` swaps the root tree
- [ ] Tests: `new`, `edit`, `squash`, `describe`, `op restore` inside a mount
- [ ] Tests: `garnet git remote`, `fetch`, `fetch --trunk` and `push` through the binary inside a mount (the library round trips are already tested)

### Phase 9: Housekeeping

- [ ] Garbage collection for objects, packs and chunks, honouring `keep_newer`
- [ ] Operation-log compaction for old snapshot operations
- [ ] Best-effort lease to reduce duplicate merge operations
- [ ] Lazy ranged reads of commit-graph segments if the index download proves too slow
- [ ] User documentation: setup, kernel requirements, semantics, costs

## Open items

None. Unverified assumptions are tracked as tasks: io_uring FUSE in the sandbox
(Phase 0), libgit2 SHA-256 and the GitHub push (Phase 2).

## Risks and costs

- Polling: about $0.40 per mount per day in S3 LIST requests at a 1 s interval, before backoff.
- Operation log growth: each snapshot writes an operation, view, commit and trees.
- Merge churn: two clients may both merge the same heads; converges once writes pause.
- First mount downloads the commit-graph index (estimated 100-150 MB per million commits).
- Large binaries edited in place are read back in full to compute the SHA-256.
- libgit2 SHA-256 support is experimental and may change.
- Files over a git host's size limit will be rejected on push; LFS is out of scope.
- No immediate cross-client consistency; that would need a coordinating service in front of the store. The store layout would not change if one were added.
