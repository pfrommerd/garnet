# Ripgrep chunk-boundary experiment

The measurements below predate the switch to BLAKE3. To verify a fresh store, `measure-composite.mjs` requires `b3sum` on `PATH`.

Metric: sum of **all stored object lengths** after an actual `gn git fetch` into an empty local object store. This includes chunk payloads, serialized rope nodes, blob records, trees, commits, history indexes, provider references, operations, and workspace metadata. The Git input, local caches, filenames, directory entries, and filesystem allocation rounding are excluded. No Git pack sizes, delta instructions, compression estimates, or simulated manifests are used in the score.

## Filename-anchored directory pages (content and history)

Fresh imports of the same 2,381-commit ripgrep history (`3e85c6c148fdce38a99ceeb9d2780dc7b03b4a4f`), keeping the multi-region blob writer. The streaming format changes directory IDs. After translating child directory IDs and explicit commit owners, all 6,674 content roots and 5,171 history roots resolved to the expected rows from the flat import. The independent blob verifier matched all 5,207 file bodies.

| Full-history metric | Flat | Recursive planner | Streaming writer |
|---|---:|---:|---:|
| `content/tree` bytes | 6,954,888 | 1,966,188 | 1,987,072 |
| `content/history` bytes | 8,652,584 | 2,610,216 | 2,630,172 |
| Total stored bytes | 36,501,873 | 25,470,805 | 25,511,653 |
| Stored objects | 33,499 | 33,928 | 34,365 |
| Allocated file bytes (test tmpfs) | 148,291,584 | 149,155,840 | 150,827,008 |

The streaming store was 0.16% larger than the recursive planner's and 30.1% smaller than flat. On both paged layouts, a middle-filename cold lookup across nonempty ripgrep directory versions took median **5**, p95 **9** page reads for each index. Both indexes reached patch depth eight.

In the 65,536-entry fixture each streaming index had 1,699 pages, versus 1,703 before. The writer retained at most 16,912 bytes of unfinished groups after consuming a row; the old completed plan retained 200,842 bytes. These counts exclude caller-owned input, caches and transient serialization buffers. A cold lookup fell from four page reads to three. Rewriting one value read 44 base pages (43 branches and one leaf) and wrote three new pages, versus four reads and four writes before: the streaming writer checks for reuse as each child finishes. The test also checks pagination and page reuse after insertion. Use a fresh store for the new on-disk format.

```bash
cargo test -p garnet-store --lib wide_directories_route -- --nocapture
FLAT_STORE=file:///path/to/flat-import PAGED_STORE=file:///path/to/paged-import \
  cargo test -p garnet-store --lib compare_imported_directory_roots -- --ignored --nocapture
```

## Multi-region parent matching (current writer)

Same pinned ripgrep history, CDC sizes, depth limit of eight, 25% rewrite limit, and `GNCB` encoding. Only leaf matching changed. `measure-composite.mjs` independently verified all 12,119 resolved composite IDs, all 5,207 Git file bodies, and their middle 500-byte reads.

| Full-history metric | Prefix/suffix | Multi-region |
|---|---:|---:|
| Total stored bytes | 59,497,633 | 36,501,873 |
| `content/blob` bytes | 40,910,928 | 17,915,168 |
| Literal bytes in unpatched leaves | 37,632,561 | 13,493,968 |
| Patched leaves | 3,372 | 6,117 |
| Total stored objects | 33,499 | 33,499 |
| Median full read: distinct objects / visits without caching | 5 / 7 | 9 / 25 |
| Median middle 500-byte read: distinct objects | 2 | 4 |

On 32 small files, replacing **five separated 100-byte regions** per save cost a median **1,164 B** (was 2,800), p95 **5,228 B** (was 13,788); 14/32 met the 1,000-byte budget (was 5/32). On the separate 192 contiguous edits the median stayed at 956 B, p95 at 3,316 B, and 96/192 met the budget. In the ten-revision repeated-edit workload p95 fell from 5,880 to 4,524 B. These are stored object lengths, not filesystem block sizes; the read counts measure the structure, not S3 request latency.

Reproduce with the fresh-store `import.sh` and `chunk_edits` commands below. The multi-region writer uses the existing format, so old readers can resolve its patches; a fresh import is necessary to compare encodings for content already interned in another run.

## Prefix/suffix baseline: depth 8 and Git compression control

On the same 2,381-commit ripgrep history, increasing the maximum patch depth from 4 to 8 reduced stored bytes from **60,177,493 to 59,497,633** (1.13%). The reader verified all 5,207 files and 12,119 composites. There were 3,372 patched leaves, maximum observed depth 8, and 33,499 repository objects. Median uncached full-read visits rose from 6 to 7, still 5 distinct objects. The centered 500-byte read stayed at 2. Isolated 500-byte edit results were unchanged; repeated edits within 1,000 bytes rose from 91/160 to 97/160 and p95 fell from 6,540 to 5,880 bytes.

| Same history | Bytes |
|---|---:|
| Original packed bare Git repository | 6,791,446 |
| Bare Git repository, identical deltas with zlib level 0 | 15,802,275 |
| Garnet, depth 8, no general-purpose compression | 59,497,633 |
| Fully resolved Git object bodies (logical payload only) | 128,750,029 |

`node benchmarks/chunking/git-uncompressed.mjs "$tmp/full.git" "$tmp"` makes a temporary copy of the single-pack bare repo, inflates each original full object or delta instruction stream, writes it with DEFLATE stored blocks, fixes pack offsets and checksum, rebuilds the Git indexes, and runs `git fsck --full`. The resulting pack itself is 15,172,489 bytes. Inflated blob representations account for 12,947,434 payload bytes versus 40,910,928 bytes in Garnet's `content/blob` records. Fully resolving all deltas gives 123,976,119 bytes of unique file bodies, 3,276,770 bytes of directory trees, and 1,497,140 bytes of commits; these are logical sizes, not a repository footprint.

## Composite CDC leaves: depth 4 baseline

All 2,381 commits of `3e85c6c148fdce38a99ceeb9d2780dc7b03b4a4f` were replayed with the parent file as the CDC edit base. An independent reader checked the domain-separated SHA-256 of all **12,119** composites against their resolved bytes, matched all **5,207** Git blobs, and checked a central 500-byte range of each file. **3,243** leaves used patches. The maximum observed patch depth was four.

| Full ripgrep history | Prior recursive format | Composite format |
|---|---:|---:|
| Total stored bytes | 80,768,849 | 60,177,493 |
| Stored objects | 33,499 | 33,499 |
| File allocation on test tmpfs | 186,253,312 B | 168,787,968 B |
| Median uncached full-read object visits | 4 | 6 |
| Median bytes added by isolated 500 B edit | 3,699 | 956 |
| p95 bytes added by isolated 500 B edit | 8,630 | 3,316 |
| Isolated edits within 1,000 B | 18/192 | 96/192 |

An uncached full-file read visited **5 distinct objects** at the median (6 visits counting repeated references). A centered 500-byte read visited **2**. These are structural counts, not S3 latency measurements. For 160 repeated replacements (ten per sampled file, retaining history and counting depth resets), 91 were within 1,000 B; median 956 B, p95 6,540 B, maximum 15,812 B. In the isolated set, maximum was 20,464 B. A separate 500-byte insertion crossing the 64 KiB tier added 66,324 B.

To reproduce, build the current `gn` and use the single-tip Git repo and signing key described below. Use a fresh Garnet store: the composite format changes blob IDs and rejects previous blob records.

```bash
GN="$PWD/target/debug/gn" bash benchmarks/chunking/import.sh "$tmp/new-store" "$tmp/full.git" "$tmp/key"
BENCH_REPO="$tmp/full.git" BENCH_TIER=65536 cargo test -p garnet-store --bench chunk_edits -- --ignored --nocapture
```

## Previous recursive layout: 4 KiB through 64 KiB

A fresh full-history import with the unified `content/blob` layout, 64 references per index leaf, and the original 32 KiB target above 64 KiB stored **80,768,849 bytes in 33,499 objects**. The single-tip bare Git input contained **6,791,446 bytes** of files, including its 6,161,660-byte `.pack`; neither size includes a checkout. The median uncached Garnet full-file read visited **4 objects**. Allocated Garnet file bytes were 186,253,312. All 5,207 unique file bodies were reconstructed and verified against Git. No `chunks/` or `blob-index/` objects were created.

For the 192 isolated 500-byte edits the median increase was **3,699 bytes**, p95 **8,630**, and maximum **20,022**; 18 stayed within 1,000 bytes. A separate 500-byte insertion across the 64 KiB tier boundary added 66,170 bytes. To reproduce the import using this implementation, point `GN` at its binary and run `import.sh <fresh-store> <single-tip.git> <benchmark-key>`.

## Earlier profile sweep

[All 30 prefix profiles and twelve full-history profiles](history.tsv) · [Isolated edit distributions](edits.tsv). All full-history imports verified 5,207 unique blobs; 4,779 were under 64 KiB.

| Full-history profile (target / leaf refs) | Stored bytes | Objects | Median uncached full-read objects |
|---|---:|---:|---:|
| Current layout | 125,222,494 | 27,651 | 1 |
| FastCDC 256 B / 8 | 39,549,323 | 113,706 | 56 |
| FastCDC 256 B / 16 | 39,718,407 | 92,982 | 48 |
| Buzhash 256 B / 16 | 40,160,693 | 95,760 | 48 |
| Buzhash 512 B / 8 | 40,243,077 | 78,587 | 29 |
| FastCDC 512 B / 16 | 41,409,851 | 69,357 | 25 |

The five candidate rows above use a 984-byte raw cutoff and a 1 MiB upper tier. FastCDC 256 B / 8 minimizes total object bytes among the tested profiles (−68.4%). The 16-reference variant uses just 169,084 more bytes with 20,724 fewer objects. For comparison, limiting fine FastCDC to 64 KiB with 64-reference leaves used 62,607,649 bytes. The unpatched full baseline was 125,222,478 bytes; rerunning baseline settings with the benchmark binary differed by only 16 bytes of operation metadata. The table uses the same binary for all rows.

**A 500-byte edit does not stay under 1,000 bytes in general.** FastCDC 256 B / 8 did so in 26 of 192 cases; median 1,482 B, p95 2,940 B, max 7,334 B. Baseline median was 4,923 B and p95 51,440 B. A synthetic 500-byte insert that crossed the 1 MiB tier added 1,050,461 B. Picking a threshold above the observed corpus avoids the cliff in the history benchmark, but cannot eliminate it in production.

**Backend matters.** Summed file allocation (`st_blocks × 512`, excluding directory blocks) on the test tmpfs was 211,128,320 B for the baseline and 466,767,872 B for the payload-byte winner. The extra loose objects reverse the result on this filesystem. For a loose local store, benchmark packing or inline references before adopting these constants; for an object store the remaining tradeoff is request count and any provider-specific minimum billable size.

### 1 KiB follow-up: fewer objects per read

With the same 984-byte raw cutoff and 1 MiB tier, **all four 1 KiB profiles reduced the median uncached full read to 13 objects**, versus 25 for FastCDC 512 B / 16. Leaf capacity is the maximum number of chunk references (each a length and a chunk ID) in one bottom-level index object. Increasing capacity reduces the number of index objects on disk, but need not reduce the median read further.

| Algorithm / leaf capacity | Repository bytes | Objects | Median / p95 bytes added by a 500-byte edit |
|---|---:|---:|---:|
| FastCDC / 16 | 44,955,170 | 54,314 | 1,898 / 5,751 |
| FastCDC / 64 | 45,848,336 | 49,346 | 1,908 / 5,844 |
| Buzhash / 16 | 45,145,970 | 52,956 | 1,742 / 5,687 |
| Buzhash / 64 | 46,025,518 | 48,420 | 1,791 / 5,687 |

FastCDC / 64 retained the existing chunker and leaf capacity, used 63.4% fewer payload bytes than the current layout, and used 203,149,312 allocated file bytes on the test tmpfs (baseline: 211,128,320). Only 29 of 192 edit trials stayed within 1,000 bytes for that profile.

## Reproduce

Use a disposable checkout of Garnet at `47b40f1035f646571ae5bc6cd59a1f704100a2db`. The patch is experimental: settings affect chunk boundaries and are **not a production format**. Apply it only in the disposable checkout. Commands below assume Bash, Git, Node, ssh-keygen, and the normal Garnet build prerequisites, including the WASM linker. Run from the original checkout; `$tmp` should have several GiB of free space.

```bash
tmp=$(mktemp -d)
bench=$PWD/benchmarks/chunking
git worktree add --detach "$tmp/src" 47b40f1035f646571ae5bc6cd59a1f704100a2db
git -C "$tmp/src" apply "$bench/benchmark-only.patch"
cp "$bench/edits.rs" "$tmp/src/crates/garnet-store/tests/chunk_bench.rs"
export CARGO_TARGET_DIR="$tmp/target"
cargo build --locked --manifest-path "$tmp/src/Cargo.toml" -p garnet-cli --bin gn --no-default-features
export GN="$tmp/target/debug/gn"
ssh-keygen -q -t ed25519 -N '' -f "$tmp/key"
git init -q --bare -b master "$tmp/full.git"
git -C "$tmp/full.git" fetch --no-tags https://github.com/BurntSushi/ripgrep 3e85c6c148fdce38a99ceeb9d2780dc7b03b4a4f:refs/heads/master
git init -q --bare -b master "$tmp/prefix.git"
git -C "$tmp/prefix.git" fetch --no-tags "$tmp/full.git" f858828f619d85447c3000e246e0fc7c13c5155e:refs/heads/master
node "$bench/sweep.mjs" "$tmp/prefix.git" "$tmp/full.git" "$tmp/key" "$tmp/stores"
```

The sweep compares a 722-commit prefix, promotes the top three by bytes and the best representatives of each algorithm, the 64 KiB tier and smaller leaves, then includes controls on the full 2,381-commit history. The original run parallelized independent imports and used an unpatched baseline binary on the full history. Each run has a fresh store, one branch, no tags, the same signing key and operation arguments. `measure.mjs` independently reconstructs every stored blob through its rope, hashes it with Git's SHA-1 blob framing, and checks the set against `git rev-list --objects HEAD`. Median cold-read objects counts a blob record plus every visited index and chunk reference for a full read without caching; it is not a latency measurement.

## Parameters

`BENCH_RAW` is the inclusive raw cutoff. Up through `BENCH_TIER`, FastCDC v2020 uses min = target/2 and max = max(1,024, 2 × target); Buzhash uses a 32-byte window, a deterministic table, min = target/2, a target−1 mask and max = 2 × target. Above the tier, both use the production 16/32/64 KiB FastCDC profile. The target is a boundary parameter, not the measured mean. `BENCH_LEAF` is the maximum number of references per rope leaf. All candidate versions are independently readable. The full history's largest blob is 594,933 bytes, so the 1 MiB tier exercises fine chunking across the entire corpus.

## Isolated edit measurement

Use the same patched checkout. Set `BENCH_BUZ=1` for Buzhash; leave it **unset** for FastCDC.

```bash
env BENCH_REPO="$tmp/full.git" BENCH_RAW=984 BENCH_TIER=1048576 BENCH_AVG=256 BENCH_LEAF=16 \
  cargo test --manifest-path "$tmp/src/Cargo.toml" -p garnet-store --test chunk_bench -- --ignored --nocapture
```

The test samples 32 distinct file bodies evenly by rank in the sorted 500–65,535-byte files at HEAD. Each trial starts with only the base file in a fresh store. It inserts or replaces 500 deterministic pseudorandom bytes at the start, middle or end, calls `write_blob_from_base` (chunk reuse only), verifies the readback, and measures the increase in stored object bytes. These numbers include indexes and exclude unrelated repository metadata. Two separate synthetic insertions force an exact raw/tier cutoff crossing; they are excluded from the 192-trial distribution.
