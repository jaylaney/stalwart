/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! Both commit orders of each working-hours writer against setup-token
//! issuance. An ordinary write parked before its fenced commit loses to the
//! pending state and answers the policy refusal, leaving no row; an ordinary
//! write that commits first makes issuance's recheck answer 409 and roll the
//! pending state back.

use super::{
    ADMIN, HOURS_CONFLICT, assert_conflict, assert_refused, assert_updated, passwordless,
    private_hours, set_hours, setup_token_response, stored_hours,
    writes::{Ns, VAVAILABILITY, inbox, set_body},
};
use crate::utils::{
    account::Account, server::TestServer, webdav::DummyWebDavClient, za::HookParked,
};
use common::za::test_hooks::{set_setup_token_pause, set_working_hours_commit_pause};
use hyper::StatusCode;
use registry::schema::structs::WorkingHours;
use vault::record::VaultState;

async fn assert_pending_unchanged(test: &TestServer, account_id: u32, cas: u64) {
    let record = test
        .server
        .za_vault_record(account_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.record.state, VaultState::PendingSetup);
    assert_eq!(record.cas, cas);
}

pub(super) async fn jmap_writer_and_setup_commit_orders(test: &TestServer) {
    println!("jmap_writer_and_setup_commit_orders");
    let admin = test.account(ADMIN);

    // The ordinary write commits first: issuance's recheck answers 409 and
    // removes its pending state.
    let owner = passwordless(admin, "wh-race-jmap-first@example.com").await;
    let id = owner.id().document_id();
    let parked = HookParked::start(id, set_setup_token_pause, {
        let (admin, owner) = (admin.clone(), owner.clone());
        async move { setup_token_response(&admin, &owner).await }
    })
    .await;
    assert_updated(&set_hours(admin, owner.id(), &private_hours()).await);
    assert_conflict(parked.finish().await, HOURS_CONFLICT);
    assert!(test.server.za_vault_record(id).await.unwrap().is_none());
    assert_eq!(stored_hours(test, id).await, Some(private_hours()));
    admin.destroy_account(owner).await;

    // Pending state publishes while the ordinary write is parked before its
    // commit: the write answers forbidden and stores nothing.
    let owner = passwordless(admin, "wh-race-jmap-pending@example.com").await;
    let id = owner.id().document_id();
    let parked = HookParked::start(id, set_working_hours_commit_pause, {
        let (admin, owner) = (admin.clone(), owner.clone());
        async move { set_hours(&admin, owner.id(), &private_hours()).await }
    })
    .await;
    assert_eq!(setup_token_response(admin, &owner).await.status, 200);
    let cas = test.server.za_vault_record(id).await.unwrap().unwrap().cas;
    assert_refused(&parked.finish().await, "0");
    assert!(stored_hours(test, id).await.is_none());
    assert_pending_unchanged(test, id, cas).await;
    admin.destroy_account(owner).await;

    // The same over an existing default record (the update arm): the stored
    // record is left as it was.
    let owner = passwordless(admin, "wh-race-jmap-update@example.com").await;
    let id = owner.id().document_id();
    assert_updated(&set_hours(admin, owner.id(), &private_hours()).await);
    assert_updated(&set_hours(admin, owner.id(), &WorkingHours::default()).await);
    let parked = HookParked::start(id, set_working_hours_commit_pause, {
        let (admin, owner) = (admin.clone(), owner.clone());
        async move { set_hours(&admin, owner.id(), &private_hours()).await }
    })
    .await;
    assert_eq!(setup_token_response(admin, &owner).await.status, 200);
    let cas = test.server.za_vault_record(id).await.unwrap().unwrap().cas;
    assert_refused(&parked.finish().await, "0");
    assert_eq!(stored_hours(test, id).await, Some(WorkingHours::default()));
    assert_pending_unchanged(test, id, cas).await;
    admin.destroy_account(owner).await;
}

/// A DAV client for `account` through a master-user login (`account%admin`
/// with the administrator's password): the account itself holds no
/// credential, as issuance requires.
fn master_client(account: &Account, login: &'static str, admin: &Account) -> DummyWebDavClient {
    DummyWebDavClient::new(
        account.id().document_id(),
        login,
        admin.secret(),
        account.name(),
    )
}

pub(super) async fn dav_writer_and_setup_commit_orders(test: &TestServer) {
    println!("dav_writer_and_setup_commit_orders");
    let admin = test.account(ADMIN);

    // The ordinary write commits first.
    let owner = passwordless(admin, "wh-race-dav-first@example.com").await;
    let id = owner.id().document_id();
    let client = master_client(
        &owner,
        "wh-race-dav-first@example.com%admin@example.com",
        admin,
    );
    let parked = HookParked::start(id, set_setup_token_pause, {
        let (admin, owner) = (admin.clone(), owner.clone());
        async move { setup_token_response(&admin, &owner).await }
    })
    .await;
    let response = client
        .request(
            "PROPPATCH",
            &inbox(&owner),
            &set_body(Ns::CalDav, VAVAILABILITY),
        )
        .await;
    assert_eq!(
        response.status,
        StatusCode::MULTI_STATUS,
        "{:?}",
        response.body
    );
    assert_conflict(parked.finish().await, HOURS_CONFLICT);
    assert!(test.server.za_vault_record(id).await.unwrap().is_none());
    let stored = stored_hours(test, id).await.unwrap();
    assert!(stored.enable);
    assert_eq!(stored.slots, private_hours().slots);
    admin.destroy_account(owner).await;

    // Pending state publishes while the ordinary write is parked: 403 and
    // nothing stored, in each namespace.
    for (ns, name, login) in [
        (
            Ns::CalDav,
            "wh-race-dav-pending@example.com",
            "wh-race-dav-pending@example.com%admin@example.com",
        ),
        (
            Ns::CalendarServer,
            "wh-race-dav-pending-cs@example.com",
            "wh-race-dav-pending-cs@example.com%admin@example.com",
        ),
    ] {
        let owner = passwordless(admin, name).await;
        let id = owner.id().document_id();
        let client = master_client(&owner, login, admin);
        let path = inbox(&owner);
        let parked = HookParked::start(id, set_working_hours_commit_pause, async move {
            client
                .request("PROPPATCH", &path, &set_body(ns, VAVAILABILITY))
                .await
                .status
        })
        .await;
        assert_eq!(setup_token_response(admin, &owner).await.status, 200);
        let cas = test.server.za_vault_record(id).await.unwrap().unwrap().cas;
        assert_eq!(parked.finish().await, StatusCode::FORBIDDEN);
        assert!(stored_hours(test, id).await.is_none());
        assert_pending_unchanged(test, id, cas).await;
        admin.destroy_account(owner).await;
    }
}
