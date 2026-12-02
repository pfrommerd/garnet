//! Settings for the commits and operations the daemon writes itself.

use jj_lib::config::ConfigLayer;
use jj_lib::config::ConfigSource;
use jj_lib::settings::UserSettings;
use jj_lib::signing_factory::signer_from_settings;

use crate::DaemonError;

/// Checks that the settings a mount was started with name an author and can
/// sign, and returns them with signing forced.
///
/// The daemon records what is written through the mount as commits. They
/// carry the mounting user as committer, and every one of them is signed.
pub(crate) fn daemon_settings(user: &UserSettings) -> Result<UserSettings, DaemonError> {
    if user.user_name().is_empty() || user.user_email().is_empty() {
        return Err(DaemonError::NoAuthor);
    }
    let mut config = user.config().clone();
    let mut layer = ConfigLayer::empty(ConfigSource::CommandArg);
    layer.set_value("signing.behavior", "force").unwrap();
    config.add_layer(layer);
    let settings = user
        .with_new_config(config)
        .map_err(|err| DaemonError::Signing(err.to_string()))?;
    let signer =
        signer_from_settings(&settings).map_err(|err| DaemonError::Signing(err.to_string()))?;
    if !signer.can_sign() {
        return Err(DaemonError::NoSigning);
    }
    // Find out now, not at the first snapshot, whether the key is usable.
    signer
        .sign(b"garnet mount signing check\n", None)
        .map_err(|err| DaemonError::Signing(garnet_api::wire::error_chain(&err)))?;
    Ok(settings)
}
