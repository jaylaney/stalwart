/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! Passkey policy on pending and enrolled accounts.
//!
//! Two forms of evidence are kept apart. The inert rows (`insert_inert_passkey`)
//! carry no usable key: they exercise setup blockers and the unverifiable
//! credential path. The recognized rows are real credentials the test's
//! software authenticator enrolled through the public registration path
//! while the account was ordinary; their stored rows are captured and
//! restored into the same account after provisioning by a direct registry
//! write (`restore_row`), which is instrumented fixture setup: no public
//! path can give a protected account a passkey (a password can be added to
//! a markerless pending account through the registry, so that case does not
//! use a fixture).

use super::{
    CREDENTIALS_CONFLICT, MASKED_CONFLICT, assert_conflict, delete_masked_fixture,
    edit_account_fixture, insert_masked_fixture,
    passkey::{
        RP_ID, api_auth, api_auth_from, browser_query, destroy, grants, post_form, register,
    },
    plant_orphaned_calendar_terms, setup_token_response,
};
use crate::{
    utils::{
        account::Account,
        server::TestServer,
        za::{
            HookParked, SERVER_URL, ZA_SIGNIN_SCOPE, ZaClientKind, ZaOAuthClient, raw_token_record,
            unindex_search_account, za_drop_oauth_client, za_oauth_client, za_post,
        },
    },
    za::{STRONG, mail::Traced, user_permissions},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use common::{
    auth::passkey::{
        PasskeyCeremony, PasskeyChallenge, PasskeyError, PasskeyRp, PasskeyUserHandle,
        assertion::{PasskeyAssertion, PasskeyAssertionResponse},
        server::{PASSKEY_PROTECTED_REASON, PasskeySignIn},
    },
    za::test_hooks::set_passkey_login_pause,
};
use registry::{
    schema::{
        prelude::ObjectType,
        structs::{Account as RegistryAccount, Credential, PasskeyCredential, UserAccount},
    },
    types::datetime::UTCDateTime,
};
use serde_json::{Value, json};
use store::{
    registry::RegistryQuery,
    write::{SearchIndex, now},
};
use trc::{AuthEvent, EventType};
use types::id::Id;
use upgrade_passkey_client::SoftwareAuthenticator;
use vault::record::VaultRecord;

/// A credential enrolled while the account was ordinary: the synthetic
/// authenticator stays in the test process, the stored row is captured.
struct Recognized {
    authenticator: SoftwareAuthenticator,
    row: PasskeyCredential,
    user_handle: String,
}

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

    markerless_pending_policy(test, admin).await;

    let client = za_oauth_client(
        test,
        admin,
        "upgrade-passkey-refusal",
        ZaClientKind::Registered,
    )
    .await;
    let pending = with_password(admin, "upgrade-passkey-policy-pending@example.com").await;
    let recognized = enroll_while_ordinary(test, admin, &pending).await;
    let ordinary_unknown = unknown_credential_reply(test, &pending, &client, "192.0.2.50").await;
    let issued = setup_token_response(admin, &pending).await;
    assert_eq!(issued.status, 200);
    let id = pending.id().document_id();
    let before = test.server.za_vault_record(id).await.unwrap().unwrap().cas;
    let redeem =
        json!({"username": pending.name(), "token": issued.body["token"], "password": STRONG});
    restore_row(test, &pending, &recognized).await;
    assert_recognized(test, &pending, &recognized).await;
    assert_policy(test, &pending, true).await;
    assert_protocol_refusals(
        test,
        &pending,
        &client,
        &recognized,
        (&ordinary_unknown, "192.0.2.53"),
    )
    .await;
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

    let enrolled = with_password(admin, "upgrade-passkey-policy-enrolled@example.com").await;
    let recognized = enroll_while_ordinary(test, admin, &enrolled).await;
    let ordinary_unknown = unknown_credential_reply(test, &enrolled, &client, "192.0.2.51").await;
    let issued = setup_token_response(admin, &enrolled).await;
    assert_eq!(issued.status, 200);
    assert_eq!(
        za_post(
            "setup",
            &json!({"username": enrolled.name(), "token": issued.body["token"], "password": STRONG}),
        )
        .await
        .status,
        200
    );
    restore_row(test, &enrolled, &recognized).await;
    assert_recognized(test, &enrolled, &recognized).await;
    assert_protocol_refusals(
        test,
        &enrolled,
        &client,
        &recognized,
        (&ordinary_unknown, "192.0.2.54"),
    )
    .await;
    assert_policy(test, &enrolled, true).await;
    admin.destroy_account(enrolled).await;
    za_drop_oauth_client(test, admin, client).await;
}

/// A pending vault record without a registry marker (an issuance that
/// stopped before its marker write) protects the account. The verifier
/// refuses only after a recognized credential's signature verified, so an
/// unknown or unverifiable credential answers as on an ordinary account.
/// Then setup's blockers are removed one at a time: the passkey, then the
/// masked address last.
async fn markerless_pending_policy(test: &TestServer, admin: &Account) {
    let markerless = with_password(admin, "upgrade-passkey-policy-markerless@example.com").await;
    let recognized = enroll_while_ordinary(test, admin, &markerless).await;
    let id = markerless.id().document_id();
    let client = za_oauth_client(
        test,
        admin,
        "upgrade-passkey-markerless",
        ZaClientKind::Registered,
    )
    .await;
    // Positive control while the account is still ordinary: the same
    // credential signs in and traces `Success`, so the subscription that
    // finds none below is known to work.
    restore_row(test, &markerless, &recognized).await;
    assert_ordinary_sign_in_traces_success(test, &markerless, &recognized).await;
    remove_passkey_rows(test, &markerless).await;
    // Fixture setup: the stopped issuance's record.
    let pending = VaultRecord::pending(vec![0; 32], now() as i64 + 600);
    test.server
        .za_vault_write(id, &pending, None)
        .await
        .unwrap();
    restore_row(test, &markerless, &recognized).await;
    assert!(
        account_row(test, &markerless)
            .await
            .password_credential()
            .is_none()
    );
    assert_recognized(test, &markerless, &recognized).await;
    assert_policy(test, &markerless, true).await;
    assert_policy_follows_signature_verification(test, &markerless, &recognized).await;

    // The real browser handler refuses the same correctly signed assertion.
    let challenge = anonymous_challenge(test).await;
    let assertion = signed(&recognized, challenge);
    let traced = Traced::start(&AUTH_OUTCOMES);
    let reply = api_auth_from(
        json!({
            "type": "authCodePasskey", "credential": assertion, "query": browser_query(&client), "consent": true,
        }),
        Some("192.0.2.55"),
    )
    .await;
    assert!(
        reply == json!({"type": "failure"}),
        "a markerless pending account's browser sign-in must return only failure"
    );
    assert_challenge_present(test, challenge, false).await;
    assert_protected_trace(traced, id).await;
    assert!(grants(test, &markerless).await.is_empty());
    assert!(raw_token_record(test, id).await.is_none());

    let masked_id = insert_masked_fixture(test, &markerless, false, None).await;
    assert_conflict(
        setup_token_response(admin, &markerless).await,
        CREDENTIALS_CONFLICT,
    );
    assert!(test.server.za_vault_record(id).await.unwrap().is_none());
    remove_passkey_rows(test, &markerless).await;
    assert_conflict(
        setup_token_response(admin, &markerless).await,
        MASKED_CONFLICT,
    );
    assert!(test.server.za_vault_record(id).await.unwrap().is_none());
    delete_masked_fixture(test, masked_id).await;
    assert_eq!(setup_token_response(admin, &markerless).await.status, 200);
    admin.destroy_account(markerless).await;
    za_drop_oauth_client(test, admin, client).await;
}

/// The direct verifier admits an ordinary account's recognized credential and
/// traces `Success` for it.
async fn assert_ordinary_sign_in_traces_success(
    test: &TestServer,
    owner: &Account,
    recognized: &Recognized,
) {
    let rp = PasskeyRp::from_issuer(SERVER_URL).unwrap();
    let challenge = issued_challenge(test).await;
    let assertion = parsed(
        recognized
            .authenticator
            .assert(
                &challenge.encode(),
                RP_ID,
                SERVER_URL,
                &recognized.user_handle,
            )
            .unwrap(),
    );
    let traced = Traced::start(&AUTH_OUTCOMES);
    let result = test
        .server
        .authenticate_passkey(&assertion, &rp, "192.0.2.56".parse().unwrap(), 0)
        .await;
    assert!(matches!(result, Ok(PasskeySignIn::Authenticated(_))));
    let events = traced.finish().await;
    assert!(
        events
            .iter()
            .any(|event| event.typ == EventType::Auth(AuthEvent::Success)
                && event.account_id == Some(owner.id().document_id() as u64)),
        "an ordinary sign-in must trace a success: {events:#?}"
    );
    assert_challenge_present(test, challenge, false).await;
}

async fn assert_policy_follows_signature_verification(
    test: &TestServer,
    owner: &Account,
    recognized: &Recognized,
) {
    let rp = PasskeyRp::from_issuer(SERVER_URL).unwrap();
    let ip = "192.0.2.49".parse().unwrap();
    let other = SoftwareAuthenticator::new().unwrap();

    // An unknown credential answers as it does for an ordinary account.
    let challenge = issued_challenge(test).await;
    let assertion = parsed(
        other
            .assert(
                &challenge.encode(),
                RP_ID,
                SERVER_URL,
                &recognized.user_handle,
            )
            .unwrap(),
    );
    assert!(matches!(
        test.server
            .authenticate_passkey(&assertion, &rp, ip, 0)
            .await,
        Ok(PasskeySignIn::UnknownCredential)
    ));
    assert_challenge_present(test, challenge, false).await;

    // The recognized credential id with a signature it did not make fails
    // signature verification, not the zero-access policy.
    let challenge = issued_challenge(test).await;
    let mut forged = other
        .assert(
            &challenge.encode(),
            RP_ID,
            SERVER_URL,
            &recognized.user_handle,
        )
        .unwrap();
    forged.raw_id = recognized.row.key_id.clone();
    let Err(error) = test
        .server
        .authenticate_passkey(&parsed(forged), &rp, ip, 0)
        .await
    else {
        panic!("a signature the recognized key did not make must be refused");
    };
    assert_eq!(
        error.value_as_str(trc::Key::Reason),
        Some(PasskeyError::Signature.as_str())
    );
    assert_challenge_present(test, challenge, false).await;

    // A correctly signed assertion of the recognized credential reaches the
    // policy, after signature verification.
    let challenge = issued_challenge(test).await;
    let assertion = parsed(
        recognized
            .authenticator
            .assert(
                &challenge.encode(),
                RP_ID,
                SERVER_URL,
                &recognized.user_handle,
            )
            .unwrap(),
    );
    let traced = Traced::start(&AUTH_OUTCOMES);
    let result = test
        .server
        .authenticate_passkey(&assertion, &rp, ip, 0)
        .await;
    assert_no_success(&traced.finish().await, owner.id().document_id());
    let Err(error) = result else {
        panic!("the markerless pending account must be refused by the passkey policy");
    };
    assert_eq!(
        error.value_as_str(trc::Key::Reason),
        Some(PASSKEY_PROTECTED_REASON)
    );
    assert_challenge_present(test, challenge, false).await;
    assert!(grants(test, owner).await.is_empty());
}

/// Correctly signed assertions of a recognized credential, through the real
/// browser and device handlers.
async fn assert_protocol_refusals(
    test: &TestServer,
    owner: &Account,
    client: &ZaOAuthClient,
    recognized: &Recognized,
    (ordinary_unknown, unknown_ip): (&Value, &str),
) {
    let id = owner.id().document_id();

    let challenge = anonymous_challenge(test).await;
    let assertion = signed(recognized, challenge);
    let traced = Traced::start(&AUTH_OUTCOMES);
    let reply = api_auth_from(json!({
        "type": "authCodePasskey", "credential": assertion, "query": browser_query(client), "consent": true,
    }), Some("192.0.2.47")).await;
    assert!(
        reply == json!({"type": "failure"}),
        "protected browser sign-in must return only failure"
    );
    assert_challenge_present(test, challenge, false).await;
    assert_protected_trace(traced, id).await;

    let codes = post_form(
        "device",
        &[
            ("client_id", client.client_id.as_str()),
            ("scope", ZA_SIGNIN_SCOPE),
        ],
    )
    .await;
    let challenge = anonymous_challenge(test).await;
    let assertion = signed(recognized, challenge);
    let traced = Traced::start(&AUTH_OUTCOMES);
    let reply = api_auth_from(json!({
        "type": "authDevicePasskey", "credential": assertion, "code": codes["user_code"], "consent": true,
    }), Some("192.0.2.48")).await;
    assert!(
        reply == json!({"type": "failure"}),
        "protected device approval must return only failure"
    );
    assert_challenge_present(test, challenge, false).await;
    assert_protected_trace(traced, id).await;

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

    // No protected/unprotected oracle: an unknown credential answers as it
    // did while the same account was ordinary.
    assert_eq!(
        &unknown_credential_reply(test, owner, client, unknown_ip).await,
        ordinary_unknown
    );
    assert!(grants(test, owner).await.is_empty());
    assert!(raw_token_record(test, id).await.is_none());
}

/// Release finding 3: the login handler rechecks the account after the
/// verifier admitted the passkey. The account becomes protected while the
/// sign-in is parked between the two checks (`PASSKEY_LOGIN_PAUSE`); the
/// markerless pending record is planted directly as fixture setup.
pub(super) async fn login_recheck_refuses_account_protected_mid_login(test: &TestServer) {
    let admin = test.account("admin@example.com");
    let owner = with_password(admin, "upgrade-passkey-login-race-owner@example.com").await;
    let id = owner.id().document_id();
    let (authenticator, _, user_handle) = register(&owner).await;
    let client = za_oauth_client(
        test,
        admin,
        "upgrade-passkey-login-race",
        ZaClientKind::Registered,
    )
    .await;
    let challenge = anonymous_challenge(test).await;
    let assertion = serde_json::to_value(
        authenticator
            .assert(&challenge.encode(), RP_ID, SERVER_URL, &user_handle)
            .unwrap(),
    )
    .unwrap();
    let body = json!({
        "type": "authCodePasskey", "credential": assertion, "query": browser_query(&client), "consent": true,
    });

    let traced = Traced::start(&AUTH_OUTCOMES);
    let parked = HookParked::start(id, set_passkey_login_pause, async move {
        api_auth_from(body, Some("192.0.2.52")).await
    })
    .await;
    assert!(!test.server.za_is_protected_account(id).await.unwrap());
    let pending = VaultRecord::pending(vec![0; 32], now() as i64 + 600);
    test.server
        .za_vault_write(id, &pending, None)
        .await
        .unwrap();
    let reply = parked.finish().await;
    assert!(
        reply == json!({"type": "failure"}),
        "an account protected mid-login must return only failure"
    );
    assert_challenge_present(test, challenge, false).await;
    // The verifier ran while the account was ordinary, so its success is
    // traced; the post-token recheck's refusal must follow it.
    let events = traced.finish().await;
    let success = events.iter().position(|event| {
        event.typ == EventType::Auth(AuthEvent::Success) && event.account_id == Some(id as u64)
    });
    let refusal = events.iter().position(|event| {
        event.typ == EventType::Auth(AuthEvent::Failed)
            && event.account_id == Some(id as u64)
            && event.reason == PASSKEY_PROTECTED_REASON
    });
    assert!(
        matches!((success, refusal), (Some(s), Some(r)) if s < r),
        "the verifier's success must be followed by the recheck's refusal: {events:#?}"
    );
    assert!(grants(test, &owner).await.is_empty());
    assert!(raw_token_record(test, id).await.is_none());

    // The password and passkey block setup, which withdraws the fixture record.
    assert_conflict(
        setup_token_response(admin, &owner).await,
        CREDENTIALS_CONFLICT,
    );
    assert!(test.server.za_vault_record(id).await.unwrap().is_none());
    za_drop_oauth_client(test, admin, client).await;
    admin.destroy_account(owner).await;
}

/// Both outcomes of a sign-in: a refusal traces `Failed`, a sign-in that got
/// through traces `Success`.
const AUTH_OUTCOMES: [EventType; 2] = [
    EventType::Auth(AuthEvent::Failed),
    EventType::Auth(AuthEvent::Success),
];

/// No `Success` event names the account.
fn assert_no_success(events: &[crate::za::mail::TracedEvent], account_id: u32) {
    assert!(
        !events
            .iter()
            .any(|event| event.typ == EventType::Auth(AuthEvent::Success)
                && event.account_id == Some(account_id as u64)),
        "a refused sign-in must not trace a success: {events:#?}"
    );
}

async fn assert_protected_trace(traced: Traced, account_id: u32) {
    let events = traced.finish().await;
    assert_no_success(&events, account_id);
    assert!(
        events
            .iter()
            .any(|event| event.account_id == Some(account_id as u64)
                && event.reason == PASSKEY_PROTECTED_REASON),
        "the protected refusal must be traced with its fixed reason: {events:#?}"
    );
}

/// The browser reply for a correctly signed credential the account does not
/// hold.
async fn unknown_credential_reply(
    test: &TestServer,
    owner: &Account,
    client: &ZaOAuthClient,
    ip: &str,
) -> Value {
    let challenge = anonymous_challenge(test).await;
    let assertion = SoftwareAuthenticator::new()
        .unwrap()
        .assert(
            &challenge.encode(),
            RP_ID,
            SERVER_URL,
            &PasskeyUserHandle(owner.id().document_id()).encode(),
        )
        .unwrap();
    let reply = api_auth_from(
        json!({
            "type": "authCodePasskey", "credential": assertion, "query": browser_query(client),
            "consent": true,
        }),
        Some(ip),
    )
    .await;
    assert_challenge_present(test, challenge, false).await;
    assert_ne!(reply["type"], "authenticated");
    reply
}

/// Register a credential through the public path while the account is
/// ordinary, capture its stored row, then remove the credential and the
/// password through the public paths so setup can be issued.
async fn enroll_while_ordinary(test: &TestServer, admin: &Account, owner: &Account) -> Recognized {
    let (authenticator, credential_id, user_handle) = register(owner).await;
    let row = account_row(test, owner)
        .await
        .passkeys()
        .find(|row| row.credential_id == credential_id)
        .cloned()
        .expect("the registered credential's stored row");
    destroy(owner, owner, credential_id).await;
    admin
        .registry_update_object(
            ObjectType::Account,
            owner.id(),
            json!({
                "credentials/0": null,
            }),
        )
        .await;
    assert!(account_row(test, owner).await.credentials.is_empty());
    Recognized {
        authenticator,
        row,
        user_handle,
    }
}

/// Instrumented fixture setup: restore the captured row into the same account.
async fn restore_row(test: &TestServer, owner: &Account, recognized: &Recognized) {
    let mut row = recognized.row.clone();
    edit_account_fixture(test, owner, |account| {
        if account
            .credentials
            .values()
            .any(|credential| credential.credential_id() == row.credential_id)
        {
            row.credential_id = Id::new(account.next_credential_id());
        }
        account.credentials.push(Credential::Passkey(row));
    })
    .await;
}

/// Instrumented fixture setup: drop every passkey row, keeping the others.
async fn remove_passkey_rows(test: &TestServer, owner: &Account) {
    edit_account_fixture(test, owner, |account| {
        account.credentials = account
            .credentials
            .values()
            .filter(|credential| !matches!(credential, Credential::Passkey(_)))
            .cloned()
            .collect();
    })
    .await;
    assert_eq!(account_row(test, owner).await.passkeys().count(), 0);
}

/// Independent of the sign-in handlers: the stored row verifies a signature
/// the synthetic authenticator made over a locally chosen challenge.
async fn assert_recognized(test: &TestServer, owner: &Account, recognized: &Recognized) {
    let rp = PasskeyRp::from_issuer(SERVER_URL).unwrap();
    let raw = parsed(
        recognized
            .authenticator
            .assert(
                &PasskeyChallenge::random().encode(),
                RP_ID,
                SERVER_URL,
                &recognized.user_handle,
            )
            .unwrap(),
    );
    let assertion = raw.parse(&rp).unwrap();
    assert_eq!(
        assertion.user_handle,
        PasskeyUserHandle(owner.id().document_id())
    );
    let account = account_row(test, owner).await;
    let stored = account
        .passkeys()
        .find(|credential| credential.key_id == assertion.key_id)
        .expect("the restored row is recognized by its credential id");
    assertion.verify_signature(stored).unwrap();
}

fn parsed(assertion: upgrade_passkey_client::Assertion) -> PasskeyAssertion {
    serde_json::from_value(serde_json::to_value(assertion).unwrap()).unwrap()
}

fn signed(recognized: &Recognized, challenge: PasskeyChallenge) -> Value {
    serde_json::to_value(
        recognized
            .authenticator
            .assert(
                &challenge.encode(),
                RP_ID,
                SERVER_URL,
                &recognized.user_handle,
            )
            .unwrap(),
    )
    .unwrap()
}

async fn issued_challenge(test: &TestServer) -> PasskeyChallenge {
    let challenge = test
        .server
        .issue_passkey_challenge(PasskeyCeremony::SignIn)
        .await
        .unwrap();
    assert_challenge_present(test, challenge, true).await;
    challenge
}

async fn anonymous_challenge(test: &TestServer) -> PasskeyChallenge {
    let options = api_auth(json!({"type": "passkeyOptions"})).await;
    assert_eq!(options["type"], "passkeyOptions");
    assert_eq!(options["rpId"], RP_ID);
    let challenge =
        PasskeyChallenge::parse(options["challenge"].as_str().expect("fixture challenge")).unwrap();
    assert_challenge_present(test, challenge, true).await;
    challenge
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
    let account = account_row(test, owner).await;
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
    edit_account_fixture(test, owner, |account| {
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
    })
    .await;
    // The inert row is recognized by id but cannot verify any assertion.
    let rp = PasskeyRp::from_issuer(SERVER_URL).unwrap();
    let mut auth_data = rp.id_hash().to_vec();
    auth_data.extend_from_slice(&[0x05, 0, 0, 0, 0]);
    let client_data = json!({
        "type": "webauthn.get", "origin": SERVER_URL,
        "challenge": PasskeyChallenge::random().encode(),
    });
    let raw = PasskeyAssertion {
        raw_id: "AA".to_owned(),
        response: PasskeyAssertionResponse {
            client_data_json: URL_SAFE_NO_PAD.encode(client_data.to_string()),
            authenticator_data: URL_SAFE_NO_PAD.encode(auth_data),
            signature: "AA".to_owned(),
            user_handle: Some(PasskeyUserHandle(owner.id().document_id()).encode()),
        },
    };
    let assertion = raw.parse(&rp).expect("structurally valid inert assertion");
    let account = account_row(test, owner).await;
    let credential = account
        .passkeys()
        .find(|credential| credential.key_id == assertion.key_id)
        .expect("inert fixture row");
    assert!(assertion.verify_signature(credential).is_err());
}

async fn account_row(test: &TestServer, owner: &Account) -> UserAccount {
    test.server
        .registry()
        .object::<RegistryAccount>(owner.id())
        .await
        .unwrap()
        .unwrap()
        .into_user()
        .unwrap()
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

async fn with_password(admin: &Account, name: &'static str) -> Account {
    admin
        .create_user_account(
            name,
            STRONG,
            "Passkey setup policy fixture",
            &[],
            user_permissions(),
        )
        .await
}
