# garnet-search

`garnet-core::Workspace` extends `Search`. `search_files` and `search_commits`
return lazy async streams. The first poll resolves the scope. `Indexing` means
more results may follow; leave the stream open and await the next event.
`Hit` carries an immutable commit ID. `Complete` means the pinned scope was
exhausted. Dropping the stream stops requesting batches; already scheduled
index construction can serve other queries. The query `limit` sets the batch
size (default 50, maximum 200), not the length of the stream. Use `take` or
stop polling to consume fewer results. Errors are terminal, not empty results.

The daemon owns the index in mounted mode; a direct-store session embeds the
same engine. The disposable database is under
`$XDG_CACHE_HOME/garnet/code-search/<store-url-hash>/search-v1.sqlite`
(`~/.cache` by default). No index files are stored in commits or in S3.
SQLite WAL readers see committed snapshots. Workers ingest immutable objects
on demand and publish coverage markers after indexing their dependencies.
Directory entries, file text and commit metadata are shared across workspaces.

Literal queries of three or more characters use case-sensitive FTS5 trigram
postings. Regexes and shorter patterns require verification against candidate
text. Path-only searches include regular binary files; content searches cover
UTF-8, NUL-free regular files up to 2 MiB. Unresolved file conflicts, symlinks
and submodules are not indexed. File results give one hit per matching line;
history deduplicates identical `(path, blob)` versions. The checkout's matches
come first and may be streamed before historical backfill finishes. Commit
metadata can be searched without indexing file contents. Each batch has a
query deadline; narrow expensive queries with a revision or path filter.
