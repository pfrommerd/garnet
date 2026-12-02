//! Git remote configuration, kept in the store so every client sees it.

use bytes::Bytes;
use garnet_store::Remote;
use garnet_store::remote::RemoteResult;

const DIR: &str = "git/remotes";

/// Whether `name` can be used as a remote name.
pub fn is_valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
        && !name.starts_with('.')
}

/// Returns the configured remotes as `(name, url)`, sorted by name.
pub async fn list(store: &Remote) -> RemoteResult<Vec<(String, String)>> {
    let mut names = store.list(DIR).await?;
    names.sort();
    let mut remotes = Vec::new();
    for name in names {
        if let Some(url) = get(store, &name).await? {
            remotes.push((name, url));
        }
    }
    Ok(remotes)
}

/// Returns the URL of the remote called `name`.
pub async fn get(store: &Remote, name: &str) -> RemoteResult<Option<String>> {
    let data = store.get(&format!("{DIR}/{name}")).await?;
    Ok(data.map(|data| String::from_utf8_lossy(&data).trim().to_owned()))
}

/// Adds or updates a remote.
pub async fn set(store: &Remote, name: &str, url: &str) -> RemoteResult<()> {
    store
        .put(&format!("{DIR}/{name}"), Bytes::from(url.to_owned()))
        .await
}

/// Removes a remote's configuration.
pub async fn remove(store: &Remote, name: &str) -> RemoteResult<()> {
    store.delete(&format!("{DIR}/{name}")).await
}
