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
| FUSE layer | jj-fuse callbacks adapted into a library, on `fractal-fuse` only (io_uring; Linux 6.14+, `fuse.enable_uring=Y`); no fallback |
| Git sync | `garnet git fetch|push` using libgit2 with a custom object database over the store |
| CLI | Our own binary: `jj-cli` 0.47.1 ported into `garnet-cli` (Apache-2.0), with the `garnet` subcommands and store factories built in |
| jj version | Upstream `jj-lib` 0.47.x from crates.io; `jj-cli` is forked at 0.47.1; no dependency on the jj-fuse fork |
| Mount tests | Run inside the development sandbox, which now exposes `/dev/fuse` |
| Working copy | Always a mount. There is no on-disk working copy and no command that creates one |
| CLI command set | jj's commands minus anything that needs files on local disk or jj's own git backend: no `run`, `file edit`, `sparse`, `git`, `gerrit`, external diff editors, directory-mode diff tools, or multi-workspace management |
| State directory | `.gn` at the workspace root, not `.jj`; it holds the daemon socket, and `garnet-api` has the workspace loader that connects to it, on stock `jj-lib` |
| Trunk log | `trunk/op_heads` at the top level of the store; there are no other shared logs |
| Daemon socket | `<mount>/.gn/daemon.sock`, inside the mounted filesystem itself |
| Daemon protocol | tarpc service defined in `garnet-api` (bincode frames over the Unix socket). The command line reaches the store only through it: `garnet-api` implements jj's `Backend`, `OpStore`, `OpHeadsStore` and `WorkingCopy` as clients of the daemon |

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
| `garnet-fuse` | Filesystem core plus the `fractal-fuse` io_uring binding. The mount serves the checked-out tree read-only; write buffers and reconciliation are still planned |
| `garnet-api` | The tarpc service between command line and daemon, its wire types, and the client side as jj-lib trait implementations (stores, working copy, workspace loader) |
| `garnet-daemon` | Library and `garnet-daemon` binary: opens the workspace from the store, runs the filesystem through `garnet-fuse`, serves `garnet-api` on the socket |
| `garnet-cli` | The `garnet` binary (forked `jj-cli`); loads workspaces through `garnet-api` |

### Store layout

```
<prefix>/
  content/<aa>/<rest>                 standalone records or manifests
  packs/data/<aa>/<rest>              capped immutable packs, mapped whole
  packs/index/<nibble>/<run-id>       id -> (pack, offset, len, type, Git size)
  chunks/<aa>/<rest>                  independently addressed raw shards
  ops/operations/<aa>/<rest>          rkyv operations (content-addressed, repo-wide)
  ops/views/<aa>/<rest>               rkyv views (content-addressed, repo-wide)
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
- Storage format is ours: trees, commits, manifests, pack indexes, operations,
  views and head records use versioned rkyv archives. Tree entries carry file
  sizes (no fetch for `stat`). Small blobs are raw and may be packed by bulk
  imports; oversized payloads use independently addressed fixed-size shards.
- Content objects, packs, shards and pack index runs are capped at 4 MiB by
  default. Set `GARNET_OBJECT_CAP_BYTES` (64 KiB–128 MiB) consistently across
  writers to benchmark other caps or preserve shard reuse across edits.
- Cost: a modified file is SHA-256 hashed in full at snapshot time.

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
  working copy. Garnet uses neither: `garnet-api` has the loader, which looks
  for `.gn/daemon.sock`, so `jj-lib` comes unmodified from crates.io.
- Headless RPC/CLI integration tests use an ordinary directory. The daemon
  binary requires a kernel mount and never falls back to a headless daemon.

### Mount daemon

- A mount presents a virtual `.gn` directory at its root. It is not part of
  the repository tree and is never snapshotted.
- The daemon listens on `<mount>/.gn/daemon.sock`. It binds its listener
  through the mount; the adapter creates a reserved socket inode on `MKNOD`.
- Access: file mode 0600 plus an `SO_PEERCRED` check that the peer is the
  daemon's user.
- Protocol: the tarpc service `garnet_api::Daemon`, as length-delimited
  bincode frames. Requests on one connection are multiplexed and served
  concurrently. `hello` checks the protocol version.
- The command line has no direct access to the object store. `garnet-api`
  implements jj-lib's traits on top of the service, and its workspace loader
  assembles them into an ordinary jj `Workspace`:

  | jj-lib trait | Requests |
  |---|---|
  | `Backend` | `read_file`, `write_file`, `read_symlink`, `write_symlink`, `read_tree`, `write_tree`, `read_commit`, `write_commit`, `commit_signing_data`, `backend_gc` |
  | `OpStore` | `read_view`, `write_view`, `read_operation`, `write_operation`, `resolve_operation_id_prefix`, `op_store_gc` |
  | `OpHeadsStore` | `get_op_heads`, `update_op_heads` |
  | `WorkingCopy` | `wc_state`, `wc_lock`, `wc_snapshot`, `wc_check_out`, `wc_reset`, `wc_rename_workspace`, `wc_finish`, `wc_unlock` |

- Working-copy requests: `wc_lock` takes the lock for the connection and
  returns the operation and tree at that moment; `wc_snapshot` flushes dirty
  buffers and returns the tree; `wc_check_out` swaps the mounted tree and
  returns counts of changed paths; `wc_reset` changes the recorded base
  without touching files; `wc_finish` records the new operation and releases
  the lock. `shutdown` takes a final snapshot and stops the daemon.
- The lock belongs to the connection, so a crashed `garnet` process releases
  it when its socket closes. Everything but `wc_state` and `wc_lock` requires
  it.
- Signing keys stay with the client: it asks for the bytes to sign
  (`commit_signing_data`), signs them, and sends the signature with
  `write_commit`.
- The commit index is not served over the socket. The daemon reports its
  local state directory in `hello`, and clients on the same machine read and
  extend jj's index files there directly.
- Current limits: a file's contents travel in one message (1 GiB cap); copy
  tracking is not carried; `garnet git` commands open the store themselves,
  using the URL the daemon reports.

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
- [x] Add jj-fuse's licence texts and attribution for the adapted callbacks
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
- [x] Tests: ordinary jj commands (new, describe, squash, op log, undo) through the `garnet` binary, against a daemon (`crates/garnet-cli/tests/cli.rs`)
- [x] Tests: two writers on one store produce divergent operations that jj merges (library level)

### Phase 2: Git bridge

- [x] Build libgit2 with SHA-256 support (`git2` feature `unstable-sha256`); confirm fetch and push work against a SHA-256 remote
- [x] Verify whether `git2` exposes custom object databases; otherwise write the `libgit2-sys` layer
- [x] libgit2 object database backend reading from the store (read, read-header, exists)
- [x] `garnet git remote add|remove|list`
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

- [x] Capped pack writer and whole-pack mmap reader
- [x] Sharded pack index with immutable runs; lazy fetch and local caching
- [ ] `jj garnet repack`: loose to packs, publish index runs, delete loose; safe under concurrency
- [x] Bulk import writes packs directly
- [x] Chunked storage: manifest format, bounded reads, and shard reuse
- [x] Bounded local disk cache and in-memory mapping cache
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

- [x] Adapt jj-fuse's read-only callbacks to upstream jj 0.47 and `fractal-fuse` 0.6
- [x] Split the filesystem core from the `fractal-fuse` binding so it is testable without a kernel mount
- [ ] `jj mount <url> <mountpoint> [--workspace <id>]`; create and print a workspace id when omitted
- [ ] `jj unmount` and `jj garnet workspace list`
- [x] Ranged reads through chunk manifests (regular-file sizes come from file IDs)
- [x] File handles retain only a standalone mapping or a shard manifest
- [ ] Serve files immediately while the commit-graph index downloads in the background
- [ ] Tests: core-level tests on an in-memory store
- [x] Tests: read-only kernel mount in the sandbox (`cargo test -p garnet-daemon --test api -- --ignored`)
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
- [x] Virtual `.gn` directory at the mount root, hidden from snapshots, so jj commands find the repo
- [x] Daemon protocol: tarpc service in `garnet-api`, version handshake, peer-credential check
- [x] `garnet-daemon`: opens the workspace and serves the socket through the mount
- [x] jj-lib `Backend`, `OpStore`, `OpHeadsStore` and workspace loader as daemon clients
- [x] Connection-scoped working-copy lock
- [x] Custom `WorkingCopy` that speaks the protocol: `check_out` swaps the root tree
- [ ] `snapshot` flushes real file changes (needs the writable mount, Phase 6; today it returns the checked-out tree)
- [ ] Chunked or streamed file contents instead of one message per file
- [ ] `garnet mount` / `garnet unmount` commands that start and stop the daemon
- [x] Tests: `new`, `describe`, `squash`, `undo`, `op log` through the `garnet` binary against a daemon
- [x] Tests: the same inside a kernel mount (`cargo test -p garnet-cli --test cli -- --ignored`)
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
