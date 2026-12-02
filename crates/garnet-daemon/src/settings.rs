//! Settings for the operations the daemon writes itself.

use jj_lib::config::ConfigGetError;
use jj_lib::config::ConfigLayer;
use jj_lib::config::ConfigSource;
use jj_lib::config::StackedConfig;
use jj_lib::settings::UserSettings;

fn hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: the buffer is valid for `buf.len()` bytes.
    let ok = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } == 0;
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    (ok && len > 0).then(|| String::from_utf8_lossy(&buf[..len]).into_owned())
}

/// jj's built-in defaults plus this machine's host and user name, which jj
/// records in every operation. The daemon does not read user configuration:
/// commits made on a user's behalf are written by the `garnet` command.
pub fn default_settings() -> Result<UserSettings, ConfigGetError> {
    let mut config = StackedConfig::with_defaults();
    let mut layer = ConfigLayer::empty(ConfigSource::EnvBase);
    if let Some(hostname) = hostname() {
        layer.set_value("operation.hostname", hostname).unwrap();
    }
    if let Ok(user) = std::env::var("USER") {
        layer.set_value("operation.username", user).unwrap();
    }
    config.add_layer(layer);
    UserSettings::from_config_and_home_dir(config, std::env::var_os("HOME").map(Into::into))
}
