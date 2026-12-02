//! Signing keys and the signatures they make.

use ssh_key::PublicKey;
use ssh_key::SshSig;

use crate::SIGNATURE_NAMESPACE;

#[derive(Debug, thiserror::Error)]
#[error("Invalid SSH public key '{key}'")]
pub struct KeyError {
    key: String,
    #[source]
    source: ssh_key::Error,
}

#[derive(Debug, thiserror::Error)]
pub enum SignatureError {
    #[error("Not an SSH signature")]
    Malformed(#[source] ssh_key::Error),
    #[error("Signature was made for '{0}', not for a commit")]
    Namespace(String),
    #[error("Signature does not match the signed data")]
    Invalid(#[source] ssh_key::Error),
}

/// An SSH public key, the principal `.owner` files name.
///
/// Two keys are the same if their algorithm and key material are; the
/// comment of an OpenSSH key line is not part of the key.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Key {
    /// `<algorithm> <base64>`, with no comment.
    openssh: String,
}

impl Key {
    /// Parses an OpenSSH public key line, as found in `authorized_keys` or
    /// a `.pub` file.
    pub fn parse(line: &str) -> Result<Self, KeyError> {
        let key = PublicKey::from_openssh(line.trim()).map_err(|source| KeyError {
            key: line.to_owned(),
            source,
        })?;
        Self::from_public(key).map_err(|source| KeyError {
            key: line.to_owned(),
            source,
        })
    }

    fn from_public(key: PublicKey) -> Result<Self, ssh_key::Error> {
        let openssh = PublicKey::new(key.key_data().clone(), "").to_openssh()?;
        Ok(Self {
            openssh: openssh.trim().to_owned(),
        })
    }

    /// The key as `<algorithm> <base64>`.
    pub fn as_openssh(&self) -> &str {
        &self.openssh
    }
}

impl std::fmt::Display for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.openssh)
    }
}

impl std::fmt::Debug for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Key({})", self.openssh)
    }
}

/// Returns the key that made `signature` over `data`.
///
/// `signature` is an armored SSH signature, as `ssh-keygen -Y sign` writes
/// and jj stores in a commit. It names its own key, so a valid signature
/// identifies the signer without a list of candidates. What that key may do
/// is for a [`crate::Policy`] to say.
pub fn signer(data: &[u8], signature: &[u8]) -> Result<Key, SignatureError> {
    let signature = SshSig::from_pem(signature).map_err(SignatureError::Malformed)?;
    if signature.namespace() != SIGNATURE_NAMESPACE {
        return Err(SignatureError::Namespace(signature.namespace().to_owned()));
    }
    let public = PublicKey::new(signature.public_key().clone(), "");
    public
        .verify(SIGNATURE_NAMESPACE, data, &signature)
        .map_err(SignatureError::Invalid)?;
    Key::from_public(public).map_err(SignatureError::Malformed)
}

#[cfg(test)]
pub(crate) mod tests {
    use ssh_key::HashAlg;
    use ssh_key::LineEnding;
    use ssh_key::PrivateKey;
    use ssh_key::private::Ed25519Keypair;

    use super::*;

    pub fn private(seed: u8) -> PrivateKey {
        PrivateKey::from(Ed25519Keypair::from_seed(&[seed; 32]))
    }

    pub fn key(seed: u8) -> Key {
        Key::from_public(private(seed).public_key().clone()).unwrap()
    }

    fn sign(seed: u8, namespace: &str, data: &[u8]) -> String {
        private(seed)
            .sign(namespace, HashAlg::Sha512, data)
            .unwrap()
            .to_pem(LineEnding::LF)
            .unwrap()
    }

    #[test]
    fn comment_is_not_part_of_the_key() {
        let bare = key(1);
        let commented = Key::parse(&format!("{bare} someone@example.com\n")).unwrap();
        assert_eq!(bare, commented);
        assert_ne!(bare, key(2));
        assert!(Key::parse("ssh-ed25519 not-base64").is_err());
    }

    #[test]
    fn signature_identifies_its_key() {
        let signature = sign(1, "git", b"commit");
        assert_eq!(signer(b"commit", signature.as_bytes()).unwrap(), key(1));
    }

    #[test]
    fn rejects_other_data_namespaces_and_garbage() {
        let signature = sign(1, "git", b"commit");
        assert!(matches!(
            signer(b"another commit", signature.as_bytes()),
            Err(SignatureError::Invalid(_))
        ));
        let file = sign(1, "file", b"commit");
        assert!(matches!(
            signer(b"commit", file.as_bytes()),
            Err(SignatureError::Namespace(_))
        ));
        assert!(matches!(
            signer(b"commit", b"-----BEGIN PGP SIGNATURE-----"),
            Err(SignatureError::Malformed(_))
        ));
    }
}
