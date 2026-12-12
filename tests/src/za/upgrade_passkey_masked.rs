/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use crate::{
    utils::{
        account::Account,
        server::TestServer,
        za::{VaultReply, index_search_documents, internal_search, za_post, za_post_as},
    },
    za::STRONG,
};
use common::network::masked::MaskedAddress;
use nlp::language::Language;
use registry::{
    schema::{
        prelude::{Object, ObjectInner, ObjectType},
        structs::{Account as RegistryAccount, MaskedEmail, UserAccount},
    },
    types::{datetime::UTCDateTime, id::ObjectId},
};
use serde_json::json;
use store::{
    registry::write::{RegistryWrite, RegistryWriteResult},
    search::{CalendarSearchField, IndexDocument},
    write::{BatchBuilder, SearchIndex, SearchIndexClass, ValueClass, now},
};
use types::id::Id;

mod masked;
mod passkey;
mod passkey_state;
mod transactions;

pub(super) const CREDENTIALS_CONFLICT: &str = "account already has credentials";
pub(super) const MASKED_CONFLICT: &str = "account already holds masked addresses";

pub(super) async fn upgrade_passkey_and_masked_setup(test: &TestServer) {
    masked::masked_catch_all_preserves_direct_address_precedence(test).await;
    masked_addresses_block_setup(test).await;
    passkey::ordinary_passkey_registration_and_revocation(test).await;
    passkey::registration_options_secret_tracing_by_account_kind(test).await;
    passkey::protected_registration_refused(test).await;
    passkey_state::existing_passkey_record_policy(test).await;
    passkey_state::login_recheck_refuses_account_protected_mid_login(test).await;
    transactions::masked_writer_and_setup_commit_orders(test).await;
    transactions::setup_account_revision_commit_orders(test).await;
    transactions::passkey_registration_and_setup_commit_orders(test).await;
    transactions::stale_account_read_preserves_winning_issuance(test).await;
    transactions::withdrawn_issuance_answers_blocker(test).await;
    transactions::markerless_pending_with_password_is_withdrawn(test).await;
    transactions::withdrawal_reports_retry_after_account_churn(test).await;
    masked::impersonated_writes_use_stored_owner(test).await;
    masked::ordinary_masked_delivery_and_scheduling(test).await;
    masked::protected_owner_masked_address_is_withheld(test).await;
}

async fn masked_addresses_block_setup(test: &TestServer) {
    let admin = test.account("admin@example.com");
    let owner = admin
        .create_passwordless_user_account(
            "upgrade-masked-setup-owner@example.com",
            STRONG,
            "Upgrade masked setup",
            &[],
            vec![],
        )
        .await;
    let account_id = owner.id().document_id();
    let disabled = insert_masked_fixture(test, &owner, false, None).await;
    assert_conflict(setup_token_response(admin, &owner).await, MASKED_CONFLICT);
    assert!(
        test.server
            .za_vault_record(account_id)
            .await
            .unwrap()
            .is_none()
    );
    delete_masked_fixture(test, disabled).await;

    let expired = UTCDateTime::from_timestamp(now() as i64 - 60);
    let masked_id = insert_masked_fixture(test, &owner, true, Some(expired)).await;
    assert_conflict(setup_token_response(admin, &owner).await, MASKED_CONFLICT);
    assert!(
        test.server
            .za_vault_record(account_id)
            .await
            .unwrap()
            .is_none()
    );
    delete_masked_fixture(test, masked_id).await;

    // Issue a token while the account is empty, then test authoritative reads
    // using synthetic legacy rows. Neither refusal may rotate the pending token.
    let issued = setup_token_response(admin, &owner).await;
    assert_eq!(
        issued.status, 200,
        "removing the last masked row must unblock setup"
    );
    let setup = json!({
        "username": owner.name(), "token": issued.body["token"], "password": STRONG,
    });
    let before = test
        .server
        .za_vault_record(account_id)
        .await
        .unwrap()
        .unwrap();
    for (enable, expires) in [(false, None), (true, Some(expired))] {
        let masked_id = insert_masked_fixture(test, &owner, enable, expires).await;
        assert_conflict(setup_token_response(admin, &owner).await, MASKED_CONFLICT);
        assert_conflict(za_post("setup", &setup).await, MASKED_CONFLICT);
        let after = test
            .server
            .za_vault_record(account_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.record.revision, before.record.revision);
        assert!(after.record.setup_token_hash == before.record.setup_token_hash);
        delete_masked_fixture(test, masked_id).await;
    }

    assert_eq!(
        za_post("setup", &setup).await.status,
        200,
        "the original token must still work"
    );
    admin.destroy_account(owner).await;
}

async fn plant_orphaned_calendar_terms(test: &TestServer, account_id: u32) {
    let mut document = IndexDocument::new(SearchIndex::Calendar)
        .with_account_id(account_id)
        .with_document_id(0);
    document.index_text(
        CalendarSearchField::Title,
        "upgrade fixture",
        Language::English,
    );
    index_search_documents(test, SearchIndex::Calendar, account_id, vec![document]).await;
    let mut batch = BatchBuilder::new();
    batch.clear(ValueClass::SearchIndex(SearchIndexClass::Document {
        index: SearchIndex::Calendar,
        account_id,
        document_id: 0,
    }));
    internal_search(test).write_batch(&mut batch).await.unwrap();
    assert!(
        test.server
            .za_has_calendar_search_terms(account_id)
            .await
            .unwrap()
    );
}

pub(super) async fn insert_masked_fixture(
    test: &TestServer,
    owner: &Account,
    enable: bool,
    expires_at: Option<UTCDateTime>,
) -> Id {
    // v1.2.3's `MaskedAddress::is_deliverable` matches the presented local
    // part against the stored address, so the record carries the address
    // upstream's creation would generate for its id (`masked_address`).
    let id = test.server.registry().assign_id();
    let object = Object::from(MaskedEmail {
        enable,
        account_id: owner.id(),
        email: MaskedAddress::generate(id, None, "upgrade", "example.com"),
        created_at: UTCDateTime::now(),
        expires_at,
        ..Default::default()
    });
    let outcome = test
        .server
        .registry()
        .write(RegistryWrite::insert_with_id(Id::new(id), &object))
        .await
        .unwrap();
    let RegistryWriteResult::Success(inserted) = outcome else {
        panic!("masked fixture insert failed: {outcome:?}");
    };
    assert_eq!(inserted, Id::new(id));
    inserted
}

pub(super) async fn delete_masked_fixture(test: &TestServer, id: Id) {
    assert_eq!(
        test.server
            .registry()
            .write(RegistryWrite::Delete {
                object_id: ObjectId::new(ObjectType::MaskedEmail, id),
                object: None,
                allowed_orphan_types: &[],
            })
            .await
            .unwrap(),
        RegistryWriteResult::Success(id),
    );
}

/// Instrumented fixture setup: edits the stored Account row directly, without
/// the registry's JMAP validation or policy. Used only to plant state the
/// public paths refuse to create: a passkey row on an account (the public
/// paths refuse an admin insertion and a registration on a protected
/// account) and the removal of passkey rows.
pub(super) async fn edit_account_fixture(
    test: &TestServer,
    owner: &Account,
    edit: impl FnOnce(&mut UserAccount),
) {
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
    edit(account);
    assert_eq!(
        registry
            .write(RegistryWrite::update(owner.id(), &object, &old))
            .await
            .unwrap(),
        RegistryWriteResult::Success(owner.id())
    );
}

pub(super) async fn setup_token_response(admin: &Account, owner: &Account) -> VaultReply {
    za_post_as(admin, "setup-token", &json!({"account": owner.name()})).await
}

pub(super) fn assert_conflict(response: VaultReply, reason: &str) {
    assert_eq!(response.status, 409, "setup should refuse: {reason}");
    assert_eq!(response.body, json!({"error": reason}));
}
