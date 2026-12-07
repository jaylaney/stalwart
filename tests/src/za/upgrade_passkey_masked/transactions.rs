/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use super::{
    CREDENTIALS_CONFLICT, MASKED_CONFLICT, assert_conflict, delete_masked_fixture,
    edit_account_fixture, insert_masked_fixture,
    passkey::{destroy, public_only_registration, submit_registration},
    setup_token_response,
};
use crate::{
    utils::{account::Account, jmap::JmapResponse, server::TestServer, za::HookParked},
    za::{STRONG, user_permissions},
};
use common::za::test_hooks::{
    Pause, set_masked_registry_commit_pause, set_passkey_registration_pause,
    set_setup_token_account_pause, set_setup_token_marker_pause, set_setup_token_pause,
    set_setup_token_withdraw_pause,
};
use registry::{
    schema::{
        prelude::{ObjectInner, ObjectType},
        structs::{Account as RegistryAccount, Credential, PasswordCredential},
    },
    types::id::ObjectId,
};
use serde_json::json;
use std::{sync::Arc, time::Duration};
use store::{
    registry::{RegistryQuery, write::RegistryWrite},
    write::now,
};
use types::id::Id;
use vault::{
    ZA_MARKER,
    record::{VaultRecord, VaultState},
};

pub(super) async fn masked_writer_and_setup_commit_orders(test: &TestServer) {
    let admin = test.account("admin@example.com");
    let owner = passwordless(admin, "upgrade-masked-transaction-owner@example.com").await;
    let id = owner.id().document_id();
    let registry = test.server.registry();

    // Setup has finished its initial check and is about to publish pending state.
    let parked = HookParked::start(id, set_setup_token_pause, {
        let (admin, owner) = (admin.clone(), owner.clone());
        async move { setup_token_response(&admin, &owner).await }
    })
    .await;
    let created = create_disabled_mask(admin, &owner).await.created_id(0);
    assert_conflict(parked.finish().await, MASKED_CONFLICT);
    assert!(test.server.za_vault_record(id).await.unwrap().is_none());
    assert_eq!(mask_ids(test, id).await, vec![created]);
    assert_conflict(setup_token_response(admin, &owner).await, MASKED_CONFLICT);
    delete_masked_fixture(test, created).await;

    // An ordinary create has finished validation when setup publishes pending.
    let before = registry
        .query::<Vec<Id>>(RegistryQuery::new(ObjectType::MaskedEmail))
        .await
        .unwrap();
    let parked = HookParked::start(id, set_masked_registry_commit_pause, {
        let (admin, owner) = (admin.clone(), owner.clone());
        async move { create_disabled_mask(&admin, &owner).await }
    })
    .await;
    assert_eq!(setup_token_response(admin, &owner).await.status, 200);
    let pending = test.server.za_vault_record(id).await.unwrap().unwrap();
    assert_eq!(pending.record.state, VaultState::PendingSetup);
    let refused = parked.finish().await;
    assert_eq!(refused.name_at(0), "x:MaskedEmail/set");
    assert_eq!(refused.call_id_at(0), "0");
    assert_eq!(refused.not_created(0)["type"], "forbidden");
    assert!(mask_ids(test, id).await.is_empty());
    assert_eq!(
        registry
            .query::<Vec<Id>>(RegistryQuery::new(ObjectType::MaskedEmail))
            .await
            .unwrap(),
        before
    );
    assert_eq!(
        test.server.za_vault_record(id).await.unwrap().unwrap().cas,
        pending.cas
    );
    assert_eq!(
        create_disabled_mask(admin, &owner).await.not_created(0)["type"],
        "forbidden"
    );
    admin.destroy_account(owner).await;
}

pub(super) async fn setup_account_revision_commit_orders(test: &TestServer) {
    let admin = test.account("admin@example.com");
    let owner = passwordless(admin, "upgrade-passkey-transaction-owner@example.com").await;
    let id = owner.id().document_id();
    let registry = test.server.registry();
    let registry_id = ObjectId::new(ObjectType::Account, owner.id());
    let ordinary_account = registry.get(registry_id).await.unwrap().unwrap();

    // The marker write is paused after the last emptiness scan. A normal
    // admin description edit advances the same Account revision used by passkeys.
    let parked = HookParked::start(id, set_setup_token_marker_pause, {
        let (admin, owner) = (admin.clone(), owner.clone());
        async move { setup_token_response(&admin, &owner).await }
    })
    .await;
    assert_eq!(
        test.server
            .za_vault_record(id)
            .await
            .unwrap()
            .unwrap()
            .record
            .state,
        VaultState::PendingSetup
    );
    admin
        .registry_update_object(
            ObjectType::Account,
            owner.id(),
            json!({
                "description": "Upgrade account edit won",
            }),
        )
        .await;
    assert_conflict(
        parked.finish().await,
        "registry write failed, re-issue the token",
    );
    assert!(test.server.za_vault_record(id).await.unwrap().is_none());
    assert_eq!(setup_token_response(admin, &owner).await.status, 200);
    let revised = registry
        .object::<RegistryAccount>(owner.id())
        .await
        .unwrap()
        .unwrap()
        .into_user()
        .unwrap();
    assert_eq!(
        revised.description.as_deref(),
        Some("Upgrade account edit won")
    );
    assert!(revised.password_credential().unwrap().secret == ZA_MARKER);

    // A stale but harmless Account edit has the inverse ordering. The
    // revision assertion must preserve the marker and the winning description.
    let mut changed = ordinary_account.clone();
    let ObjectInner::Account(account) = &mut changed.inner else {
        unreachable!()
    };
    let RegistryAccount::User(user) = account.as_mut() else {
        unreachable!()
    };
    user.description = Some("Stale account edit".to_owned());
    let current = registry.get(registry_id).await.unwrap().unwrap();
    assert!(
        registry
            .write(RegistryWrite::update(
                owner.id(),
                &changed,
                &ordinary_account
            ))
            .await
            .unwrap_err()
            .is_assertion_failure()
    );
    assert_eq!(
        registry.get(registry_id).await.unwrap().unwrap().revision,
        current.revision
    );
    admin.destroy_account(owner).await;
}

pub(super) async fn passkey_registration_and_setup_commit_orders(test: &TestServer) {
    let admin = test.account("admin@example.com");
    let owner = admin
        .create_user_account(
            "upgrade-passkey-commit-owner@example.com",
            STRONG,
            "Passkey commits first",
            &[],
            user_permissions(),
        )
        .await;
    let registration = park_public_only_registration(test, admin, &owner).await;
    let account_id = owner.id().document_id();
    // The ordinary registration has been admitted. Pause setup after its final
    // emptiness scan, then allow the registration's Account write to win.
    let setup = HookParked::start(account_id, set_setup_token_marker_pause, {
        let (admin, owner) = (admin.clone(), owner.clone());
        async move { setup_token_response(&admin, &owner).await }
    })
    .await;
    let credential = registration.finish().await.created_id(0);
    assert_conflict(setup.finish().await, CREDENTIALS_CONFLICT);
    assert!(
        test.server
            .za_vault_record(account_id)
            .await
            .unwrap()
            .is_none()
    );
    let row = account_row(test, &owner).await;
    assert!(row.password_credential().is_none());
    assert_eq!(
        row.passkeys()
            .map(|row| row.credential_id)
            .collect::<Vec<_>>(),
        [credential]
    );
    assert_conflict(
        setup_token_response(admin, &owner).await,
        CREDENTIALS_CONFLICT,
    );
    destroy(admin, &owner, credential).await;
    assert_eq!(setup_token_response(admin, &owner).await.status, 200);
    admin.destroy_account(owner).await;

    let owner = admin
        .create_user_account(
            "upgrade-passkey-marker-wins-owner@example.com",
            STRONG,
            "Setup marker commits first",
            &[],
            user_permissions(),
        )
        .await;
    let registration = park_public_only_registration(test, admin, &owner).await;
    let account_id = owner.id().document_id();
    assert_eq!(setup_token_response(admin, &owner).await.status, 200);
    let winner = test
        .server
        .za_vault_record(account_id)
        .await
        .unwrap()
        .unwrap();
    let registry = test.server.registry();
    let registry_id = ObjectId::new(ObjectType::Account, owner.id());
    let revision = registry.get(registry_id).await.unwrap().unwrap().revision;
    let refused = registration.finish().await;
    assert_eq!(refused.name_at(0), "x:Passkey/set");
    assert_eq!(refused.call_id_at(0), "0");
    assert_eq!(refused.not_created(0)["type"], "forbidden");
    assert!(refused.method_response()["created"].is_null());
    let row = account_row(test, &owner).await;
    assert!(row.password_credential().unwrap().secret == ZA_MARKER);
    assert_eq!(row.passkeys().count(), 0);
    assert_eq!(
        test.server
            .za_vault_record(account_id)
            .await
            .unwrap()
            .unwrap()
            .cas,
        winner.cas
    );
    assert_eq!(
        registry.get(registry_id).await.unwrap().unwrap().revision,
        revision
    );
    admin.destroy_account(owner).await;
}

async fn park_public_only_registration(
    test: &TestServer,
    admin: &Account,
    owner: &Account,
) -> HookParked<JmapResponse> {
    // The setup fixture retains the authorized owner's public attestation only.
    // The generator's signing material is discarded before either writer runs.
    let registration = public_only_registration(owner).await;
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
    assert!(
        test.server
            .za_vault_record(owner.id().document_id())
            .await
            .unwrap()
            .is_none()
    );
    HookParked::start(owner.id().document_id(), set_passkey_registration_pause, {
        let (admin, owner) = (admin.clone(), owner.clone());
        async move { submit_registration(&admin, &owner, registration).await }
    })
    .await
}

async fn account_row(test: &TestServer, owner: &Account) -> registry::schema::structs::UserAccount {
    test.server
        .registry()
        .object::<RegistryAccount>(owner.id())
        .await
        .unwrap()
        .unwrap()
        .into_user()
        .unwrap()
}

async fn create_disabled_mask(admin: &Account, owner: &Account) -> JmapResponse {
    admin.jmap_method_call("x:MaskedEmail/set", json!({
        "accountId": owner.id(), "create": {"i0": {"enable": false, "description": "Disabled transaction fixture"}},
    })).await
}

async fn passwordless(admin: &Account, name: &'static str) -> Account {
    admin
        .create_passwordless_user_account(
            name,
            STRONG,
            "Setup transaction fixture",
            &[],
            user_permissions(),
        )
        .await
}

async fn mask_ids(test: &TestServer, owner: u32) -> Vec<Id> {
    test.server
        .registry()
        .query(RegistryQuery::new(ObjectType::MaskedEmail).with_account(owner))
        .await
        .unwrap()
}

pub(super) async fn stale_account_read_preserves_winning_issuance(test: &TestServer) {
    let admin = test.account("admin@example.com");
    let owner = passwordless(
        admin,
        "upgrade-passkey-competing-issuance-owner@example.com",
    )
    .await;
    let id = owner.id().document_id();
    let registry = test.server.registry();
    let registry_id = ObjectId::new(ObjectType::Account, owner.id());
    let stale = HookParked::start(id, set_setup_token_account_pause, {
        let (admin, owner) = (admin.clone(), owner.clone());
        async move { setup_token_response(&admin, &owner).await }
    })
    .await;
    assert_eq!(setup_token_response(admin, &owner).await.status, 200);
    let winner = test.server.za_vault_record(id).await.unwrap().unwrap();
    assert_eq!(winner.record.state, VaultState::PendingSetup);
    let account = registry.get(registry_id).await.unwrap().unwrap();
    let marker = RegistryAccount::from(account.clone()).into_user().unwrap();
    assert!(marker.password_credential().unwrap().secret == ZA_MARKER);
    let response = stale.finish().await;
    assert_eq!(
        test.server.za_vault_record(id).await.unwrap().unwrap().cas,
        winner.cas
    );
    assert_eq!(
        registry.get(registry_id).await.unwrap().unwrap().revision,
        account.revision
    );
    assert_conflict(response, "conflict");
    admin.destroy_account(owner).await;
}

/// Issuer A has written its pending record and is parked before its marker
/// write. Issuer B withdraws that record because a password appeared, and A
/// then answers the same blocker; a pure rotation still answers "conflict".
pub(super) async fn withdrawn_issuance_answers_blocker(test: &TestServer) {
    let admin = test.account("admin@example.com");
    let owner = passwordless(
        admin,
        "upgrade-passkey-withdrawn-issuance-owner@example.com",
    )
    .await;
    let id = owner.id().document_id();
    let first = HookParked::start(id, set_setup_token_marker_pause, {
        let (admin, owner) = (admin.clone(), owner.clone());
        async move { setup_token_response(&admin, &owner).await }
    })
    .await;
    assert_eq!(
        test.server
            .za_vault_record(id)
            .await
            .unwrap()
            .unwrap()
            .record
            .state,
        VaultState::PendingSetup
    );
    // Instrumented fixture setup: a password credential appears on the
    // Account while A's markerless record is pending.
    edit_account_fixture(test, &owner, |account| {
        let credential_id = Id::new(account.next_credential_id());
        account
            .credentials
            .push(Credential::Password(PasswordCredential {
                credential_id,
                secret: "$fixture$not-a-password-hash".to_owned(),
                ..Default::default()
            }));
    })
    .await;
    assert_conflict(
        setup_token_response(admin, &owner).await,
        CREDENTIALS_CONFLICT,
    );
    assert!(test.server.za_vault_record(id).await.unwrap().is_none());
    assert_conflict(first.finish().await, CREDENTIALS_CONFLICT);
    assert!(test.server.za_vault_record(id).await.unwrap().is_none());
    let row = account_row(test, &owner).await;
    assert!(row.password_credential().unwrap().secret != ZA_MARKER);
    assert_eq!(row.credentials.len(), 1);
    admin.destroy_account(owner).await;

    let owner = passwordless(admin, "upgrade-passkey-rotated-issuance-owner@example.com").await;
    let id = owner.id().document_id();
    let first = HookParked::start(id, set_setup_token_marker_pause, {
        let (admin, owner) = (admin.clone(), owner.clone());
        async move { setup_token_response(&admin, &owner).await }
    })
    .await;
    assert_eq!(setup_token_response(admin, &owner).await.status, 200);
    let winner = test.server.za_vault_record(id).await.unwrap().unwrap();
    assert_conflict(first.finish().await, "conflict");
    assert_eq!(
        test.server.za_vault_record(id).await.unwrap().unwrap().cas,
        winner.cas
    );
    assert!(
        account_row(test, &owner)
            .await
            .password_credential()
            .unwrap()
            .secret
            == ZA_MARKER
    );
    admin.destroy_account(owner).await;
}

pub(super) async fn markerless_pending_with_password_is_withdrawn(test: &TestServer) {
    let admin = test.account("admin@example.com");
    let owner = admin
        .create_user_account(
            "upgrade-passkey-password-blocker-owner@example.com",
            STRONG,
            "Password blocks markerless setup",
            &[],
            user_permissions(),
        )
        .await;
    let id = owner.id().document_id();
    let registry = test.server.registry();
    let registry_id = ObjectId::new(ObjectType::Account, owner.id());
    let revision = registry.get(registry_id).await.unwrap().unwrap().revision;
    let issued = VaultRecord::pending(vec![0; 32], now() as i64 + 600);
    test.server.za_vault_write(id, &issued, None).await.unwrap();

    assert_conflict(
        setup_token_response(admin, &owner).await,
        CREDENTIALS_CONFLICT,
    );
    assert!(test.server.za_vault_record(id).await.unwrap().is_none());
    assert_eq!(
        registry.get(registry_id).await.unwrap().unwrap().revision,
        revision
    );
    let control = owner
        .jmap_method_call("Core/echo", json!({"passwordAccountContinues": true}))
        .await;
    assert_eq!(control.name_at(0), "Core/echo");
    assert_eq!(
        control.method_response(),
        &json!({"passwordAccountContinues": true})
    );
    admin.destroy_account(owner).await;
}

pub(super) async fn withdrawal_reports_retry_after_account_churn(test: &TestServer) {
    let admin = test.account("admin@example.com");
    let owner = passwordless(admin, "upgrade-masked-withdrawal-owner@example.com").await;
    let id = owner.id().document_id();
    let masked_id = insert_masked_fixture(test, &owner, false, None).await;
    let issuance = VaultRecord::pending(vec![0; 32], now() as i64 + 600);
    test.server
        .za_vault_write(id, &issuance, None)
        .await
        .unwrap();
    let before = test.server.za_vault_record(id).await.unwrap().unwrap().cas;
    let mut pause = WithdrawalPause(Arc::new(Pause::new(id)));
    set_setup_token_withdraw_pause(Some(pause.0.clone()));
    let request = tokio::spawn({
        let (admin, owner) = (admin.clone(), owner.clone());
        async move { setup_token_response(&admin, &owner).await }
    });
    for revision in 1..=5 {
        tokio::time::timeout(Duration::from_secs(5), pause.0.arrived.notified())
            .await
            .expect("setup-token withdrawal did not reach the guarded write");
        admin
            .registry_update_object(
                ObjectType::Account,
                owner.id(),
                json!({
                    "description": format!("Upgrade withdrawal fixture {revision}"),
                }),
            )
            .await;
        if revision < 5 {
            let next = Arc::new(Pause::new(id));
            set_setup_token_withdraw_pause(Some(next.clone()));
            pause.0.release.notify_one();
            pause.0 = next;
        }
    }
    drop(pause);
    let response = request.await.unwrap();
    assert_eq!(response.status, 503);
    assert_eq!(
        response.body,
        json!({"error": "setup-token cleanup incomplete, retry"})
    );
    assert_eq!(
        test.server.za_vault_record(id).await.unwrap().unwrap().cas,
        before
    );
    assert_conflict(setup_token_response(admin, &owner).await, MASKED_CONFLICT);
    assert!(test.server.za_vault_record(id).await.unwrap().is_none());
    assert_eq!(mask_ids(test, id).await, vec![masked_id]);
    delete_masked_fixture(test, masked_id).await;
    admin.destroy_account(owner).await;
}

struct WithdrawalPause(Arc<Pause>);

impl Drop for WithdrawalPause {
    fn drop(&mut self) {
        set_setup_token_withdraw_pause(None);
        self.0.release.notify_one();
    }
}
