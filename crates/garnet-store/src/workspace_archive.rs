//! Versioned workspace metadata stored at `workspaces/<id>/info`.

use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use rkyv::{Archive, Deserialize, Serialize};

use crate::archive::{aligned, record};

#[derive(Debug, Archive, Serialize, Deserialize)]
pub struct StoredWorkspaceInfo {
    pub name: String,
    /// UTC creation time in milliseconds since the Unix epoch.
    pub created_at_millis: i64,
}

record!(StoredWorkspaceInfo, ArchivedStoredWorkspaceInfo, b"GNWI");

impl StoredWorkspaceInfo {
    pub(crate) fn new(name: String) -> std::io::Result<Self> {
        let elapsed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(std::io::Error::other)?;
        let created_at_millis =
            i64::try_from(elapsed.as_millis()).map_err(std::io::Error::other)?;
        Ok(Self {
            name,
            created_at_millis,
        })
    }

    pub fn decode_record(data: Bytes) -> std::io::Result<Self> {
        let data = aligned(data);
        let info = Self::access_record(&data)?;
        Ok(Self {
            name: info.name.as_str().to_owned(),
            created_at_millis: info.created_at_millis.to_native(),
        })
    }
}
