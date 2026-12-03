//! Recipes for unsigned Git commit bytes. Native IDs are not Git IDs: a
//! recipe retains just the projected references and the chosen header form.
use crate::{
    gitfmt,
    native::{Extension, NativeCommit},
};
use gix_hash::ObjectId;
use jj_lib::backend::ChangeId;
use std::io;

pub const EMBED: &str = "garnet-native-v1";
const NS: &str = "git-signature";
const RECIPE: &[u8] = b"projection-v1";
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
    Plain = 0,
    ChangeId = 1,
    Embedded = 2,
}
#[derive(Clone, Debug)]
pub struct Projection {
    pub tree: ObjectId,
    pub parents: Vec<ObjectId>,
    pub form: Form,
}
fn invalid(reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}
fn line(out: &mut Vec<u8>, k: &[u8], v: &[u8]) {
    out.extend_from_slice(k);
    out.push(b' ');
    out.extend_from_slice(v);
    out.push(b'\n');
}
impl Projection {
    pub fn bytes(&self, c: &NativeCommit) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        line(&mut out, b"tree", self.tree.to_string().as_bytes());
        for id in &self.parents {
            line(&mut out, b"parent", id.to_string().as_bytes());
        }
        line(
            &mut out,
            b"author",
            &gitfmt::signature_to_git(&c.author.to_jj()),
        );
        line(
            &mut out,
            b"committer",
            &gitfmt::signature_to_git(&c.committer.to_jj()),
        );
        if self.form != Form::Plain {
            line(
                &mut out,
                b"change-id",
                ChangeId::from_bytes(&c.change_id).reverse_hex().as_bytes(),
            );
        }
        if self.form == Form::Embedded {
            let mut unsigned = c.clone();
            unsigned.signature = None;
            unsigned.headers.retain(|h| h.namespace != NS);
            line(
                &mut out,
                EMBED.as_bytes(),
                gitfmt::hex(&unsigned.encode()?).as_bytes(),
            );
        }
        out.push(b'\n');
        out.extend_from_slice(&c.message);
        Ok(out)
    }
    pub fn extension(&self) -> Extension {
        let mut value = vec![self.form as u8, self.tree.as_slice().len() as u8];
        value.extend(self.tree.as_slice());
        for p in &self.parents {
            value.extend(p.as_slice());
        }
        Extension {
            namespace: NS.into(),
            key: RECIPE.to_vec(),
            value,
        }
    }
    /// Only canonical Git projections may be compacted. In particular never
    /// silently normalize bytes underneath an existing signature.
    pub fn from_bytes(data: &[u8], c: &NativeCommit) -> io::Result<Self> {
        let mut lines = data.split(|&b| b == b'\n');
        let parse = |v: &[u8]| ObjectId::from_hex(v).map_err(io::Error::other);
        let tree = parse(
            lines
                .next()
                .and_then(|l| l.strip_prefix(b"tree "))
                .ok_or_else(|| invalid("missing signed Git tree"))?,
        )?;
        let parents = lines
            .map_while(|l| l.strip_prefix(b"parent "))
            .map(parse)
            .collect::<io::Result<Vec<_>>>()?;
        if parents.iter().any(|p| p.kind() != tree.kind())
            || parents.len() != c.parents.iter().filter(|p| **p != [0; 32]).count()
        {
            return Err(invalid("invalid signed Git parents"));
        }
        let mut recipe = Self {
            tree,
            parents,
            form: Form::Plain,
        };
        for form in [Form::Plain, Form::ChangeId, Form::Embedded] {
            recipe.form = form;
            if recipe.bytes(c)? == data {
                return Ok(recipe);
            }
        }
        Err(invalid(
            "signature does not cover a lossless Git projection of this commit",
        ))
    }
    fn decode(value: &[u8]) -> io::Result<Self> {
        let [form, width, ids @ ..] = value else {
            return Err(invalid("truncated Git signing recipe"));
        };
        let width = *width as usize;
        if !matches!(width, 20 | 32) || ids.len() < width || ids.len() % width != 0 {
            return Err(invalid("invalid Git signing reference lengths"));
        }
        let form = match form {
            0 => Form::Plain,
            1 => Form::ChangeId,
            2 => Form::Embedded,
            _ => return Err(invalid("invalid Git signing form")),
        };
        let mut ids = ids.chunks_exact(width).map(ObjectId::from_bytes_or_panic);
        Ok(Self {
            tree: ids.next().unwrap(),
            parents: ids.collect(),
            form,
        })
    }
}
impl NativeCommit {
    pub fn has_legacy_git_signature(&self) -> bool {
        self.headers.iter().any(|h| h.namespace == NS)
            && !self
                .headers
                .iter()
                .any(|h| h.namespace == NS && h.key == b"signature")
    }
    /// Export-only metadata. Older records kept Git's signature in the native signature slot.
    pub fn git_signature(&self) -> io::Result<Option<jj_lib::backend::SecureSig>> {
        let Some(h) = self
            .headers
            .iter()
            .find(|h| h.namespace == NS && (h.key == RECIPE || h.key == b"payload"))
        else {
            return Ok(None);
        };
        let sig = self
            .headers
            .iter()
            .find(|h| h.namespace == NS && h.key == b"signature")
            .map(|h| &h.value)
            .or(self.signature.as_ref())
            .ok_or_else(|| invalid("missing Git signature"))?;
        let data = if h.key == RECIPE {
            Projection::decode(&h.value)?.bytes(self)?
        } else {
            h.value.clone()
        };
        Ok(Some(jj_lib::backend::SecureSig {
            data,
            sig: sig.clone(),
        }))
    }
    pub fn signing_bytes(&self) -> io::Result<Vec<u8>> {
        let mut unsigned = self.clone();
        unsigned.signature = None;
        unsigned.encode()
    }
}
