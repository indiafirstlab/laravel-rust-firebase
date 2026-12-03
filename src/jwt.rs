//! Signing and reading RS256 JSON Web Tokens.

use std::collections::HashMap;

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use ring::rand::SystemRandom;
use ring::signature::{
    RSA_PKCS1_2048_8192_SHA256, RSA_PKCS1_SHA256, RsaKeyPair, RsaPublicKeyComponents,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::error::{FirebaseError, Result};

/// Read a PEM private key, as service account files hold it.
pub(crate) fn private_key(pem: &str) -> Result<RsaKeyPair> {
    let invalid = || FirebaseError::NotConfigured("the private key can't be read".to_owned());

    // Hosting dashboards and `.env` files may escape the key's line breaks...
    let encoded: String = pem
        .replace("\\n", "\n")
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with("-----"))
        .collect();
    let der = STANDARD.decode(encoded).map_err(|_| invalid())?;

    RsaKeyPair::from_pkcs8(&der).map_err(|_| invalid())
}

pub(crate) fn sign(key: &RsaKeyPair, message: &[u8]) -> Result<Vec<u8>> {
    let mut signature = vec![0; key.public().modulus_len()];

    key.sign(
        &RSA_PKCS1_SHA256,
        &SystemRandom::new(),
        message,
        &mut signature,
    )
    .map_err(|_| FirebaseError::NotConfigured("the private key can't sign".to_owned()))?;

    Ok(signature)
}

/// The part of a token that gets signed.
pub(crate) fn signing_input(algorithm: &str, claims: &Value) -> String {
    let header = json!({ "alg": algorithm, "typ": "JWT" });

    format!(
        "{}.{}",
        encode(header.to_string()),
        encode(claims.to_string())
    )
}

pub(crate) fn encode(bytes: impl AsRef<[u8]>) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// A token that's been read, but not verified.
pub(crate) struct Unverified<'a> {
    pub key_id: Option<String>,
    pub claims: Map<String, Value>,
    algorithm: String,
    signed: &'a str,
    signature: Vec<u8>,
}

impl<'a> Unverified<'a> {
    pub fn read(token: &'a str) -> Result<Self> {
        #[derive(Deserialize)]
        struct Header {
            alg: String,
            kid: Option<String>,
        }

        let malformed = || FirebaseError::InvalidToken("it isn't a JSON Web Token".to_owned());

        let (signed, signature) = token.rsplit_once('.').ok_or_else(malformed)?;
        let (header, claims) = signed.split_once('.').ok_or_else(malformed)?;
        let decode = |part: &str| URL_SAFE_NO_PAD.decode(part).map_err(|_| malformed());

        let header: Header = serde_json::from_slice(&decode(header)?).map_err(|_| malformed())?;

        Ok(Self {
            key_id: header.kid,
            claims: serde_json::from_slice(&decode(claims)?).map_err(|_| malformed())?,
            algorithm: header.alg,
            signed,
            signature: decode(signature)?,
        })
    }

    pub fn is_signed_by(&self, key: &PublicKey) -> bool {
        self.algorithm == "RS256"
            && RsaPublicKeyComponents {
                n: &key.n,
                e: &key.e,
            }
            .verify(
                &RSA_PKCS1_2048_8192_SHA256,
                self.signed.as_bytes(),
                &self.signature,
            )
            .is_ok()
    }
}

#[derive(Clone)]
pub(crate) struct PublicKey {
    n: Vec<u8>,
    e: Vec<u8>,
}

/// Read a JSON Web Key Set, by key ID.
pub(crate) fn key_set(body: &Value) -> HashMap<String, PublicKey> {
    body["keys"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|key| {
            let decode = |name: &str| URL_SAFE_NO_PAD.decode(key[name].as_str()?).ok();

            Some((
                key["kid"].as_str()?.to_owned(),
                PublicKey {
                    n: decode("n")?,
                    e: decode("e")?,
                },
            ))
        })
        .collect()
}
