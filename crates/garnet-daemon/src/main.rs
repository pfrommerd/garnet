//! `garnet-daemon`: mounts one workspace and serves it to `garnet`.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use garnet_daemon::DaemonConfig;
use garnet_daemon::RunningDaemon;

/// Mount a workspace of a Garnet store and serve it to the `garnet` command
///
/// Runs in the foreground until interrupted. The workspace files are read-only
/// for now. Requires Linux FUSE-over-io_uring support and fusermount3.
/// The store is created on first use.
#[derive(Parser, Debug)]
#[command(version)]
struct Args {
    /// Store location, e.g. `s3://bucket/repo` or `file:///path/to/store`
    store_url: String,
    /// Directory the workspace appears in
    mount_point: PathBuf,
    /// Workspace to mount, created if the store doesn't have it. A new
    /// workspace with a generated id is created when omitted
    #[arg(long, short)]
    workspace: Option<String>,
    /// Directory for local state such as the commit index (defaults to a
    /// per-workspace directory under the user's cache directory)
    #[arg(long)]
    state_dir: Option<PathBuf>,
}

fn report(err: &dyn std::error::Error) -> ExitCode {
    eprintln!("Error: {err}");
    let mut source = err.source();
    while let Some(err) = source {
        eprintln!("Caused by: {err}");
        source = err.source();
    }
    ExitCode::FAILURE
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();
    let args = Args::parse();
    let settings = match garnet_daemon::default_settings() {
        Ok(settings) => settings,
        Err(err) => return report(&err),
    };
    if let Err(err) = std::fs::create_dir_all(&args.mount_point) {
        return report(&err);
    }
    let config = DaemonConfig {
        store_url: args.store_url,
        workspace_id: args.workspace,
        mount_point: args.mount_point,
        state_dir: args.state_dir,
    };
    let daemon = match RunningDaemon::start(config, &settings).await {
        Ok(daemon) => daemon,
        Err(err) => return report(&err),
    };
    eprintln!(
        "Serving workspace {} of {} at {}",
        daemon.info().workspace_id,
        daemon.info().store_url,
        daemon.socket_path().display()
    );

    let mut terminate =
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(signal) => signal,
            Err(err) => return report(&err),
        };
    let stopped = daemon.stopped();
    tokio::select! {
        _ = tokio::signal::ctrl_c() => daemon.shutdown(),
        _ = terminate.recv() => daemon.shutdown(),
        _ = stopped => {}
    }
    match daemon.wait().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => report(&err),
    }
}
