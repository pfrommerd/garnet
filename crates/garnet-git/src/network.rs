//! Gitoxide fetch transport; remote pushes use Git until gix supports send-pack.
use crate::sync::{GitSyncError, other};
use std::{collections::HashMap, path::Path, process::Command};

#[derive(Clone, Copy)]
pub(crate) enum Network {
    Ssh,
    Http,
    Https,
    Git,
}
impl Network {
    pub(crate) fn for_url(url: &str) -> Option<Self> {
        if let Some((scheme, _)) = url.split_once("://") {
            return match scheme {
                "git" if cfg!(feature = "ssh") || cfg!(feature = "https") => Some(Self::Git),
                "ssh" | "git+ssh" | "ssh+git" if cfg!(feature = "ssh") => Some(Self::Ssh),
                "http" if cfg!(feature = "https") => Some(Self::Http),
                "https" if cfg!(feature = "https") => Some(Self::Https),
                _ => None,
            };
        }
        let (host, path) = url.split_once(':')?;
        (cfg!(feature = "ssh")
            && !host.is_empty()
            && !host.contains('/')
            && (!path.starts_with(':') || host.contains('[')))
        .then_some(Self::Ssh)
    }
    fn command(self) -> Command {
        let mut git = Command::new("git");
        git.env(
            "GIT_ALLOW_PROTOCOL",
            match self {
                Self::Git => "git",
                Self::Ssh => "ssh",
                Self::Https => "https",
                Self::Http => "http:https",
            },
        );
        git
    }
    fn format(self, root: &Path, url: &str) -> Result<gix::hash::Kind, GitSyncError> {
        #[cfg(any(feature = "ssh", feature = "https"))]
        {
            use gix::remote::Direction::Fetch;
            let probe = crate::scratch::scratch(root, gix::hash::Kind::Sha1)?;
            let remote = probe
                .remote_at(url)?
                .with_refspecs(["refs/heads/*:refs/remotes/probe/*"], Fetch)?;
            let (map, _) = remote
                .connect(Fetch)?
                .ref_map(gix::progress::Discard, Default::default())?;
            Ok(map.object_hash)
        }
        #[cfg(not(any(feature = "ssh", feature = "https")))]
        {
            let _ = (root, url);
            Err(other("network fetch disabled"))
        }
    }
    pub(crate) fn fetch(
        self,
        root: &Path,
        url: &str,
        key: &str,
    ) -> Result<
        (
            gix::Repository,
            std::collections::BTreeMap<String, gix::ObjectId>,
        ),
        GitSyncError,
    > {
        #[cfg(any(feature = "ssh", feature = "https"))]
        {
            use gix::{bstr::ByteSlice as _, remote::Direction::Fetch};
            let mut repo = crate::scratch::scratch(root, self.format(root, url)?)?;
            repo.committer_or_set_generic_fallback()?;
            let remote = repo.remote_at(url)?.with_refspecs(
                [format!("+refs/heads/*:refs/remotes/{key}/*").as_str()],
                Fetch,
            )?;
            let result = remote
                .connect(Fetch)?
                .prepare_fetch(gix::progress::Discard, Default::default())?
                .receive(gix::progress::Discard, &Default::default())?;
            let mut refs = std::collections::BTreeMap::new();
            for r in result.ref_map.remote_refs {
                let (name, oid, peeled) = r.unpack();
                if let Some(name) = name.as_bytes().strip_prefix(b"refs/heads/")
                    && let Some(id) = peeled.or(oid)
                {
                    refs.insert(
                        std::str::from_utf8(name).map_err(other)?.to_owned(),
                        id.to_owned(),
                    );
                }
            }
            drop(remote);
            Ok((repo, refs))
        }
        #[cfg(not(any(feature = "ssh", feature = "https")))]
        {
            let _ = (root, url, key);
            Err(other("network fetch disabled"))
        }
    }
    /// Negotiate incrementally in scratch, but only count commits reachable
    /// from this destination's current advertised refs (including tags).
    pub(crate) fn push_destination(
        self,
        root: &Path,
        url: &str,
        key: &str,
    ) -> Result<(gix::Repository, std::collections::HashSet<gix::ObjectId>), GitSyncError> {
        let repo = crate::scratch::scratch(root, self.format(root, url)?)?;
        let refs = format!("refs/garnet/dest/{key}/*");
        run(self.command().arg("-C").arg(repo.git_dir()).args([
            "fetch",
            "--quiet",
            "--atomic",
            "--prune",
            "--no-tags",
            "--no-write-fetch-head",
            "--",
            url,
            &format!("+refs/*:{refs}"),
        ]))?;
        let list = self
            .command()
            .arg("-C")
            .arg(repo.git_dir())
            .args(["rev-list", &format!("--glob={refs}")])
            .output()?;
        if !list.status.success() {
            return Err(other(format!(
                "cannot enumerate destination commits: {}",
                String::from_utf8_lossy(&list.stderr)
            )));
        }
        let commits = list
            .stdout
            .split(|&b| b == b'\n')
            .filter(|l| !l.is_empty())
            .map(gix::ObjectId::from_hex)
            .collect::<Result<_, _>>()
            .map_err(other)?;
        Ok((repo, commits))
    }
    pub(crate) fn push(
        self,
        repo: &gix::Repository,
        url: &str,
        refs: &[String],
        expected: &HashMap<String, Option<gix::ObjectId>>,
    ) -> Result<(), GitSyncError> {
        let mut cmd = self.command();
        cmd.arg("-C")
            .arg(repo.git_dir())
            .args(["push", "--no-follow-tags"]);
        if refs.len() > 1 {
            cmd.arg("--atomic");
        }
        for (name, id) in expected {
            cmd.arg(format!(
                "--force-with-lease={name}:{}",
                id.map(|id| id.to_string()).unwrap_or_default()
            ));
        }
        // A leading '+' would override the lease. Let the explicit expected
        // OID (or expected absence) alone authorize non-fast-forward updates.
        run(cmd
            .args(["--", url])
            .args(refs.iter().map(|s| s.trim_start_matches('+'))))
    }
}
fn run(cmd: &mut Command) -> Result<(), GitSyncError> {
    let status = cmd
        .status()
        .map_err(|err| other(format!("Cannot run git for network transfer: {err}")))?;
    if status.success() {
        Ok(())
    } else {
        Err(other(format!("Git network transfer failed ({status})")))
    }
}
