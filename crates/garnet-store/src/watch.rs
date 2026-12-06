use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use futures::stream;
use garnet_core::{HeadEvent, HeadSubscription, Result};
use notify::{EventKind, RecursiveMode, Watcher as _};
use tokio::sync::{broadcast, watch};

/// Optional external notification transport (for example an S3 fan-out relay).
/// Keys are relative to the configured repository root, not to the bucket.
#[async_trait]
pub trait HeadFeed: std::fmt::Debug + Send + Sync {
    async fn subscribe(&self, prefix: &str) -> Result<HeadSubscription>;
}

#[derive(Debug)]
pub(crate) struct UnixHeadFeed {
    pub socket: PathBuf,
    pub repository: String,
}

#[async_trait]
impl HeadFeed for UnixHeadFeed {
    async fn subscribe(&self, prefix: &str) -> Result<HeadSubscription> {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
        use tokio::net::UnixStream;

        let socket = self.socket.clone();
        let request = format!("watch {} {prefix}/\n", self.repository);
        let lines = crate::remote::runtime()
            .spawn(async move {
                tokio::time::timeout(std::time::Duration::from_secs(5), async move {
                    let mut stream = UnixStream::connect(socket).await?;
                    stream.write_all(request.as_bytes()).await?;
                    let mut lines = BufReader::new(stream).lines();
                    if lines.next_line().await?.as_deref() != Some("ready") {
                        return Err(std::io::Error::other(
                            "head relay did not acknowledge subscription",
                        ));
                    }
                    Ok(lines)
                })
                .await
            })
            .await???;
        Ok(Box::pin(stream::unfold(lines, |mut lines| async move {
            let event = match lines.next_line().await.ok()??.as_str() {
                "changed" => HeadEvent::Changed,
                "resync" => HeadEvent::ResyncRequired,
                _ => return None,
            };
            Some((event, lines))
        })))
    }
}

pub(crate) fn memory_stream(
    receiver: broadcast::Receiver<object_store::path::Path>,
    prefix: object_store::path::Path,
) -> HeadSubscription {
    Box::pin(stream::unfold(
        (receiver, prefix),
        |(mut receiver, prefix)| async move {
            loop {
                match receiver.recv().await {
                    Ok(key) if key.prefix_matches(&prefix) => {
                        return Some((HeadEvent::Changed, (receiver, prefix)));
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        return Some((HeadEvent::ResyncRequired, (receiver, prefix)));
                    }
                    Err(broadcast::error::RecvError::Closed) => return None,
                }
            }
        },
    ))
}

const HEAD_SIGNAL: &str = ".changed";

/// Database commits are not a portable filesystem notification source.
/// Atomically replace a marker after committing so other processes can wake up.
pub(crate) fn signal(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    tempfile::NamedTempFile::new_in(dir)?.persist(dir.join(HEAD_SIGNAL))?;
    Ok(())
}

pub(crate) fn signal_directory(path: &Path) -> Result<HeadSubscription> {
    watch_directory(path, |name| name == HEAD_SIGNAL)
}

pub(crate) fn filesystem(path: &Path) -> Result<HeadSubscription> {
    watch_directory(path, |name| {
        name.len() == crate::op_archive::OPERATION_ID_LENGTH * 2
            && name.bytes().all(|b| b.is_ascii_hexdigit())
    })
}

fn watch_directory(
    path: &Path,
    matches_file: impl Fn(&str) -> bool + Send + 'static,
) -> Result<HeadSubscription> {
    // The head directory is created before registering. Garnet never removes
    // these directories when advancing a log.
    std::fs::create_dir_all(path)?;
    let dir = path.canonicalize()?;
    let log = dir.parent().expect("head log has a parent").to_owned();
    let (tx, rx) = watch::channel(HeadEvent::Changed);
    let mut watcher =
        notify::recommended_watcher(move |event: notify::Result<notify::Event>| match event {
            Ok(event) if event.need_rescan() => {
                tx.send_replace(HeadEvent::ResyncRequired);
            }
            Ok(event)
                if !matches!(event.kind, EventKind::Access(_))
                    && event.paths.iter().any(|path| {
                        path == &dir
                            || (path.parent() == Some(dir.as_path())
                                && path
                                    .file_name()
                                    .and_then(|n| n.to_str())
                                    .is_some_and(&matches_file))
                    }) =>
            {
                tx.send_replace(HeadEvent::Changed);
            }
            Err(_) => {
                tx.send_replace(HeadEvent::ResyncRequired);
            }
            _ => {}
        })?;
    // Watch the log directory as well so a replacement of op_heads does not
    // leave us attached to an unlinked inotify inode.
    watcher.watch(&log, RecursiveMode::Recursive)?;
    let watcher = Arc::new(watcher);
    Ok(Box::pin(stream::unfold(
        (rx, watcher),
        |(mut rx, watcher)| async move {
            rx.changed().await.ok()?;
            let event = *rx.borrow_and_update();
            Some((event, (rx, watcher)))
        },
    )))
}
