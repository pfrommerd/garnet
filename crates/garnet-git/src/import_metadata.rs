//! Capture Git-only spelling and optional header order without duplicating the
//! tree, parent list or message. git_projection::render checks the result.
use crate::sync::{GitSyncError, other};
use garnet_store::{
    git_metadata::{self as meta, Extra},
    gitfmt,
    native::Revision,
};
use jj_lib::{backend::ChangeId, object_id::ObjectId as _};

pub fn attach(
    record: &mut Revision,
    primary: &jj_lib::backend::Signature,
    headers: &[u8],
    fmt: gix::hash::Kind,
) -> Result<(), GitSyncError> {
    let mut fields: Vec<&[u8]> = Vec::new();
    let mut rest = headers;
    while !rest.is_empty() {
        let end = rest
            .windows(2)
            .position(|w| w[0] == b'\n' && w[1] != b' ')
            .map_or(rest.len(), |i| i + 1);
        let (field, next) = rest.split_at(end);
        fields.push(field.strip_suffix(b"\n").unwrap_or(field));
        rest = next;
    }
    let mut extra = Extra {
        sha256: fmt == gix::hash::Kind::Sha256,
        ..Extra::default()
    };
    let mut sig = None;
    let mut fields = fields
        .into_iter()
        .skip_while(|f| f.starts_with(b"tree ") || f.starts_with(b"parent "));
    let author = fields
        .next()
        .and_then(|f| f.strip_prefix(b"author "))
        .ok_or_else(|| other("missing Git author"))?;
    if author != gitfmt::signature_to_git(primary) {
        extra.author_spelling = Some(author.to_vec());
    }
    let committer = fields
        .next()
        .and_then(|f| f.strip_prefix(b"committer "))
        .ok_or_else(|| other("missing Git committer"))?;
    record
        .headers
        .push(meta::field(meta::COMMITTER, committer.to_vec()));
    let signature_key = gix::objs::commit::signature_field_name(fmt).as_bytes();
    for field in fields {
        let pos = field
            .iter()
            .position(|&b| b == b' ')
            .ok_or_else(|| other("invalid Git header"))?;
        let key = &field[..pos];
        if key == signature_key {
            if sig.is_some() {
                return Err(other("duplicate Git signature"));
            }
            sig = Some([field, b"\n"].concat());
            continue;
        }
        if key == b"change-id" {
            let id = std::str::from_utf8(&field[pos + 1..])
                .ok()
                .and_then(ChangeId::try_from_reverse_hex)
                .ok_or_else(|| other("invalid change-id"))?;
            record.change_id = id
                .as_bytes()
                .try_into()
                .map_err(|_| other("invalid change-id length"))?;
        }
        let tail = if sig.is_some() {
            &mut extra.after_signature
        } else {
            &mut extra.before_signature
        };
        tail.extend(field);
        tail.push(b'\n');
    }
    if let Some(sig) = sig {
        record.headers.push(meta::field(meta::SIGNATURE, sig));
    }
    if extra != Extra::default() {
        record
            .headers
            .push(meta::field(meta::EXTRA, extra.encode()?));
    }
    Ok(())
}
