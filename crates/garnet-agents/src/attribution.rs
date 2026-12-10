use std::collections::{HashMap, HashSet};

use garnet_acl::Key;
use garnet_core::Result;
use garnet_core::objects as native;
use garnet_core::{JjBackend, JjId};
use jj_lib::{
    backend::{SecureSig, Signature},
    commit::Commit,
    trailer::parse_description_trailers,
};

use crate::Agent;

#[derive(Debug, PartialEq, Eq)]
pub struct Person {
    pub name: String,
    pub username: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Attribution {
    pub authors: Vec<Person>,
    /// Omitted when there is just one author and no separate committer to show.
    pub committer: Option<Person>,
}

/// A selected revision's roster, indexed once for use across its history.
pub struct Roster {
    agents: Vec<Agent>,
    by_email: HashMap<String, Option<usize>>,
    by_key: HashMap<Key, Option<usize>>,
}

impl Roster {
    pub fn new(agents: Vec<Agent>) -> Self {
        let mut by_email = HashMap::new();
        let mut by_key = HashMap::new();
        for (index, agent) in agents.iter().enumerate() {
            let email = email_key(&agent.email);
            if !email.is_empty() {
                insert_unique(&mut by_email, email, index);
            }
            for key in &agent.signing_keys {
                insert_unique(&mut by_key, key.clone(), index);
            }
        }
        Self {
            agents,
            by_email,
            by_key,
        }
    }

    /// Resolve author credits by email and the signer by a verified SSH
    /// signature, including the authors `records` keeps beside the commit.
    pub async fn attribute<B: JjBackend>(
        &self,
        commit: &Commit,
        records: &B,
    ) -> Result<Attribution> {
        let id = JjId::from_jj(commit.id().clone());
        let metadata = records.read_metadata(&id).await?;
        let credits = metadata.map_or_else(Vec::new, |m| m.additional_authors);
        Ok(self.credit(commit, &credits))
    }

    /// [`Self::attribute`] from what the commit itself says, for a repository
    /// that keeps nothing beside its commits.
    pub fn attribute_commit(&self, commit: &Commit) -> Attribution {
        self.credit(commit, &[])
    }

    fn credit(&self, commit: &Commit, credits: &[native::Person]) -> Attribution {
        self.resolve(
            commit.author(),
            commit.description(),
            credits,
            commit.store_commit().secure_sig.as_ref(),
        )
    }

    fn resolve(
        &self,
        author: &Signature,
        description: &str,
        native_credits: &[native::Person],
        signature: Option<&SecureSig>,
    ) -> Attribution {
        let primary = self
            .by_email
            .get(&email_key(&author.email))
            .copied()
            .flatten();
        let mut authors = vec![self.person(primary, &author.name, "Unknown author")];
        let mut seen = HashSet::from([email_key(&author.email)]);
        let mut credit = |name: &str, email: &str| {
            let email = email_key(email);
            if !email.is_empty() && seen.insert(email.clone()) {
                authors.push(self.person(
                    self.by_email.get(&email).copied().flatten(),
                    name,
                    "Unknown author",
                ));
            }
        };
        for trailer in parse_description_trailers(description) {
            if trailer.key.eq_ignore_ascii_case("Co-authored-by")
                && let Some((name, email)) = credit_parts(&trailer.value)
            {
                credit(name, email);
            }
        }
        for person in native_credits {
            credit(
                &String::from_utf8_lossy(&person.name),
                &String::from_utf8_lossy(&person.email),
            );
        }

        let signer = signature
            .filter(|_| !self.by_key.is_empty())
            .and_then(|sig| garnet_acl::signer(&sig.data, &sig.sig).ok())
            .and_then(|key| self.by_key.get(&key).copied().flatten());
        // The recorded committer is self-declared, so only a registered signing
        // key names one. A sole author who signed their own commit is shown once.
        let committer = match signer {
            Some(_) if authors.len() == 1 && signer == primary => None,
            _ => Some(self.person(signer, "", UNKNOWN)),
        };
        Attribution { authors, committer }
    }

    fn person(&self, index: Option<usize>, recorded_name: &str, fallback: &str) -> Person {
        match index {
            Some(i) => Person {
                name: self.agents[i].name.clone(),
                username: Some(self.agents[i].username.clone()),
            },
            None => Person {
                username: None,
                name: if recorded_name.trim().is_empty() {
                    fallback
                } else {
                    recorded_name
                }
                .to_owned(),
            },
        }
    }
}

const UNKNOWN: &str = "unknown";

fn insert_unique<K: Eq + std::hash::Hash>(
    map: &mut HashMap<K, Option<usize>>,
    key: K,
    index: usize,
) {
    map.entry(key)
        .and_modify(|value| *value = None)
        .or_insert(Some(index));
}

fn email_key(email: &str) -> String {
    email.trim().to_ascii_lowercase()
}

fn credit_parts(value: &str) -> Option<(&str, &str)> {
    let (name, email) = value.trim().strip_suffix('>')?.rsplit_once('<')?;
    let (name, email) = (name.trim(), email.trim());
    (!name.is_empty()
        && !name.chars().any(char::is_control)
        && !email.is_empty()
        && !email.contains(['<', '>'])
        && !email.chars().any(|c| c.is_whitespace() || c.is_control()))
    .then_some((name, email))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ssh_key::{HashAlg, LineEnding, PrivateKey, private::Ed25519Keypair};

    fn identity(name: &str, email: &str) -> Signature {
        Signature {
            name: name.into(),
            email: email.into(),
            timestamp: jj_lib::backend::Timestamp::now(),
        }
    }

    fn agent(username: &str, email: &str, key: &str) -> Agent {
        crate::parse(username, format!("name \"Profile {username}\"\nemail \"{email}\"\nsigning-key \"{key}\"\nsigning-key \"{key} comment\"\nsigning-key \"not a key\"\n").as_bytes()).unwrap()
    }

    #[test]
    fn verifies_signer_independently_of_author_and_deduplicates_credits() {
        let private = PrivateKey::from(Ed25519Keypair::from_seed(&[9; 32]));
        let public = private.public_key().to_openssh().unwrap();
        let data = b"signed commit bytes".to_vec();
        let sig = private
            .sign(garnet_acl::SIGNATURE_NAMESPACE, HashAlg::Sha256, &data)
            .unwrap()
            .to_pem(LineEnding::LF)
            .unwrap()
            .into_bytes();
        let signed = SecureSig { data, sig };
        let ada = agent("ada", "ada@example.org", &public);
        let bob = agent("bob", "bob@example.org", "");
        assert_eq!(ada.signing_keys.len(), 1);
        let roster = Roster::new(vec![ada.clone(), bob.clone()]);
        let author = identity("Recorded Ada", "ADA@example.org");
        assert!(
            roster
                .resolve(&author, "One", &[], Some(&signed))
                .committer
                .is_none()
        );
        let attribution = roster.resolve(&author,
            "Title\n\nCo-authored-by: Bob <bob@example.org>\nCo-authored-by: Duplicate <BOB@example.org>\nCo-authored-by: malformed\n",
            &[native::Person { name: b"Native Bob".to_vec(), email: b"bob@example.org".to_vec() }, native::Person { name: b"Carol".to_vec(), email: b"carol@example.org".to_vec() }], Some(&signed));
        assert_eq!(
            attribution
                .authors
                .iter()
                .map(|p| p.username.as_deref())
                .collect::<Vec<_>>(),
            [Some("ada"), Some("bob"), None]
        );
        assert_eq!(attribution.authors[2].name, "Carol");
        assert_eq!(
            attribution.committer.unwrap().username.as_deref(),
            Some("ada")
        );

        let tampered = SecureSig {
            data: b"not signed".to_vec(),
            sig: signed.sig.clone(),
        };
        for signature in [None, Some(&tampered)] {
            let committer = roster
                .resolve(&author, "No credits", &[], signature)
                .committer
                .unwrap();
            assert_eq!(committer.name, "unknown");
            assert!(committer.username.is_none());
        }
        let duplicate = agent("duplicate", "ada@example.org", &public);
        let ambiguous = Roster::new(vec![ada, bob, duplicate]).resolve(
            &author,
            "Ambiguous",
            &[],
            Some(&signed),
        );
        assert_eq!(ambiguous.authors[0].name, "Recorded Ada");
        assert!(ambiguous.authors[0].username.is_none());
        assert_eq!(ambiguous.committer.unwrap().name, "unknown");
    }
}
