use std::io::Write as _;
use std::net::Ipv4Addr;
use std::sync::Arc;

use garnet_store::repository::ObjectStoreRepository;
use tokio::net::TcpListener;
use url::Url;

use crate::cleanup_guard::CleanupGuard;
use crate::cli_util::CommandHelper;
use crate::command_error::{CommandError, user_error};
use crate::ui::Ui;

/// Serve a read-only repository browser on loopback
#[derive(clap::Args, Clone, Debug)]
pub(crate) struct WebArgs {
    /// Browse the trunk of this Garnet object store instead of the mounted workspace
    #[arg(long, value_name = "URL", conflicts_with = "repository")]
    store: Option<String>,
    /// Loopback port (0 chooses an available port)
    #[arg(long, default_value_t = 0)]
    port: u16,
}

pub(crate) fn cmd_web(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &WebArgs,
) -> Result<(), CommandError> {
    if command.global_args().at_operation.is_some() {
        return Err(user_error("The web browser does not accept --at-operation"));
    }
    let _cache;
    let (loader, workspace, title) = if let Some(store) = &args.store {
        let url = Url::parse(store).map_err(|_| user_error("Invalid Garnet store URL"))?;
        if !url.username().is_empty() || url.password().is_some() || url.query().is_some() {
            return Err(user_error(
                "Use environment credentials, not credentials in the store URL",
            ));
        }
        let title = url
            .path_segments()
            .and_then(|segments| segments.filter(|s| !s.is_empty()).next_back())
            .or_else(|| url.host_str())
            .unwrap_or("Repository")
            .to_owned();
        // This is only a local cache and pointer to the trunk, not a new
        // workspace. Do not call open_workspace(), which can write to the store.
        let cache = tempfile::tempdir()?;
        let repo_dir = cache.path().join("repo");
        _cache = CleanupGuard::new(move || drop(cache));
        let repository =
            Arc::new(ObjectStoreRepository::from_url(store, &repo_dir).map_err(repo_error)?);
        let trunk = repository.trunk();
        let loader = garnet_repo::repo_loader(command.settings(), repository, trunk, None)
            .map_err(repo_error)?;
        (loader, None, title)
    } else {
        let workspace = command.load_workspace()?;
        let title = workspace.workspace_root().file_name().map_or_else(
            || "Repository".to_owned(),
            |name| name.to_string_lossy().into_owned(),
        );
        (
            workspace.repo_loader().clone(),
            Some(workspace.workspace_name().to_owned()),
            title,
        )
    };

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, args.port))
            .await
            .map_err(user_error)?;
        {
            let mut out = ui.stdout();
            writeln!(out, "http://{}/", listener.local_addr()?)?;
            out.flush()?;
        }
        garnet_web::serve(listener, loader, workspace, title)
            .await
            .map_err(user_error)
    })
}

fn repo_error(err: garnet_repo::Error) -> CommandError {
    user_error(garnet_api::wire::error_chain(err.as_ref()))
}
