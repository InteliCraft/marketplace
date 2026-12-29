//! The index's signature.
//!
//! `index.json.sig` is one line, `ed25519 <key-id> <base64 signature>`: an
//! Ed25519 signature over the exact bytes of `index.json`. `<key-id>` is the
//! first 16 hex digits of the SHA-256 of the 32-byte public key. The editor
//! pins the public keys it trusts.
//!
//! The key file holds the 32-byte seed in base64, on one line.

use std::{io::Write as _, path::Path};

use anyhow::{Context as _, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ed25519_dalek::{Signer as _, SigningKey};

use crate::util::sha256_hex;

/// The algorithm name a signature line starts with.
const ALGORITHM: &str = "ed25519";
/// The hex digits of a key id.
const KEY_ID_LENGTH: usize = 16;

/// The key that signs the index.
#[derive(Clone)]
pub struct IndexSigner {
    key: SigningKey,
}

impl std::fmt::Debug for IndexSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IndexSigner")
            .field("key_id", &self.key_id())
            .finish_non_exhaustive()
    }
}

impl IndexSigner {
    /// A new random key.
    pub fn generate() -> Self {
        Self::from_seed(&rand::random())
    }

    /// The key with this 32-byte seed.
    pub fn from_seed(seed: &[u8; 32]) -> Self {
        Self {
            key: SigningKey::from_bytes(seed),
        }
    }

    /// Reads a key file written by [`write_new`](Self::write_new).
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read the signing key {}", path.display()))?;
        let seed = STANDARD
            .decode(text.trim())
            .ok()
            .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok());
        match seed {
            Some(seed) => Ok(Self::from_seed(&seed)),
            None => bail!(
                "{} is not a signing key; make one with `intelicraft-marketplace keygen`",
                path.display()
            ),
        }
    }

    /// Writes the key to a new file only its owner can read. Refuses to
    /// replace a file: losing a key means every editor rejects the index.
    pub fn write_new(&self, path: &Path) -> anyhow::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options
            .open(path)
            .with_context(|| format!("cannot create {}", path.display()))?;
        writeln!(file, "{}", STANDARD.encode(self.key.to_bytes()))
            .with_context(|| format!("cannot write {}", path.display()))?;
        Ok(())
    }

    /// The 32-byte public key.
    pub fn public_key(&self) -> [u8; 32] {
        self.key.verifying_key().to_bytes()
    }

    /// The public key in base64, as the editor pins it.
    pub fn public_key_base64(&self) -> String {
        STANDARD.encode(self.public_key())
    }

    /// The id signatures name this key by.
    pub fn key_id(&self) -> String {
        key_id(&self.public_key())
    }

    /// The text of `index.json.sig` for `index`.
    pub fn sign(&self, index: &[u8]) -> String {
        format!(
            "{ALGORITHM} {} {}\n",
            self.key_id(),
            STANDARD.encode(self.key.sign(index).to_bytes())
        )
    }
}

/// The id a signature names `public_key` by: the first 16 hex digits of
/// its SHA-256.
pub fn key_id(public_key: &[u8; 32]) -> String {
    let mut id = sha256_hex(public_key);
    id.truncate(KEY_ID_LENGTH);
    id
}

#[cfg(test)]
mod tests {
    use ed25519_dalek::{Signature, VerifyingKey};

    use super::*;

    #[test]
    fn a_signature_line_verifies_against_the_public_key() {
        let signer = IndexSigner::from_seed(&[7; 32]);
        let index = br#"{"schema":2,"plugins":[]}"#;
        let line = signer.sign(index);
        let parts: Vec<&str> = line.split_ascii_whitespace().collect();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0], "ed25519");
        assert_eq!(parts[1], signer.key_id());
        assert_eq!(parts[1].len(), 16);
        let signature = Signature::from_slice(&STANDARD.decode(parts[2]).unwrap()).unwrap();
        let key = VerifyingKey::from_bytes(&signer.public_key()).unwrap();
        key.verify_strict(index, &signature).unwrap();
        assert!(key.verify_strict(b"other", &signature).is_err());
    }

    #[test]
    fn a_key_file_round_trips_and_is_never_replaced() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("index.key");
        let signer = IndexSigner::generate();
        signer.write_new(&path).unwrap();
        assert_eq!(
            IndexSigner::load(&path).unwrap().public_key(),
            signer.public_key()
        );
        assert!(IndexSigner::generate().write_new(&path).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn a_file_that_is_not_a_key_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("index.key");
        std::fs::write(&path, "not a key").unwrap();
        assert!(IndexSigner::load(&path).is_err());
    }
}
