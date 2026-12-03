use std::io::Write as _;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use tokio::net::TcpListener;

use crate::cli_util::CommandHelper;
use crate::command_error::{CommandError, user_error};
use crate::ui::Ui;

/// Browse and search repository history, and edit workspace issues
#[derive(clap::Args, Clone, Debug)]
pub(crate) struct WebArgs {
    /// IP address to bind (0.0.0.0 for all IPv4 interfaces)
    #[arg(long, default_value = "127.0.0.1")]
    ip: IpAddr,
    /// Hostname accepted in the browser URL (defaults to the bind IP, or loopback for wildcard binds)
    #[arg(long, value_parser = browser_host)]
    host: Option<String>,
    /// TCP port (0 chooses an available port)
    #[arg(long, default_value_t = 0)]
    port: u16,
}

fn browser_host(value: &str) -> Result<String, String> {
    if let Ok(ip) = value.parse::<IpAddr>() {
        return Ok(url_host(ip));
    }
    if let Some(ip) = value
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .and_then(|s| s.parse::<Ipv6Addr>().ok())
    {
        return Ok(url_host(ip.into()));
    }
    let name = value.strip_suffix('.').unwrap_or(value);
    if name.len() <= 253
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
    {
        return Ok(value.to_ascii_lowercase());
    }
    Err("expected a hostname or IP address without a scheme, port, or path".into())
}

fn url_host(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(addr) => addr.to_string(),
        IpAddr::V6(addr) => format!("[{addr}]"),
    }
}

pub(crate) fn cmd_web(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &WebArgs,
) -> Result<(), CommandError> {
    if command.global_args().at_operation.is_some() {
        return Err(user_error("The web browser does not accept --at-operation"));
    }
    let session = command.workspace_loader()?;
    let repository = session.repository();
    let selected = session.selected();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let listener = TcpListener::bind((args.ip, args.port))
            .await
            .map_err(user_error)?;
        let host = args.host.clone().unwrap_or_else(|| {
            url_host(match args.ip {
                IpAddr::V4(ip) if ip.is_unspecified() => Ipv4Addr::LOCALHOST.into(),
                IpAddr::V6(ip) if ip.is_unspecified() => Ipv6Addr::LOCALHOST.into(),
                ip => ip,
            })
        });
        let port = listener.local_addr()?.port();
        let authority = if port == 80 {
            host
        } else {
            format!("{host}:{port}")
        };
        {
            let mut out = ui.stdout();
            writeln!(out, "http://{authority}/")?;
            out.flush()?;
        }
        garnet_web::serve(
            listener,
            authority,
            repository,
            command.settings().clone(),
            selected,
        )
        .await
        .map_err(user_error)
    })
}
