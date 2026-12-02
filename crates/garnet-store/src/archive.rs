//! Shared envelope for checked, aligned rkyv records.

use bytes::Bytes;
use rkyv::util::AlignedVec;

pub const MAX_ARCHIVE: usize = 64 * 1024 * 1024;
const HEADER: usize = 16;

pub fn wrap(magic: [u8; 4], data: &[u8]) -> std::io::Result<Bytes> {
    if data.len() > MAX_ARCHIVE {
        return Err(std::io::Error::other("archive exceeds size limit"));
    }
    let mut bytes = AlignedVec::<16>::with_capacity(HEADER + data.len());
    bytes.extend_from_slice(&magic);
    bytes.extend_from_slice(&1u32.to_le_bytes());
    bytes.extend_from_slice(&[0; 8]);
    bytes.extend_from_slice(data);
    Ok(Bytes::from_owner(bytes))
}

pub fn payload(data: &[u8], magic: [u8; 4]) -> std::io::Result<&[u8]> {
    if data.len() < HEADER
        || data.len() - HEADER > MAX_ARCHIVE
        || data[..4] != magic
        || data[4..HEADER] != [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid archive envelope",
        ));
    }
    Ok(&data[HEADER..])
}

/// GET fallback allocations need not satisfy the archive alignment contract.
pub fn aligned(data: Bytes) -> Bytes {
    if data.as_ptr().align_offset(16) == 0 {
        data
    } else {
        let mut aligned = AlignedVec::<16>::with_capacity(data.len());
        aligned.extend_from_slice(&data);
        Bytes::from_owner(aligned)
    }
}

macro_rules! record {
    ($ty:ident, $archived:ident, $magic:literal) => {
        impl $ty {
            pub fn encode_record(&self) -> std::io::Result<bytes::Bytes> {
                let data =
                    rkyv::to_bytes::<rkyv::rancor::Error>(self).map_err(std::io::Error::other)?;
                $crate::archive::wrap(*$magic, &data)
            }
            pub fn access_record(data: &[u8]) -> std::io::Result<&$archived> {
                let payload = $crate::archive::payload(data, *$magic)?;
                rkyv::access::<$archived, rkyv::rancor::Error>(payload)
                    .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
            }
        }
    };
}
pub(crate) use record;
