use std::io::Write as _;
use std::path::PathBuf;

use garnet_daemon::{DaemonConfig, RunningDaemon};
use tokio::signal::unix::{SignalKind, signal};

use crate::cli_util::CommandHelper;
use crate::command_error::{CommandError, user_error};
use crate::ui::Ui;

/// Mount and serve a Garnet workspace
///
/// Use -S to select a store, or use the store and workspace of an existing
/// mount (the current directory or -R). Use -W to select an existing
/// workspace. With no workspace selected, the mount starts empty.
///
/// Runs in the foreground until interrupted, then unmounts. Files written in
/// the mount are recorded in the working-copy commit when the mount has
/// been idle for a moment, on fsync, and on exit. Paths matched by
/// `.gitignore` stay on this machine and are gone after unmounting.
///
/// The commits made for those writes carry your `user.name` and
/// `user.email` as committer and are signed, so both must be set, along
/// with a signing key that works without prompting (`signing.backend`,
/// `signing.key`).
///
/// Requires Linux FUSE-over-io_uring support and fusermount3.
#[derive(clap::Args, Clone, Debug)]
pub(crate) struct MountArgs {
    /// Store for local/ workspace heads and metadata (e.g. s3://bucket/prefix; defaults to memory)
    #[arg(long, value_name = "STORE_URL")]
    local: Option<String>,
    /// Directory the workspace appears in (created if missing)
    path: PathBuf,
    /// Directory for local state (defaults to a per-workspace cache directory)
    #[arg(long)]
    state_dir: Option<PathBuf>,
}

pub(crate) fn cmd_mount(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &MountArgs,
) -> Result<(), CommandError> {
    let target = command.workspace_loader()?;
    let mount_point = command.cwd().join(&args.path);
    let config = DaemonConfig {
        store_url: target.store_url().to_owned(),
        workspace_id: target.selected().map(|id| id.to_string()),
        local_store_url: args.local.clone(),
        mount_point: mount_point.clone(),
        state_dir: args.state_dir.as_ref().map(|dir| command.cwd().join(dir)),
        snapshot_idle: None,
    };
    let settings = command.settings().clone();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut terminate = signal(SignalKind::terminate())?;
        std::fs::create_dir_all(&mount_point).map_err(|err| {
            user_error(format!(
                "Cannot create mount point {}: {err}",
                mount_point.display()
            ))
        })?;
        let daemon = RunningDaemon::start(config, &settings)
            .await
            .map_err(user_error)?;
        let status = if daemon.info().workspace_id.is_some() {
            writeln!(
                ui.status(),
                "Serving workspace {} at {}",
                daemon.info().workspace_name,
                mount_point.display()
            )
        } else {
            writeln!(
                ui.status(),
                "Mounted {} with no workspace selected. Use `gn workspace switch` to select one.",
                mount_point.display()
            )
        };
        if status.is_ok() {
            tokio::select! {
                _ = interrupt.recv() => daemon.shutdown(),
                _ = terminate.recv() => daemon.shutdown(),
                _ = daemon.stopped() => {}
            }
        } else {
            daemon.shutdown();
        }
        daemon.wait().await.map_err(user_error)?;
        status?;
        Ok(())
    })
}
