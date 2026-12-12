/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use super::{CREDENTIALS_CONFLICT, MASKED_CONFLICT, assert_conflict, masked, setup_token_response};
use crate::{
    utils::{
        account::Account,
        jmap::JmapResponse,
        server::TestServer,
        tls::fixture_https_client_builder,
        za::{
            SERVER_URL, ZA_SIGNIN_SCOPE, ZaClientKind, ZaOAuthClient, za_bearer_session,
            za_drop_oauth_client, za_exchange, za_oauth_client, za_refresh, za_setup_token,
            za_sign_in,
        },
    },
    za::{STRONG, mail::Traced, user_permissions},
};
use common::auth::passkey::PasskeyChallenge;
use http::auth::oauth::{ErrorType, OAuthResponse, TokenResponse};
use registry::schema::{
    prelude::{ObjectType, Property},
    structs::Account as RegistryAccount,
};
use serde_json::{Value, json};
use store::registry::RegistryQuery;
use trc::{EventType, HttpEvent};
use types::id::Id;
use upgrade_passkey_client::{Registration, SoftwareAuthenticator};

pub(super) const RP_ID: &str = "127.0.0.1";

pub(super) async fn ordinary_passkey_registration_and_revocation(test: &TestServer) {
    let admin = test.account("admin@example.com");
    let owner = admin
        .create_user_account(
            "upgrade-passkey-oauth-owner@example.com",
            STRONG,
            "Upgrade passkey OAuth owner",
            &[],
            user_permissions(),
        )
        .await;
    let (authenticator, credential_id, user_handle) = register(&owner).await;
    let client = za_oauth_client(
        test,
        admin,
        "upgrade-passkey-oauth",
        ZaClientKind::Registered,
    )
    .await;
    let masked = masked::create(&owner).await;
    assert_conflict(
        setup_token_response(admin, &owner).await,
        CREDENTIALS_CONFLICT,
    );
    assert_admin_insertion_denied(admin, &owner).await;

    let password_grant = za_sign_in(test, &client, owner.name(), STRONG, None).await;
    let browser = browser_grant(&authenticator, &user_handle, &client).await;
    let device = device_grant(&authenticator, &user_handle, &client).await;
    let mut refresh_tokens = vec![password_grant.refresh];
    for grant in [browser, device] {
        assert_eq!(grant.username, owner.name());
        assert_eq!(za_bearer_session(&grant.access_token).await.0, 200);
        refresh_tokens.push(
            grant
                .refresh_token
                .expect("passkey sign-in issued refresh token"),
        );
    }
    let mut warmed = Vec::new();
    for token in refresh_tokens {
        let TokenResponse::Granted(grant) = za_refresh(&client, &token).await else {
            panic!("ordinary refresh must succeed before passkey removal");
        };
        assert_eq!(za_bearer_session(&grant.access_token).await.0, 200);
        warmed.push(
            grant
                .refresh_token
                .expect("ordinary refresh issued replacement token"),
        );
    }
    assert_eq!(grants(test, &owner).await.len(), 3);
    destroy(&owner, &owner, credential_id).await;
    assert!(grants(test, &owner).await.is_empty());
    for token in warmed {
        assert_revoked(&client, &token).await;
    }
    assert_conflict(setup_token_response(admin, &owner).await, MASKED_CONFLICT);
    masked::destroy(&owner, masked.id).await;

    let (authenticator, credential_id, user_handle) = register(&owner).await;
    // An admin may rename an existing public credential on an ordinary account.
    let row = test
        .server
        .registry()
        .object::<RegistryAccount>(owner.id())
        .await
        .unwrap()
        .unwrap()
        .into_user()
        .unwrap();
    let index = row
        .credentials
        .values()
        .position(|item| item.credential_id() == credential_id)
        .expect("stored credential to rename");
    admin
        .registry_update_object(
            ObjectType::Account,
            owner.id(),
            json!({
                format!("credentials/{index}/description"): "Renamed ordinary fixture",
            }),
        )
        .await;
    let row = owner
        .jmap_method_call(
            "x:Passkey/get",
            json!({
                "accountId": owner.id(), "ids": [credential_id],
            }),
        )
        .await;
    assert_eq!(
        row.method_response()["list"][0]["description"],
        "Renamed ordinary fixture"
    );
    let browser = browser_grant(&authenticator, &user_handle, &client).await;
    assert_eq!(za_bearer_session(&browser.access_token).await.0, 200);
    destroy(admin, &owner, credential_id).await;
    assert!(grants(test, &owner).await.is_empty());
    assert_revoked(
        &client,
        &browser.refresh_token.expect("admin removal control grant"),
    )
    .await;

    let owner_credentials = owner
        .jmap_method_call(
            "x:Passkey/get",
            json!({
                "accountId": owner.id(), "ids": [credential_id],
            }),
        )
        .await;
    assert_eq!(
        owner_credentials.method_response()["notFound"],
        json!([credential_id])
    );
    za_drop_oauth_client(test, admin, client).await;
    admin.destroy_account(owner).await;
}

pub(super) async fn protected_registration_refused(test: &TestServer) {
    let admin = test.account("admin@example.com");
    let pending = admin
        .create_passwordless_user_account(
            "upgrade-passkey-pending-owner@example.com",
            STRONG,
            "Upgrade pending owner",
            &[],
            user_permissions(),
        )
        .await;
    za_setup_token(admin, pending.name()).await;
    let enrolled = admin
        .create_key_user_account(
            "upgrade-passkey-enrolled-owner@example.com",
            STRONG,
            "Upgrade enrolled owner",
            &[],
            user_permissions(),
        )
        .await;
    for (owner, can_sign_in_with_password) in [(pending, false), (enrolled, true)] {
        let caller = if can_sign_in_with_password {
            &owner
        } else {
            admin
        };
        let options = registration_options(caller, &owner).await;
        assert_eq!(options.call_id_at(0), "0");
        assert_eq!(options.error_type_at(0), Some("forbidden"));

        // Syntactically valid attestation with an unissued challenge. The
        // temporary authenticator is dropped without saving its private key.
        let registration = SoftwareAuthenticator::new()
            .unwrap()
            .register(&PasskeyChallenge::random().encode(), RP_ID, SERVER_URL)
            .unwrap();
        let response = caller
            .jmap_method_call(
                "x:Passkey/set",
                json!({
                    "accountId": owner.id(),
                    "create": {"i0": {
                        "description": "Protected fixture",
                        "registration": registration,
                    }},
                }),
            )
            .await;
        assert_eq!(response.name_at(0), "x:Passkey/set");
        assert_eq!(response.call_id_at(0), "0");
        assert_eq!(response.not_created(0)["type"], "forbidden");

        assert_admin_insertion_denied(admin, &owner).await;
        let result = masked::creation_response(caller, &owner).await;
        assert_eq!(result.name_at(0), "x:MaskedEmail/set");
        assert_eq!(result.call_id_at(0), "0");
        assert_eq!(result.not_created(0)["type"], "forbidden");

        let row = test
            .server
            .registry()
            .object::<RegistryAccount>(owner.id())
            .await
            .unwrap()
            .unwrap()
            .into_user()
            .unwrap();
        assert!(row.passkeys().next().is_none());
        assert!(
            test.server
                .registry()
                .query::<Vec<Id>>(
                    RegistryQuery::new(ObjectType::MaskedEmail)
                        .with_account(owner.id().document_id()),
                )
                .await
                .unwrap()
                .is_empty()
        );
        assert!(grants(test, &owner).await.is_empty());
        admin.destroy_account(owner).await;
    }
}

pub(super) async fn registration_options_secret_tracing_by_account_kind(test: &TestServer) {
    // Project owner decision, 2026-12-07: ordinary accounts keep upstream's
    // request-body tracing; only a key account's JMAP bodies stay untraced.
    const ORDINARY_SECRET: &str = "upgrade-passkey-ordinary-secret-control";
    const PLAIN_ECHO: &str = "upgrade-passkey-plain-echo-control";
    let admin = test.account("admin@example.com");
    let owner = admin
        .create_user_account(
            "upgrade-passkey-trace-owner@example.com",
            STRONG,
            "Passkey registration trace fixture",
            &[],
            user_permissions(),
        )
        .await;
    let key = admin
        .create_key_user_account(
            "upgrade-passkey-trace-key@example.com",
            STRONG,
            "Passkey registration key trace fixture",
            &[],
            user_permissions(),
        )
        .await;

    let traced = Traced::start(&[
        EventType::Http(HttpEvent::RequestBody),
        EventType::Http(HttpEvent::ResponseBody),
    ]);
    // The key account sends its own current password.
    let refused = key
        .jmap_method_calls(json!([
            ["x:Passkey/registrationOptions", {
                "accountId": key.id(), "currentSecret": STRONG,
            }, "fixture-key-options"],
        ]))
        .await;
    let ordinary = owner
        .jmap_method_calls(json!([
            ["x:Passkey/registrationOptions", {
                "accountId": owner.id(), "currentSecret": ORDINARY_SECRET,
            }, "fixture-options"],
            ["Core/echo", {"fixture": PLAIN_ECHO}, "fixture-plain-echo"],
        ]))
        .await;
    let events = traced.finish().await;
    assert_eq!(refused.call_id_at(0), "fixture-key-options");
    assert_eq!(refused.error_type_at(0), Some("forbidden"));
    assert_eq!(ordinary.call_id_at(0), "fixture-options");
    assert_eq!(ordinary.error_type_at(0), Some("forbidden"));
    assert_eq!(ordinary.response_at(1)["fixture"], PLAIN_ECHO);
    assert!(
        events
            .iter()
            .any(|event| event.typ == EventType::Http(HttpEvent::RequestBody)
                && event.text.contains(ORDINARY_SECRET)
                && event.text.contains(PLAIN_ECHO)),
        "an ordinary account's JMAP request body is traced as upstream traces it"
    );
    assert!(
        events.iter().all(|event| !event.text.contains(STRONG)),
        "a key account's password appeared in an HTTP body trace"
    );
    admin.destroy_account(key).await;
    admin.destroy_account(owner).await;
}

async fn registration_options(caller: &Account, owner: &Account) -> JmapResponse {
    caller
        .jmap_method_call(
            "x:Passkey/registrationOptions",
            json!({
                "accountId": owner.id(), "currentSecret": STRONG,
            }),
        )
        .await
}

pub(super) async fn register(owner: &Account) -> (SoftwareAuthenticator, Id, String) {
    let (challenge, user_handle) = owner_registration_parameters(owner).await;
    let authenticator = SoftwareAuthenticator::new().unwrap();
    let registration = authenticator
        .register(&challenge, RP_ID, SERVER_URL)
        .unwrap();
    let response = submit_registration(owner, owner, registration).await;
    (authenticator, response.created_id(0), user_handle)
}

async fn owner_registration_parameters(owner: &Account) -> (String, String) {
    let options = registration_options(owner, owner).await;
    assert_eq!(options.name_at(0), "x:Passkey/registrationOptions");
    let public_key = &options.method_response()["publicKey"];
    assert_eq!(public_key["rp"]["id"], RP_ID);
    let challenge = public_key["challenge"]
        .as_str()
        .expect("registration challenge")
        .to_owned();
    let user_handle = public_key["user"]["id"]
        .as_str()
        .expect("synthetic user handle")
        .to_owned();
    (challenge, user_handle)
}

pub(super) async fn public_only_registration(owner: &Account) -> Registration {
    let (challenge, _) = owner_registration_parameters(owner).await;
    let authenticator = SoftwareAuthenticator::new().unwrap();
    let registration = authenticator
        .register(&challenge, RP_ID, SERVER_URL)
        .unwrap();
    drop(authenticator);
    registration
}

pub(super) async fn submit_registration(
    caller: &Account,
    owner: &Account,
    registration: Registration,
) -> JmapResponse {
    caller
        .jmap_method_call(
            "x:Passkey/set",
            json!({
                "accountId": owner.id(),
                "create": {"i0": {"description": "Ordinary upgrade fixture", "registration": registration}},
            }),
        )
        .await
}

pub(super) async fn destroy(caller: &Account, owner: &Account, credential_id: Id) {
    caller
        .jmap_method_call(
            "x:Passkey/set",
            json!({
                "accountId": owner.id(), "destroy": [credential_id],
            }),
        )
        .await
        .assert_destroyed(&[credential_id]);
}

async fn assert_admin_insertion_denied(admin: &Account, owner: &Account) {
    // Only writable properties are submitted. The input contains no key material.
    let response = admin
        .registry_update(
            ObjectType::Account,
            [(
                owner.id(),
                json!({
                    "credentials/100": {"@type": "Passkey", "description": "Inert fixture"},
                }),
            )],
        )
        .await;
    let error = response.not_updated(owner.id_string());
    assert_eq!(error["type"], "invalidProperties");
    assert_eq!(error["properties"], json!([Property::Credentials]));
}

async fn browser_grant(
    authenticator: &SoftwareAuthenticator,
    user_handle: &str,
    client: &ZaOAuthClient,
) -> OAuthResponse {
    let assertion = sign_in_assertion(authenticator, user_handle).await;
    let login = api_auth(json!({
        "type": "authCodePasskey", "credential": assertion, "query": browser_query(client),
        "consent": true,
    }))
    .await;
    assert_eq!(login["type"], "authenticated");
    let redirect = reqwest::Url::parse(login["location"].as_str().expect("redirect URL")).unwrap();
    let (_, code) = redirect
        .query_pairs()
        .find(|(name, _)| name == "code")
        .expect("OAuth code");
    let TokenResponse::Granted(grant) = za_exchange(client, &code).await else {
        panic!("ordinary passkey browser sign-in must grant tokens");
    };
    grant
}

pub(super) fn browser_query(client: &ZaOAuthClient) -> String {
    let mut query = reqwest::Url::parse("https://example.org/").unwrap();
    query.query_pairs_mut().extend_pairs([
        ("response_type", "code"),
        ("client_id", client.client_id.as_str()),
        ("redirect_uri", client.redirect_uri.as_str()),
        ("scope", ZA_SIGNIN_SCOPE),
        (
            "code_challenge",
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM",
        ),
        ("code_challenge_method", "S256"),
        ("state", "upgrade-passkey-browser"),
    ]);
    query.query().unwrap().to_owned()
}

async fn device_grant(
    authenticator: &SoftwareAuthenticator,
    user_handle: &str,
    client: &ZaOAuthClient,
) -> OAuthResponse {
    let codes = post_form(
        "device",
        &[
            ("client_id", client.client_id.as_str()),
            ("scope", ZA_SIGNIN_SCOPE),
        ],
    )
    .await;
    let assertion = sign_in_assertion(authenticator, user_handle).await;
    let login = api_auth(json!({
        "type": "authDevicePasskey", "credential": assertion, "code": codes["user_code"], "consent": true,
    })).await;
    assert_eq!(login, json!({"type": "verified"}));
    let response = post_form(
        "token",
        &[
            ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            (
                "device_code",
                codes["device_code"].as_str().expect("device code"),
            ),
            ("client_id", client.client_id.as_str()),
        ],
    )
    .await;
    let Ok(TokenResponse::Granted(grant)) = serde_json::from_value(response) else {
        panic!("ordinary passkey device approval must grant tokens");
    };
    grant
}

async fn sign_in_assertion(authenticator: &SoftwareAuthenticator, user_handle: &str) -> Value {
    let options = api_auth(json!({"type": "passkeyOptions"})).await;
    assert_eq!(options["type"], "passkeyOptions");
    assert_eq!(options["rpId"], RP_ID);
    let assertion = authenticator
        .assert(
            options["challenge"].as_str().expect("sign-in challenge"),
            RP_ID,
            SERVER_URL,
            user_handle,
        )
        .unwrap();
    json!({
        "rawId": assertion.raw_id,
        "response": {
            "clientDataJSON": assertion.response.client_data_json,
            "authenticatorData": assertion.response.authenticator_data,
            "signature": assertion.response.signature,
            "userHandle": assertion.response.user_handle,
        },
    })
}

pub(super) async fn api_auth(body: Value) -> Value {
    api_auth_from(body, None).await
}

pub(super) async fn api_auth_from(body: Value, forwarded_ip: Option<&str>) -> Value {
    let mut request = fixture_https_client_builder()
        .build()
        .unwrap()
        .post(format!("{SERVER_URL}/api/auth"))
        .json(&body);
    if let Some(ip) = forwarded_ip {
        request = request.header("X-Forwarded-For", ip);
    }
    let response = request.send().await.unwrap();
    assert_eq!(response.status().as_u16(), 200);
    response.json().await.expect("auth response JSON")
}

pub(super) async fn post_form(path: &str, form: &[(&str, &str)]) -> Value {
    fixture_https_client_builder()
        .build()
        .unwrap()
        .post(format!("{SERVER_URL}/auth/{path}"))
        .form(form)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .expect("OAuth form response JSON")
}

pub(super) async fn grants(test: &TestServer, owner: &Account) -> Vec<Id> {
    test.server
        .registry()
        .query::<Vec<Id>>(
            RegistryQuery::new(ObjectType::OAuthGrant).with_account(owner.id().document_id()),
        )
        .await
        .unwrap()
}

async fn assert_revoked(client: &ZaOAuthClient, token: &str) {
    assert!(
        matches!(
            za_refresh(client, token).await,
            TokenResponse::Error {
                error: ErrorType::InvalidGrant
            }
        ),
        "removing a passkey must revoke previously issued refresh tokens"
    );
}
