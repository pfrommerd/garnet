# Garnet web

```sh
# In a separate terminal, if a workspace isn't already mounted:
garnet mount s3://bucket/repo /path/to/mount

# From inside a mounted workspace (or use garnet -R /path/to/mount web)
garnet web

# Browse the trunk without mounting a workspace
garnet web --store s3://bucket/repo
# Or a directory-based store:
garnet web --store file:///path/to/store
```

Open the printed loopback URL. By default the OS chooses a free port; pass
`--port 3000` for a stable URL. This is a local tool, not an authenticated web
service. Use the printed address as-is rather than a hostname or reverse proxy.

The default workspace view follows the daemon's last recorded `@` on reload;
unsnapshotted changes aren't shown. The trunk view prefers `main` or `master`
when available and can also browse remote bookmarks or visible heads. Drilldown
links pin a commit ID so they don't move with a bookmark or a working copy.
The browser does not take snapshots, create workspaces, or reconcile operation
heads. It may populate local object and index caches.

The CLI opens the source and passes a `jj_lib::repo::RepoLoader` to this crate.
The browser uses jj-lib for all repository access and has no dependency on the
Garnet daemon client or object-store implementation. Topcoat renders the HTML;
its UI button and badge are vendored and adapted to the embedded stylesheet,
so no Node, Tailwind, or Topcoat CLI is needed to build or run Garnet.
