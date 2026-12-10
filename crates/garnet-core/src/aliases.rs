//! Names that other systems use for Garnet records, such as Git commit IDs.
use std::future::Future;
use std::io;

/// Immutable names for records, keyed by namespace and format. A record has
/// at most one name per format.
pub trait AliasStore: Send + Sync + 'static {
    /// Names a record of the store that jj does not address, such as a
    /// content directory or the target of an alias.
    type RecordId: Clone + Send + Sync + 'static;

    fn resolve(
        &self,
        ns: &str,
        fmt: &str,
        key: &str,
    ) -> impl Future<Output = io::Result<Option<Self::RecordId>>> + Send;
    fn register(
        &self,
        ns: &str,
        fmt: &str,
        key: &str,
        id: &Self::RecordId,
    ) -> impl Future<Output = io::Result<()>> + Send;
    /// [`Self::register`], and remember the name for [`Self::reverse`].
    fn cache_reverse(
        &self,
        ns: &str,
        fmt: &str,
        key: &str,
        id: &Self::RecordId,
    ) -> impl Future<Output = io::Result<()>> + Send;
    fn reverse(
        &self,
        ns: &str,
        fmt: &str,
        id: &Self::RecordId,
    ) -> impl Future<Output = io::Result<Option<String>>> + Send;
}
