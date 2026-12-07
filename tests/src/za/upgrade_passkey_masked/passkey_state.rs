/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use super::{
    CREDENTIALS_CONFLICT, assert_conflict, delete_masked_fixture, insert_masked_fixture,
    passkey::{RP_ID, api_auth, api_auth_from, browser_query, post_form},
    plant_orphaned_calendar_terms, setup_token_response,
};
use crate::{
    utils::{
        account::Account,
        server::TestServer,
        za::{
            SERVER_URL, ZA_SIGNIN_SCOPE, ZaClientKind, ZaOAuthClient, raw_token_record,
            unindex_search_account, za_drop_oauth_client, za_oauth_client, za_post,
        },
    },
    za::{STRONG, user_permissions},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use common::auth::passkey::{
    PasskeyCeremony, PasskeyChallenge, PasskeyRp, PasskeyUserHandle,
    assertion::{PasskeyAssertion, PasskeyAssertionResponse},
};
use registry::{
    schema::{
        prelude::{ObjectInner, ObjectType},
        structs::{Account as RegistryAccount, Credential, PasskeyCredential},
    },
    types::{datetime::UTCDateTime, id::ObjectId},
};
use serde_json::json;
use store::{
    registry::{
        RegistryQuery,
        write::{RegistryWrite, RegistryWriteResult},
    },
    write::{SearchIndex, now},
};
use types::id::Id;
use vault::record::VaultRecord;

pub(super) async fn existing_passkey_record_policy(test: &TestServer) {
    let admin = test.account("admin@example.com");
    let ordinary = passwordless(admin, "upgrade-passkey-policy-ordinary@example.com").await;
    insert_inert_passkey(test, &ordinary).await;
    assert_policy(test, &ordinary, false).await;
    let masked_id = insert_masked_fixture(test, &ordinary, false, None).await;
    assert_conflict(
        setup_token_response(admin, &ordinary).await,
        CREDENTIALS_CONFLICT,
    );
    assert!(
        test.server
            .za_vault_record(ordinary.id().document_id())
            .await
            .unwrap()
            .is_none()
    );
    delete_masked_fixture(test, masked_id).await;
    admin.destroy_account(ordinary).await;

    let markerless = passwordless(admin, "upgrade-passkey-policy-markerless@example.com").await;
    insert_inert_passkey(test, &markerless).await;
    let id = markerless.id().document_id();
    let pending = VaultRecord::pending(vec![0; 32], now() as i64 + 600);
    test.server
        .za_vault_write(id, &pending, None)
        .await
        .unwrap();
    let account = test
        .server
        .registry()
        .object::<RegistryAccount>(markerless.id())
        .await
        .unwrap()
        .unwrap()
        .into_user()
        .unwrap();
    assert!(account.password_credential().is_none());
    assert_policy(test, &markerless, true).await;
    assert_policy_precedes_signature_verification(test, &markerless).await;
    assert_conflict(
        setup_token_response(admin, &markerless).await,
        CREDENTIALS_CONFLICT,
    );
    assert!(test.server.za_vault_record(id).await.unwrap().is_none());
    admin.destroy_account(markerless).await;

    let client = za_oauth_client(
        test,
        admin,
        "upgrade-passkey-refusal",
        ZaClientKind::Registered,
    )
    .await;
    let pending = passwordless(admin, "upgrade-passkey-policy-pending@example.com").await;
    let issued = setup_token_response(admin, &pending).await;
    assert_eq!(issued.status, 200);
    let id = pending.id().document_id();
    let before = test.server.za_vault_record(id).await.unwrap().unwrap().cas;
    let redeem =
        json!({"username": pending.name(), "token": issued.body["token"], "password": STRONG});
    insert_inert_passkey(test, &pending).await;
    assert_policy(test, &pending, true).await;
    assert_protocol_refusals(test, &pending, &client).await;
    let masked_id = insert_masked_fixture(test, &pending, false, None).await;
    plant_orphaned_calendar_terms(test, id).await;
    assert_conflict(
        setup_token_response(admin, &pending).await,
        "account already holds calendar data",
    );
    assert_conflict(
        za_post("setup", &redeem).await,
        "account already holds calendar data",
    );
    unindex_search_account(test, SearchIndex::Calendar, id).await;
    assert_conflict(
        setup_token_response(admin, &pending).await,
        CREDENTIALS_CONFLICT,
    );
    assert_conflict(za_post("setup", &redeem).await, CREDENTIALS_CONFLICT);
    assert_eq!(
        test.server.za_vault_record(id).await.unwrap().unwrap().cas,
        before
    );
    assert_policy(test, &pending, true).await;
    delete_masked_fixture(test, masked_id).await;
    admin.destroy_account(pending).await;

    let enrolled = admin
        .create_key_user_account(
            "upgrade-passkey-policy-enrolled@example.com",
            STRONG,
            "Enrolled policy control",
            &[],
            user_permissions(),
        )
        .await;
    insert_inert_passkey(test, &enrolled).await;
    assert_protocol_refusals(test, &enrolled, &client).await;
    assert_policy(test, &enrolled, true).await;
    admin.destroy_account(enrolled).await;
    za_drop_oauth_client(test, admin, client).await;
}

async fn assert_policy_precedes_signature_verification(test: &TestServer, owner: &Account) {
    let challenge = test
        .server
        .issue_passkey_challenge(PasskeyCeremony::SignIn)
        .await
        .unwrap();
    let assertion = inert_assertion(test, owner, challenge).await;
    let rp = PasskeyRp::from_issuer(SERVER_URL).unwrap();
    let Err(error) = test
        .server
        .authenticate_passkey(&assertion, &rp, "192.0.2.49".parse().unwrap(), 0)
        .await
    else {
        panic!("the markerless pending account must be refused by the passkey policy");
    };
    assert_eq!(
        error.value_as_str(trc::Key::Reason),
        Some("Passkey sign-in is unavailable for zero-access accounts")
    );
    assert_challenge_present(test, challenge, false).await;
}

async fn assert_protocol_refusals(test: &TestServer, owner: &Account, client: &ZaOAuthClient) {
    let challenge = anonymous_challenge().await;
    let assertion = inert_assertion(test, owner, challenge).await;
    let reply = api_auth_from(json!({
        "type": "authCodePasskey", "credential": assertion, "query": browser_query(client), "consent": true,
    }), Some("192.0.2.47")).await;
    assert!(
        reply == json!({"type": "failure"}),
        "protected browser sign-in must return only failure"
    );
    assert_challenge_present(test, challenge, false).await;

    let codes = post_form(
        "device",
        &[
            ("client_id", client.client_id.as_str()),
            ("scope", ZA_SIGNIN_SCOPE),
        ],
    )
    .await;
    let challenge = anonymous_challenge().await;
    let assertion = inert_assertion(test, owner, challenge).await;
    let reply = api_auth_from(json!({
        "type": "authDevicePasskey", "credential": assertion, "code": codes["user_code"], "consent": true,
    }), Some("192.0.2.48")).await;
    assert!(
        reply == json!({"type": "failure"}),
        "protected device approval must return only failure"
    );
    assert_challenge_present(test, challenge, false).await;

    let reply = post_form(
        "token",
        &[
            ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            (
                "device_code",
                codes["device_code"].as_str().expect("fixture device code"),
            ),
            ("client_id", client.client_id.as_str()),
        ],
    )
    .await;
    assert!(
        reply == json!({"error": "authorization_pending"}),
        "device code must remain pending"
    );
}

async fn anonymous_challenge() -> PasskeyChallenge {
    let options = api_auth(json!({"type": "passkeyOptions"})).await;
    assert_eq!(options["type"], "passkeyOptions");
    assert_eq!(options["rpId"], RP_ID);
    PasskeyChallenge::parse(options["challenge"].as_str().expect("fixture challenge")).unwrap()
}

async fn inert_assertion(
    test: &TestServer,
    owner: &Account,
    challenge: PasskeyChallenge,
) -> PasskeyAssertion {
    assert_challenge_present(test, challenge, true).await;
    let rp = PasskeyRp::from_issuer(SERVER_URL).unwrap();
    let mut auth_data = rp.id_hash().to_vec();
    auth_data.extend_from_slice(&[0x05, 0, 0, 0, 0]);
    let client_data = json!({
        "type": "webauthn.get", "origin": SERVER_URL, "challenge": challenge.encode(),
    });
    let assertion = PasskeyAssertion {
        raw_id: "AA".to_owned(),
        response: PasskeyAssertionResponse {
            client_data_json: URL_SAFE_NO_PAD.encode(client_data.to_string()),
            authenticator_data: URL_SAFE_NO_PAD.encode(auth_data),
            signature: "AA".to_owned(),
            user_handle: Some(PasskeyUserHandle(owner.id().document_id()).encode()),
        },
    };
    let parsed = assertion
        .parse(&rp)
        .expect("structurally valid inert assertion");
    let account = test
        .server
        .registry()
        .object::<RegistryAccount>(owner.id())
        .await
        .unwrap()
        .unwrap()
        .into_user()
        .unwrap();
    let credential = account
        .passkeys()
        .find(|credential| credential.key_id == parsed.key_id)
        .expect("inert fixture row");
    assert!(parsed.verify_signature(credential).is_err());
    assertion
}

async fn assert_challenge_present(test: &TestServer, challenge: PasskeyChallenge, expected: bool) {
    let lookup_key = challenge.store_key(PasskeyCeremony::SignIn);
    assert_eq!(
        test.server
            .in_memory_store()
            .key_exists(lookup_key.as_slice())
            .await
            .unwrap(),
        expected
    );
}

async fn assert_policy(test: &TestServer, owner: &Account, protected: bool) {
    let id = owner.id().document_id();
    let account = test
        .server
        .registry()
        .object::<RegistryAccount>(owner.id())
        .await
        .unwrap()
        .unwrap()
        .into_user()
        .unwrap();
    assert_eq!(account.passkeys().count(), 1);
    assert_eq!(
        test.server.za_is_protected_account(id).await.unwrap(),
        protected
    );
    assert!(raw_token_record(test, id).await.is_none());
    if let Some(vault) = test.server.za_vault_record(id).await.unwrap() {
        assert!(vault.record.app_wraps.is_empty());
    }
    assert!(
        test.server
            .registry()
            .query::<Vec<Id>>(RegistryQuery::new(ObjectType::OAuthGrant).with_account(id),)
            .await
            .unwrap()
            .is_empty()
    );
}

async fn insert_inert_passkey(test: &TestServer, owner: &Account) {
    // Typed state for policy inspection. The row has no private key and its
    // public bytes cannot verify an assertion. No credential ceremony uses it.
    let registry = test.server.registry();
    let old = registry
        .get(ObjectId::new(ObjectType::Account, owner.id()))
        .await
        .unwrap()
        .unwrap();
    let mut object = old.clone();
    let ObjectInner::Account(account) = &mut object.inner else {
        unreachable!()
    };
    let RegistryAccount::User(account) = account.as_mut() else {
        unreachable!()
    };
    let credential_id = Id::new(account.next_credential_id());
    account
        .credentials
        .push(Credential::Passkey(PasskeyCredential {
            credential_id,
            key_id: "AA".to_owned(),
            public_key: "AA".to_owned(),
            description: "Inert policy fixture".to_owned(),
            created_at: UTCDateTime::now(),
            ..Default::default()
        }));
    assert_eq!(
        registry
            .write(RegistryWrite::update(owner.id(), &object, &old))
            .await
            .unwrap(),
        RegistryWriteResult::Success(owner.id())
    );
}

async fn passwordless(admin: &Account, name: &'static str) -> Account {
    admin
        .create_passwordless_user_account(
            name,
            STRONG,
            "Passkey setup policy fixture",
            &[],
            user_permissions(),
        )
        .await
}
