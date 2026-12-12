/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! Synthetic ES256 authenticator for the upgrade's ordinary-account test fixture.

use aws_lc_rs::{
    digest::{Digest, SHA256, digest},
    rand::SystemRandom,
    signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use minicbor::Encoder;
use serde::{Deserialize, Serialize};
use std::convert::Infallible;

const USER_PRESENT_AND_VERIFIED: u8 = 0x05;
const ATTESTED_CREDENTIAL_DATA: u8 = 0x40;

type FixtureResult<T> = Result<T, &'static str>;
type CborResult<T> = Result<T, minicbor::encode::Error<Infallible>>;

pub struct SoftwareAuthenticator {
    key_pair: EcdsaKeyPair,
}

/// Opaque synthetic credential state for the fixture's stdin/stdout protocol.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CredentialState {
    key_id: String,
    private_key: String,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Registration {
    pub client_data_json: String,
    pub attestation_object: String,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Assertion {
    pub raw_id: String,
    pub response: AssertionResponse,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssertionResponse {
    #[serde(rename = "clientDataJSON")]
    pub client_data_json: String,
    pub authenticator_data: String,
    pub signature: String,
    pub user_handle: String,
}

#[derive(Serialize)]
struct ClientData<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    challenge: &'a str,
    origin: &'a str,
}

impl SoftwareAuthenticator {
    pub fn new() -> FixtureResult<Self> {
        let key_pair = EcdsaKeyPair::generate(&ECDSA_P256_SHA256_ASN1_SIGNING)
            .map_err(|_| "could not generate a synthetic passkey")?;
        Ok(Self { key_pair })
    }

    pub fn from_state(state: CredentialState) -> FixtureResult<Self> {
        let private_key = URL_SAFE_NO_PAD
            .decode(state.private_key)
            .map_err(|_| "invalid synthetic passkey state")?;
        let key_pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &private_key)
            .map_err(|_| "invalid synthetic passkey state")?;
        let authenticator = Self { key_pair };
        if state.key_id != URL_SAFE_NO_PAD.encode(authenticator.key_id()) {
            return Err("credential ID does not match the synthetic key");
        }
        Ok(authenticator)
    }

    pub fn export_state(&self) -> FixtureResult<CredentialState> {
        let private_key = self
            .key_pair
            .to_pkcs8v1()
            .map_err(|_| "could not encode synthetic passkey state")?;
        Ok(CredentialState {
            key_id: URL_SAFE_NO_PAD.encode(self.key_id()),
            private_key: URL_SAFE_NO_PAD.encode(private_key.as_ref()),
        })
    }

    pub fn register(
        &self,
        challenge: &str,
        rp_id: &str,
        origin: &str,
    ) -> FixtureResult<Registration> {
        let client_data = client_data("webauthn.create", challenge, origin)?;
        let mut auth_data =
            authenticator_data(rp_id, USER_PRESENT_AND_VERIFIED | ATTESTED_CREDENTIAL_DATA);
        auth_data.extend_from_slice(&[0; 16]); // AAGUID for none attestation
        let key_id = self.key_id();
        auth_data.extend_from_slice(&(key_id.as_ref().len() as u16).to_be_bytes());
        auth_data.extend_from_slice(key_id.as_ref());

        let public_key = self.key_pair.public_key().as_ref();
        let [0x04, coordinates @ ..] = public_key else {
            return Err("unexpected P-256 SEC1 public key");
        };
        let coordinates: &[u8; 64] = coordinates
            .try_into()
            .map_err(|_| "unexpected P-256 SEC1 public key")?;
        auth_data
            .extend(cose_key(coordinates).map_err(|_| "could not encode the COSE public key")?);

        let attestation_object =
            none_attestation(&auth_data).map_err(|_| "could not encode the attestation object")?;
        Ok(Registration {
            client_data_json: URL_SAFE_NO_PAD.encode(client_data),
            attestation_object: URL_SAFE_NO_PAD.encode(attestation_object),
        })
    }

    pub fn assert(
        &self,
        challenge: &str,
        rp_id: &str,
        origin: &str,
        user_handle: &str,
    ) -> FixtureResult<Assertion> {
        if !URL_SAFE_NO_PAD
            .decode(user_handle)
            .is_ok_and(|bytes| bytes.len() == 4)
        {
            return Err("invalid fixture user handle");
        }
        let client_data = client_data("webauthn.get", challenge, origin)?;
        let mut signed_data = authenticator_data(rp_id, USER_PRESENT_AND_VERIFIED);
        let authenticator_data = URL_SAFE_NO_PAD.encode(&signed_data);
        signed_data.extend_from_slice(digest(&SHA256, &client_data).as_ref());
        let signature = self
            .key_pair
            .sign(&SystemRandom::new(), &signed_data)
            .map_err(|_| "could not sign the synthetic assertion")?;

        Ok(Assertion {
            raw_id: URL_SAFE_NO_PAD.encode(self.key_id()),
            response: AssertionResponse {
                client_data_json: URL_SAFE_NO_PAD.encode(client_data),
                authenticator_data,
                signature: URL_SAFE_NO_PAD.encode(signature),
                user_handle: user_handle.to_owned(),
            },
        })
    }

    fn key_id(&self) -> Digest {
        digest(&SHA256, self.key_pair.public_key().as_ref())
    }
}

fn client_data(kind: &'static str, challenge: &str, origin: &str) -> FixtureResult<Vec<u8>> {
    if !URL_SAFE_NO_PAD
        .decode(challenge)
        .is_ok_and(|bytes| bytes.len() == 32)
    {
        return Err("invalid fixture challenge");
    }
    serde_json::to_vec(&ClientData {
        kind,
        challenge,
        origin,
    })
    .map_err(|_| "could not encode client data")
}

fn authenticator_data(rp_id: &str, flags: u8) -> Vec<u8> {
    let mut data = Vec::with_capacity(37);
    data.extend_from_slice(digest(&SHA256, rp_id.as_bytes()).as_ref());
    data.push(flags);
    data.extend_from_slice(&0u32.to_be_bytes());
    data
}

fn cose_key(coordinates: &[u8; 64]) -> CborResult<Vec<u8>> {
    let (x, y) = coordinates.split_at(32);
    let mut encoder = Encoder::new(Vec::new());
    encoder.map(5)?;
    encoder.i32(1)?.i32(2)?; // kty: EC2
    encoder.i32(3)?.i32(-7)?; // alg: ES256
    encoder.i32(-1)?.i32(1)?; // crv: P-256
    encoder.i32(-2)?.bytes(x)?;
    encoder.i32(-3)?.bytes(y)?;
    Ok(encoder.into_writer())
}

fn none_attestation(auth_data: &[u8]) -> CborResult<Vec<u8>> {
    let mut encoder = Encoder::new(Vec::new());
    encoder.map(3)?;
    encoder.str("fmt")?.str("none")?;
    encoder.str("attStmt")?.map(0)?;
    encoder.str("authData")?.bytes(auth_data)?;
    Ok(encoder.into_writer())
}

#[cfg(test)]
mod tests;
