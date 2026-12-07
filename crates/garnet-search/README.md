# garnet-search

One search covers file contents and commit descriptions in the revisions a
revset selects:

```rust
SearchQuery {
    revisions: RevsetQuery::parse("main..@")?, // default: `::@`
    text: "needle".into(),
    search_files: true, // file hits
    search_text: true,  // commit hits
    ..Default::default()
}
```

`RevsetQuery` (in `garnet-core`) is jj's revset syntax as a typed tree. It is
sent unresolved, so `::@` costs the same whether it selects ten commits or a
million, and it is evaluated by jj where the index lives: aliases, filesets,
`at_operation()` and `@` mean what they mean to `jj log -r`. The workspace is
chosen by the caller; the revset only selects revisions within its view.
Exactly the selected revisions are searched. A file is searched as it stands
in a revision, not as a diff, and a version shared by several revisions is
reported once, at the newest of them.

`search` returns a lazy async stream. The first poll pins an operation: the
one given, else the workspace's head (a workspace with several heads has no
one view, and the search fails until one is chosen). Every event names that
operation and the whole stream is resolved there, however the workspace moves
meanwhile; pass it back to search the same view again. `Indexing` means
results are pending; leave the stream open and await the next event. Commit
hits come first, newest first, then file hits, those of the newest revisions
first. `Complete` means the selection was exhausted. Dropping the stream
stops requesting batches; already scheduled index construction can serve
other queries. The query `limit` sets the batch size (default 50, maximum
200), not the length of the stream. Use `take` or stop polling to consume
fewer results. Errors are terminal, not empty results.

The daemon owns the index in mounted mode and evaluates the revset there; a
direct-store session embeds the same engine. The disposable database is under
`$XDG_CACHE_HOME/garnet/code-search/<store-url-hash>/search-v2.sqlite`
(`~/.cache` by default). No index files are stored in commits or in S3.
SQLite WAL readers see committed snapshots. Workers ingest immutable objects
on demand: commit metadata for every selected revision, and trees and file
text only when `search_files` is set. Directory entries, file text and commit
metadata are shared across workspaces and selections.

Literal queries of three or more characters use case-sensitive FTS5 trigram
postings. Regexes and shorter patterns require verification against candidate
text. Path-only searches include regular binary files; content searches cover
UTF-8, NUL-free regular files up to 2 MiB. Unresolved file conflicts, symlinks
and submodules are not indexed. File results give one hit per matching line.
Each batch has a query deadline; narrow expensive queries with the revset or
a path filter.
