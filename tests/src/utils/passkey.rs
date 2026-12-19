/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use common::auth::passkey::{
    PasskeyChallenge, PasskeyError, PasskeyRp, PasskeyUserHandle, assertion::PasskeyAssertion,
    registration::verify_registration,
};
use registry::schema::structs::PasskeyCredential;
use upgrade_passkey_client::SoftwareAuthenticator;

#[test]
fn fixture_matches_upstream_verifier() {
    let origin = "https://passkey-fixture.example";
    let rp = PasskeyRp::from_issuer(origin).unwrap();
    let authenticator = SoftwareAuthenticator::new().unwrap();

    let registration_challenge = PasskeyChallenge([1; 32]);
    let registration = authenticator
        .register(&registration_challenge.encode(), &rp.id, origin)
        .unwrap();
    let registered = verify_registration(
        &registration.client_data_json,
        &registration.attestation_object,
        &rp,
    )
    .unwrap();
    assert_eq!(registered.challenge, registration_challenge);

    let mut stored = PasskeyCredential {
        key_id: URL_SAFE_NO_PAD.encode(registered.key_id),
        public_key: URL_SAFE_NO_PAD.encode(registered.public_key.key),
        algorithm: registered.public_key.algorithm,
        ..Default::default()
    };

    let assertion_challenge = PasskeyChallenge([2; 32]);
    let user_handle = PasskeyUserHandle(42);
    let assertion = authenticator
        .assert(
            &assertion_challenge.encode(),
            &rp.id,
            origin,
            &user_handle.encode(),
        )
        .unwrap();
    let assertion: PasskeyAssertion =
        serde_json::from_value(serde_json::to_value(assertion).unwrap()).unwrap();
    let assertion = assertion.parse(&rp).unwrap();
    assert_eq!(assertion.challenge, assertion_challenge);
    assert_eq!(assertion.user_handle, user_handle);
    assert_eq!(assertion.key_id, stored.key_id);
    assertion.verify_signature(&stored).unwrap();

    let wrong_registration = SoftwareAuthenticator::new()
        .unwrap()
        .register(&registration_challenge.encode(), &rp.id, origin)
        .unwrap();
    let wrong_key = verify_registration(
        &wrong_registration.client_data_json,
        &wrong_registration.attestation_object,
        &rp,
    )
    .unwrap()
    .public_key
    .key;
    stored.public_key = URL_SAFE_NO_PAD.encode(wrong_key);
    assert_eq!(
        assertion.verify_signature(&stored),
        Err(PasskeyError::Signature)
    );
}
