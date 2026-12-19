/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use super::SoftwareAuthenticator;
use aws_lc_rs::{
    digest::{SHA256, digest},
    signature::{ECDSA_P256_SHA256_ASN1, UnparsedPublicKey},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use minicbor::Decoder;
use serde_json::{Value, json};

const RP_ID: &str = "passkey-fixture.example";
const ORIGIN: &str = "https://passkey-fixture.example";
const USER_HANDLE: &str = "AAAAKg";

#[test]
fn registration_round_trips_as_none_attestation() {
    let authenticator = SoftwareAuthenticator::new().unwrap();
    let challenge = URL_SAFE_NO_PAD.encode([8; 32]);
    let registration = authenticator
        .register(&challenge, RP_ID, ORIGIN)
        .expect("create a registration");
    let client_data = URL_SAFE_NO_PAD
        .decode(registration.client_data_json)
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&client_data).unwrap(),
        json!({
            "type": "webauthn.create",
            "challenge": challenge,
            "origin": ORIGIN,
        })
    );
    let auth_data = attested_authenticator_data(&registration.attestation_object);
    assert_eq!(&auth_data[..32], digest(&SHA256, RP_ID.as_bytes()).as_ref());
    assert_eq!(auth_data[32], 0x45);
    assert_eq!(&auth_data[33..53], &[0; 20]);
    let (key_id, _) = attested_key(&auth_data);
    assert_eq!(key_id.len(), 32);
}

#[test]
fn assertion_round_trips_as_der_signature() {
    let authenticator = SoftwareAuthenticator::new().unwrap();
    let challenge = URL_SAFE_NO_PAD.encode([9; 32]);
    let assertion = authenticator
        .assert(&challenge, RP_ID, ORIGIN, USER_HANDLE)
        .expect("create an assertion");
    assert_eq!(assertion.response.user_handle, USER_HANDLE);

    let registration = authenticator
        .register(&URL_SAFE_NO_PAD.encode([8; 32]), RP_ID, ORIGIN)
        .unwrap();
    let attestation_data = attested_authenticator_data(&registration.attestation_object);
    let (key_id, sec1_key) = attested_key(&attestation_data);
    assert_eq!(URL_SAFE_NO_PAD.decode(assertion.raw_id).unwrap(), key_id);

    let client_data = URL_SAFE_NO_PAD
        .decode(assertion.response.client_data_json)
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&client_data).unwrap(),
        json!({
            "type": "webauthn.get",
            "challenge": challenge,
            "origin": ORIGIN,
        })
    );
    let mut signed_data = URL_SAFE_NO_PAD
        .decode(assertion.response.authenticator_data)
        .unwrap();
    assert_eq!(
        &signed_data[..32],
        digest(&SHA256, RP_ID.as_bytes()).as_ref()
    );
    assert_eq!(&signed_data[32..], &[0x05, 0, 0, 0, 0]);
    signed_data.extend_from_slice(digest(&SHA256, &client_data).as_ref());
    let signature = URL_SAFE_NO_PAD
        .decode(assertion.response.signature)
        .unwrap();
    let verifier = UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, &sec1_key);
    verifier.verify(&signed_data, &signature).unwrap();
    signed_data[37] ^= 1;
    assert!(verifier.verify(&signed_data, &signature).is_err());
}

fn attested_authenticator_data(attestation_object: &str) -> Vec<u8> {
    let bytes = URL_SAFE_NO_PAD.decode(attestation_object).unwrap();
    let mut decoder = Decoder::new(&bytes);
    assert_eq!(decoder.map().unwrap(), Some(3));
    let mut auth_data = None;
    for _ in 0..3 {
        match decoder.str().unwrap() {
            "fmt" => assert_eq!(decoder.str().unwrap(), "none"),
            "attStmt" => assert_eq!(decoder.map().unwrap(), Some(0)),
            "authData" => auth_data = Some(decoder.bytes().unwrap()),
            key => panic!("unexpected attestation field {key}"),
        }
    }
    assert_eq!(decoder.position(), bytes.len());
    auth_data.unwrap().to_vec()
}

fn attested_key(auth_data: &[u8]) -> (&[u8], [u8; 65]) {
    let id_len = usize::from(u16::from_be_bytes(auth_data[53..55].try_into().unwrap()));
    let (key_id, cose_key) = auth_data[55..].split_at(id_len);
    let mut decoder = Decoder::new(cose_key);
    assert_eq!(decoder.map().unwrap(), Some(5));
    let mut sec1_key = [0u8; 65];
    sec1_key[0] = 0x04;
    for _ in 0..5 {
        match decoder.i32().unwrap() {
            1 => assert_eq!(decoder.i32().unwrap(), 2),
            3 => assert_eq!(decoder.i32().unwrap(), -7),
            -1 => assert_eq!(decoder.i32().unwrap(), 1),
            -2 => sec1_key[1..33].copy_from_slice(decoder.bytes().unwrap()),
            -3 => sec1_key[33..65].copy_from_slice(decoder.bytes().unwrap()),
            label => panic!("unexpected COSE key label {label}"),
        }
    }
    assert_eq!(decoder.position(), cose_key.len());
    (key_id, sec1_key)
}
