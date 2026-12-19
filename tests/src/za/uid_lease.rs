/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! Invitations spec 6.3 and 5.1: the UID creation lease in a key account's
//! PUT create, its archive-based uniqueness re-check, its fenced commit and
//! its expiry; a non-key account takes no lease.

use super::{
    STRONG,
    dav_seal::resource_id,
    fanout::{CONTENT_TYPE, KEY1_CAL, MKCALENDAR, NO_REPLY, Party, START_A, invite, uid_copies},
};
use crate::utils::{
    http::HttpRequest,
    server::TestServer,
    za::{HookParked, inbox_ids, new_inbox_items, plant_sealed_event, za_uid_leases, za_unlock},
};
use common::{
    auth::AccessToken,
    za::{lease::ZaUidLease, test_hooks},
};
use dav::common::create::za_test_conditional_event_create;
use groupware::calendar::seal::TokenPairs;
use hyper::{Method, StatusCode};
use std::{future::Future, time::Duration};

/// A PUT with its own client and a 5-second timeout; resolves to the status.
pub fn put(
    name: &str,
    secret: &str,
    path: String,
    body: String,
) -> impl Future<Output = u16> + Send + 'static + use<> {
    let request = HttpRequest::with_credentials(8899, name, secret);
    async move {
        request
            .send_full(
                Method::PUT,
                &path,
                Some(body.into_bytes()),
                Some("text/calendar; charset=utf-8"),
            )
            .await
            .status
            .as_u16()
    }
}

pub async fn test(test: &mut TestServer) {
    println!("Running zero-access creation lease tests...");
    let key1 = Party::new(test, "key1@example.com");
    let key2 = Party::new(test, "key2@example.com");
    let start2 = inbox_ids(test, key2.id).await;
    assert_eq!(
        za_uid_leases(test).await,
        0,
        "a lease outlived an earlier module"
    );

    // (a) Stale snapshot.
    let uid = "za-lease-stale";
    let parked = HookParked::start(
        key1.id,
        test_hooks::set_put_pause,
        put(
            key1.name,
            STRONG,
            format!("{KEY1_CAL}fo-stale.ics"),
            invite(uid, START_A, &[]),
        ),
    )
    .await;
    plant_sealed_event(
        test,
        key1.id,
        "default",
        "fo-stale-drained.ics",
        &invite(uid, START_A, &[]),
        STRONG,
        &TokenPairs::new(),
    )
    .await;
    assert_eq!(
        parked.finish().await,
        403,
        "the stale snapshot let a second copy in"
    );
    assert_eq!(uid_copies(test, key1.id, uid).await, 1);
    assert_eq!(
        za_uid_leases(test).await,
        0,
        "the refused PUT kept its lease"
    );

    // (b) Expiry: the held PUT's fan-out and commit are fenced out (spec
    // 5.4). Parked inside its fan-out to key2 past the 1-second lease, the
    // PUT finds its lease taken over: the item's batch loses the fence, so
    // key2 receives nothing from it, and the retake finds the planted copy
    // (403 no-uid-conflict at 1.0, ruling 50).
    let uid = "za-lease-expiry";
    test_hooks::set_lease_secs_override(Some(1));
    let parked = HookParked::start(
        key2.id,
        test_hooks::set_fan_out_pause,
        put(
            key1.name,
            STRONG,
            format!("{KEY1_CAL}fo-expiry.ics"),
            invite(uid, START_A, &["key2@example.com"]),
        ),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let lease = ZaUidLease::acquire(test.server.store(), key1.id, uid)
        .await
        .unwrap()
        .expect("an expired lease is taken over");
    plant_sealed_event(
        test,
        key1.id,
        "default",
        "fo-expiry-other.ics",
        &invite(uid, START_A, &[]),
        STRONG,
        &TokenPairs::new(),
    )
    .await;
    assert!(
        lease.release(test.server.store()).await,
        "the test's lease releases"
    );
    test_hooks::set_lease_secs_override(None);
    assert_eq!(parked.finish().await, 403, "an expired holder committed");
    assert_eq!(uid_copies(test, key1.id, uid).await, 1);
    assert_eq!(
        new_inbox_items(test, key2.id, &start2).await.len(),
        0,
        "the held PUT delivered after its lease was taken over (spec 5.4)"
    );

    // (b') Expiry with no copy: the test takes the expired lease over and
    // releases it without planting. The held PUT's fenced commit fails, its
    // retake finds no stored copy, and it answers 503; its item is fenced
    // out too.
    let uid = "za-lease-expiry-none";
    let before2 = inbox_ids(test, key2.id).await;
    test_hooks::set_lease_secs_override(Some(1));
    let parked = HookParked::start(
        key2.id,
        test_hooks::set_fan_out_pause,
        put(
            key1.name,
            STRONG,
            format!("{KEY1_CAL}fo-expiry-none.ics"),
            invite(uid, START_A, &["key2@example.com"]),
        ),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let lease = ZaUidLease::acquire(test.server.store(), key1.id, uid)
        .await
        .unwrap()
        .expect("an expired lease is taken over");
    assert!(
        lease.release(test.server.store()).await,
        "the test's lease releases"
    );
    test_hooks::set_lease_secs_override(None);
    assert_eq!(
        parked.finish().await,
        503,
        "a lost fence with no copy did not answer 503"
    );
    assert_eq!(uid_copies(test, key1.id, uid).await, 0);
    assert_eq!(
        new_inbox_items(test, key2.id, &before2).await.len(),
        0,
        "the held PUT delivered after its lease was taken over (spec 5.4)"
    );
    assert_eq!(za_uid_leases(test).await, 0, "the 503 left a lease behind");

    // (b'') Expiry at the commit (spec 6.3 step 3): a create with no
    // attendees runs no fan-out, so only the commit's fence can find the
    // takeover. Parked immediately before its commit past the 1-second
    // lease, the PUT loses its fenced commit; the retake finds the planted
    // copy (403 no-uid-conflict at 1.0, ruling 50).
    let uid = "za-lease-commit";
    test_hooks::set_lease_secs_override(Some(1));
    let parked = HookParked::start(
        key1.id,
        test_hooks::set_commit_pause,
        put(
            key1.name,
            STRONG,
            format!("{KEY1_CAL}fo-commit.ics"),
            invite(uid, START_A, &[]),
        ),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let lease = ZaUidLease::acquire(test.server.store(), key1.id, uid)
        .await
        .unwrap()
        .expect("an expired lease is taken over");
    plant_sealed_event(
        test,
        key1.id,
        "default",
        "fo-commit-other.ics",
        &invite(uid, START_A, &[]),
        STRONG,
        &TokenPairs::new(),
    )
    .await;
    assert!(
        lease.release(test.server.store()).await,
        "the test's lease releases"
    );
    test_hooks::set_lease_secs_override(None);
    assert_eq!(
        parked.finish().await,
        403,
        "the lost commit fence did not answer the UID conflict (403)"
    );
    assert_eq!(uid_copies(test, key1.id, uid).await, 1);
    assert_eq!(za_uid_leases(test).await, 0, "the 403 left a lease behind");

    // The same with no planted copy: the retake finds nothing (503).
    let uid = "za-lease-commit-none";
    test_hooks::set_lease_secs_override(Some(1));
    let parked = HookParked::start(
        key1.id,
        test_hooks::set_commit_pause,
        put(
            key1.name,
            STRONG,
            format!("{KEY1_CAL}fo-commit-none.ics"),
            invite(uid, START_A, &[]),
        ),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let lease = ZaUidLease::acquire(test.server.store(), key1.id, uid)
        .await
        .unwrap()
        .expect("an expired lease is taken over");
    assert!(
        lease.release(test.server.store()).await,
        "the test's lease releases"
    );
    test_hooks::set_lease_secs_override(None);
    assert_eq!(
        parked.finish().await,
        503,
        "the lost commit fence did not answer 503"
    );
    assert_eq!(uid_copies(test, key1.id, uid).await, 0);
    assert_eq!(za_uid_leases(test).await, 0, "the 503 left a lease behind");

    // (c) PUT versus PUT, one session holding the lease in its fan-out.
    let uid = "za-lease-race";
    let parked = HookParked::start(
        key2.id,
        test_hooks::set_fan_out_pause,
        put(
            key1.name,
            STRONG,
            format!("{KEY1_CAL}fo-race-a.ics"),
            invite(uid, START_A, &["key2@example.com"]),
        ),
    )
    .await;
    let second = tokio::spawn(put(
        key1.name,
        STRONG,
        format!("{KEY1_CAL}fo-race-b.ics"),
        invite(uid, START_A, &["key2@example.com"]),
    ));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(parked.finish().await, 201);
    assert_eq!(
        second.await.unwrap(),
        403,
        "two creators of one UID both created"
    );
    assert_eq!(uid_copies(test, key1.id, uid).await, 1);

    // The busy lease: held for the whole retry window, the PUT answers 503.
    let uid = "za-lease-busy";
    let busy = format!("{KEY1_CAL}fo-busy.ics");
    let lease = ZaUidLease::acquire(test.server.store(), key1.id, uid)
        .await
        .unwrap()
        .expect("a free lease");
    assert_eq!(
        put(key1.name, STRONG, busy.clone(), invite(uid, START_A, &[])).await,
        503
    );
    assert!(lease.release(test.server.store()).await);
    assert_eq!(
        za_uid_leases(test).await,
        0,
        "the busy PUT left a lease behind"
    );
    assert_eq!(
        put(key1.name, STRONG, busy, invite(uid, START_A, &[])).await,
        201
    );

    // (d) A non-key account takes no lease.
    let plain = test.account("plain@example.com").clone();
    let plain_id = plain.id().document_id();
    let plain_cal = "/dav/cal/plain%40example.com/fo-lease/";
    let plain_client = crate::utils::webdav::DummyWebDavClient::new(
        plain_id,
        plain.name(),
        plain.secret(),
        plain.name(),
    );
    plain_client
        .request("MKCALENDAR", plain_cal, MKCALENDAR)
        .await
        .with_status(hyper::StatusCode::CREATED);
    let uid = "za-lease-plain";
    let lease = ZaUidLease::acquire(test.server.store(), plain_id, uid)
        .await
        .unwrap()
        .expect("a free lease");
    let plain_event = invite(uid, START_A, &[]).replace("key1@example.com", "plain@example.com");
    assert_eq!(
        put(
            plain.name(),
            plain.secret(),
            format!("{plain_cal}fo-plain.ics"),
            plain_event
        )
        .await,
        201,
        "the plain PUT waited on a lease"
    );
    assert!(
        lease.release(test.server.store()).await,
        "the plain PUT left the lease as it found it"
    );
    // The plain account's event is indexed by the background task: wait for
    // it before deleting the calendar, or the index keys outlive the delete.
    test.wait_for_tasks().await;
    plain_client
        .request("DELETE", plain_cal, "")
        .await
        .with_status(hyper::StatusCode::NO_CONTENT);

    // (e) Cross-calendar UID (spec 6.3 step 6): the UID of key1's `fo-busy`
    // (default calendar) into a second calendar of key1 creates its copy, as
    // upstream allows. Unlike the cases above this expects a 201: it pins the
    // per-calendar filter in `za_assert_is_unique_uid`, since dropping that
    // filter would turn this 201 into a 403 (412 before 1.0, ruling 50).
    let second_cal = "/dav/cal/key1%40example.com/fo-lease-second/";
    key1.client
        .request("MKCALENDAR", second_cal, MKCALENDAR)
        .await
        .with_status(hyper::StatusCode::CREATED);
    let before1 = inbox_ids(test, key1.id).await;
    let before2 = inbox_ids(test, key2.id).await;
    assert_eq!(
        put(
            key1.name,
            STRONG,
            format!("{second_cal}fo-second.ics"),
            invite("za-lease-busy", START_A, &["key2@example.com"]),
        )
        .await,
        201,
        "the per-calendar UID rule refused another calendar"
    );
    assert_eq!(uid_copies(test, key1.id, "za-lease-busy").await, 2);
    assert_eq!(new_inbox_items(test, key2.id, &before2).await.len(), 1);
    assert!(new_inbox_items(test, key1.id, &before1).await.is_empty());
    assert_eq!(za_uid_leases(test).await, 0);
    key1.client
        .request_with_headers("DELETE", second_cal, [NO_REPLY], "")
        .await
        .with_status(hyper::StatusCode::NO_CONTENT);

    // (f) A protected DAV create reserves its UID and path before fan-out.
    // A second create of another UID at that path gets a temporary failure.
    let name = "fo-path.ics";
    let path = format!("{KEY1_CAL}{name}");
    let other_path = format!("{KEY1_CAL}fo-other-path.ics");
    let uid = "za-lease-path";
    let other_uid = "za-lease-other-path";
    let other_event = invite(other_uid, START_A, &[]);
    let create_only = [CONTENT_TYPE, ("if-none-match", "*")];
    let parked = HookParked::start(
        key2.id,
        test_hooks::set_fan_out_pause,
        put(
            key1.name,
            STRONG,
            path.clone(),
            invite(uid, START_A, &["key2@example.com"]),
        ),
    )
    .await;
    assert_eq!(
        za_uid_leases(test).await,
        2,
        "the create should hold its UID lease and DAV path reservation during fan-out"
    );
    let contested = put(key1.name, STRONG, path.clone(), other_event.clone()).await;
    let original_status = parked.finish().await;
    assert_eq!(
        contested,
        StatusCode::SERVICE_UNAVAILABLE.as_u16(),
        "a competing create acquired the held path"
    );
    assert_eq!(original_status, StatusCode::CREATED.as_u16());
    assert_eq!(za_uid_leases(test).await, 0, "a create left a reservation");

    let original = key1
        .client
        .request("GET", &path, "")
        .await
        .with_status(StatusCode::OK);
    assert!(
        original
            .body
            .as_ref()
            .unwrap()
            .contains(&format!("UID:{uid}"))
    );
    let calendar_id = resource_id(test, key1.id, "default").await;
    let owner = AccessToken::new_maybe_invalid(test.server.access_token(key1.id).await.unwrap())
        .with_session_keys(za_unlock(test, key1.id, STRONG).await);
    assert_eq!(
        za_test_conditional_event_create(&test.server, &owner, calendar_id, name).await,
        Err(StatusCode::PRECONDITION_FAILED),
        "the protected create admission accepted an occupied path"
    );
    assert_eq!(
        za_uid_leases(test).await,
        0,
        "conditional admission left a path reservation"
    );

    key1.client
        .request_with_headers("PUT", &path, create_only, other_event.clone())
        .await
        .with_status(StatusCode::PRECONDITION_FAILED);
    let saved = key1
        .client
        .request("GET", &path, "")
        .await
        .with_status(StatusCode::OK);
    assert_eq!(saved.etag(), original.etag());
    assert_eq!(saved.body.unwrap(), original.body.unwrap());
    assert_eq!(uid_copies(test, key1.id, uid).await, 1);
    assert_eq!(uid_copies(test, key1.id, other_uid).await, 0);

    key1.client
        .request_with_headers("PUT", &other_path, create_only, other_event)
        .await
        .with_status(StatusCode::CREATED);
    let other = key1
        .client
        .request("GET", &other_path, "")
        .await
        .with_status(StatusCode::OK)
        .body
        .unwrap();
    assert!(other.contains(&format!("UID:{other_uid}")));
    assert_eq!(uid_copies(test, key1.id, other_uid).await, 1);
    assert_eq!(
        za_uid_leases(test).await,
        0,
        "the distinct conditional create left a reservation"
    );

    // Cleanup.
    for name in [
        "fo-stale-drained",
        "fo-expiry-other",
        "fo-commit-other",
        "fo-race-a",
        "fo-busy",
        "fo-path",
        "fo-other-path",
    ] {
        key1.client
            .request_with_headers("DELETE", &format!("{KEY1_CAL}{name}.ics"), [NO_REPLY], "")
            .await
            .with_status(hyper::StatusCode::NO_CONTENT);
    }
    key2.delete_items_since(test, &start2).await;
    assert_eq!(za_uid_leases(test).await, 0, "every lease was released");
}
