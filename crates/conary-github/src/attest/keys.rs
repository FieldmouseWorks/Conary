//! A GitHub Actions OIDC token's signature (`docs/ci-attestation.md`, rule
//! 1): checked against the keys GitHub publishes ([`super::KEYS`]), which a
//! [`Keyring`] asks of GitHub once a token needs them, and once again when
//! a token names a key they don't have, as each token GitHub signs with a
//! key it has just rotated to does.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::signature::{RSA_PKCS1_2048_8192_SHA256, RsaPublicKeyComponents};
use serde::Deserialize;
use serde_json::{Map, Value};

use super::{Actions, Key};
use crate::api::ApiError;

#[derive(Deserialize)]
struct Header {
    alg: String,
    #[serde(default)]
    kid: String,
}

/// A token's header, its first part, if it reads as one.
fn header(part: &str) -> Result<Header, String> {
    serde_json::from_slice(&unbase(part)?)
        .map_err(|e| format!("its token's header doesn't read: {e}"))
}

/// The key of `keys` a token's header names, if they have it.
fn named<'k>(keys: &'k [Key], kid: &str) -> Option<&'k Key> {
    keys.iter().find(|k| k.kid == kid && k.kty == "RSA")
}

/// A token's claims, once its signature verifies against one of `keys`.
pub(crate) fn verified(token: &str, keys: &[Key]) -> Result<Map<String, Value>, String> {
    let mut parts = token.split('.');
    let (Some(header_part), Some(claims), Some(signature), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err("its token isn't a JWT".into());
    };
    let h = header(header_part)?;
    if h.alg != "RS256" {
        return Err(format!("its token is signed with {}", h.alg));
    }
    let key = named(keys, &h.kid)
        .ok_or_else(|| format!("its token's key {:?} isn't one GitHub publishes", h.kid))?;
    let (n, e) = (unbase(&key.n)?, unbase(&key.e)?);
    RsaPublicKeyComponents {
        n: unpadded(&n),
        e: unpadded(&e),
    }
    .verify(
        &RSA_PKCS1_2048_8192_SHA256,
        format!("{header_part}.{claims}").as_bytes(),
        &unbase(signature)?,
    )
    .map_err(|_| "its token's signature doesn't verify")?;
    serde_json::from_slice(&unbase(claims)?)
        .map_err(|e| format!("its token's claims don't read: {e}"))
}

/// The keys GitHub publishes, as one check of tokens asks for them: not at
/// all until a token needs them, then as `actions` keeps them
/// ([`Actions::keys`]), and afresh ([`Actions::fresh_keys`]) the first time
/// a token names one they don't have. A token naming a key GitHub doesn't
/// publish costs one more ask of GitHub for the check, never one per token.
pub(crate) struct Keyring<'a, A: Actions + ?Sized> {
    actions: &'a A,
    keys: Option<Vec<Key>>,
    fresh: bool,
}

impl<'a, A: Actions + ?Sized> Keyring<'a, A> {
    pub(crate) fn new(actions: &'a A) -> Self {
        Self {
            actions,
            keys: None,
            fresh: false,
        }
    }

    /// The keys to check `token` by.
    pub(crate) fn for_token(&mut self, token: &str) -> Result<&[Key], ApiError> {
        let keys = match self.keys.take() {
            Some(keys) => keys,
            None => self.actions.keys()?,
        };
        let first = token.split('.').next().unwrap_or_default();
        let missing = header(first).is_ok_and(|h| named(&keys, &h.kid).is_none());
        let keys = if missing && !self.fresh {
            self.fresh = true;
            self.actions.fresh_keys()?
        } else {
            keys
        };
        Ok(self.keys.insert(keys))
    }

    /// The keys to check an attestation's file by: its token's
    /// ([`super::parts`]), or none for a file that has no token, which its
    /// check refuses as it reads it, asking GitHub nothing.
    pub(crate) fn for_file(&mut self, file: &[u8]) -> Result<&[Key], ApiError> {
        match super::parts(file) {
            Ok((_, token)) => self.for_token(token),
            Err(_) => Ok(&[]),
        }
    }
}

pub(super) fn unbase(part: &str) -> Result<Vec<u8>, String> {
    URL_SAFE_NO_PAD
        .decode(part)
        .map_err(|_| "its token isn't base64url".into())
}

/// A big-endian number without its leading zeros, as ring takes a key's.
fn unpadded(n: &[u8]) -> &[u8] {
    let zeros = n.iter().take_while(|b| **b == 0).count();
    &n[zeros..]
}

#[cfg(test)]
mod tests;
