/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! Design "Calendars, availability and side effects": a protected account's
//! working hours are deferred. `x:CalendarSettings/set` answers `forbidden`
//! and the DAV `calendar-availability` PROPPATCH answers 403, a no-op
//! included; malformed and mixed requests, and a schedule upstream's
//! validation rejects, keep upstream's answers.

use super::{
    ADMIN, assert_refused, assert_updated, hours_value, passwordless, plant_hours, private_hours,
    remove_hours_fixture, set_hours, set_settings, setup_token_response, singleton, stored_hours,
};
use crate::{
    utils::{account::Account, jmap::JmapResponse, server::TestServer, webdav::DummyWebDavClient},
    za::{STRONG, user_permissions},
};
use hyper::StatusCode;
use registry::{
    schema::{
        enums::Weekday,
        structs::{WorkingHours, WorkingHoursSlot},
    },
    types::{list::List, localtime::LocalTime, map::Map},
};
use serde_json::json;

/// Weekdays 08:15 to 16:45, floating time.
pub(super) const VAVAILABILITY: &str = "BEGIN:VCALENDAR\r\n\
VERSION:2.0\r\n\
PRODID:-//wh//EN\r\n\
BEGIN:VAVAILABILITY\r\n\
UID:wh-availability\r\n\
DTSTAMP:20240101T000000Z\r\n\
BUSYTYPE:BUSY-UNAVAILABLE\r\n\
BEGIN:AVAILABLE\r\n\
UID:wh-availability-0\r\n\
DTSTAMP:20240101T000000Z\r\n\
DTSTART:20240101T081500\r\n\
DTEND:20240101T164500\r\n\
RRULE:FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR\r\n\
END:AVAILABLE\r\n\
END:VAVAILABILITY\r\n\
END:VCALENDAR\r\n";

/// Every day, all day: upstream maps it to "disable", a no-op on an account
/// that holds no hours.
const WHOLE_WEEK: &str = "BEGIN:VCALENDAR\r\n\
VERSION:2.0\r\n\
PRODID:-//wh//EN\r\n\
BEGIN:VAVAILABILITY\r\n\
UID:wh-availability\r\n\
DTSTAMP:20240101T000000Z\r\n\
BUSYTYPE:BUSY-UNAVAILABLE\r\n\
BEGIN:AVAILABLE\r\n\
UID:wh-availability-0\r\n\
DTSTAMP:20240101T000000Z\r\n\
DTSTART:20240101T000000\r\n\
DTEND:20240102T000000\r\n\
RRULE:FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR,SA,SU\r\n\
END:AVAILABLE\r\n\
END:VAVAILABILITY\r\n\
END:VCALENDAR\r\n";

const INVALID_CALENDAR: &str =
    "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//wh//EN\r\nEND:VCALENDAR\r\n";

#[derive(Clone, Copy)]
pub(super) enum Ns {
    CalDav,
    CalendarServer,
}

impl Ns {
    fn uri(self) -> &'static str {
        match self {
            Ns::CalDav => "urn:ietf:params:xml:ns:caldav",
            Ns::CalendarServer => "http://calendarserver.org/ns/",
        }
    }
}

pub(super) fn set_body(ns: Ns, ical: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <D:propertyupdate xmlns:D=\"DAV:\" xmlns:X=\"{}\"><D:set><D:prop>\
         <X:calendar-availability><![CDATA[{ical}]]></X:calendar-availability>\
         </D:prop></D:set></D:propertyupdate>",
        ns.uri()
    )
}

pub(super) fn remove_body(ns: Ns) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <D:propertyupdate xmlns:D=\"DAV:\" xmlns:X=\"{}\"><D:remove><D:prop>\
         <X:calendar-availability/></D:prop></D:remove></D:propertyupdate>",
        ns.uri()
    )
}

fn mixed_body(ns: Ns) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <D:propertyupdate xmlns:D=\"DAV:\" xmlns:X=\"{}\"><D:set><D:prop>\
         <X:calendar-availability><![CDATA[{VAVAILABILITY}]]></X:calendar-availability>\
         <D:displayname>Inbox</D:displayname></D:prop></D:set></D:propertyupdate>",
        ns.uri()
    )
}

/// A schedule `WorkingSchedule::parse` rejects: its one slot ends before it
/// starts. The patch itself is well typed.
fn unparsable_hours() -> WorkingHours {
    WorkingHours {
        slots: List::from(vec![WorkingHoursSlot {
            days: Map::new(vec![Weekday::Monday]),
            start: LocalTime::from_minutes(17 * 60),
            end: LocalTime::from_minutes(9 * 60),
        }]),
        ..private_hours()
    }
}

/// Upstream's schedule validation: `invalidProperties` on `workingHours`
/// with the parse description, envelope and call id intact.
fn assert_unparsable(response: &JmapResponse, call_id: &str) {
    assert_eq!(
        response.name_at(0),
        "x:CalendarSettings/set",
        "{response:?}"
    );
    assert_eq!(response.call_id_at(0), call_id, "{response:?}");
    let refusal = response.not_updated(&singleton());
    assert_eq!(refusal["type"], "invalidProperties", "{response:?}");
    assert_eq!(
        refusal["properties"],
        json!(["workingHours"]),
        "{response:?}"
    );
    assert_eq!(
        refusal["description"],
        "Working hours interval 0 must start before it ends, within one day.",
        "{response:?}"
    );
}

async fn set_unparsable(actor: &Account, target: &Account) -> JmapResponse {
    set_settings(
        actor,
        target.id(),
        json!({"workingHours": hours_value(&unparsable_hours())}),
        "wh-schedule",
    )
    .await
}

/// A DAV client for `account` through a master-user login (`account%admin`
/// with the administrator's password): the account itself holds no
/// credential, as issuance requires. Its token holds no session keys.
pub(super) fn master_client(
    account: &Account,
    login: &'static str,
    admin: &Account,
) -> DummyWebDavClient {
    DummyWebDavClient::new(
        account.id().document_id(),
        login,
        admin.secret(),
        account.name(),
    )
}

pub(super) fn inbox(account: &Account) -> String {
    format!("/dav/itip/{}/inbox/", account.name())
}

pub(super) async fn proppatch(
    client: &DummyWebDavClient,
    account: &Account,
    body: &str,
) -> StatusCode {
    client
        .request("PROPPATCH", &inbox(account), body)
        .await
        .status
}

pub(super) async fn key_account_writes_are_refused(test: &TestServer) {
    println!("key_account_writes_are_refused");
    let admin = test.account(ADMIN);
    let owner = admin
        .create_key_user_account(
            "wh-write-key@example.com",
            STRONG,
            "Working-hours writer",
            &["wh-write-key@example.com"],
            user_permissions(),
        )
        .await;
    let pending = passwordless(admin, "wh-write-pending@example.com").await;
    assert_eq!(setup_token_response(admin, &pending).await.status, 200);
    let plain = admin
        .create_user_account(
            "wh-write-plain@example.com",
            STRONG,
            "Working-hours control",
            &["wh-write-plain@example.com"],
            user_permissions(),
        )
        .await;

    // JMAP, as the owner and as the administrator, on the enrolled and the
    // pending account: a valid change and a no-op are both refused, envelope
    // and call id intact, and nothing is stored. A schedule upstream's
    // validation rejects answers `invalidProperties` first, as it does for
    // an ordinary account and over DAV.
    for (actor, target) in [(&owner, &owner), (admin, &owner), (admin, &pending)] {
        let id = target.id().document_id();
        assert_unparsable(&set_unparsable(actor, target).await, "wh-schedule");
        assert!(stored_hours(test, id).await.is_none());
        assert_refused(&set_hours(actor, target.id(), &private_hours()).await, "0");
        assert_refused(
            &set_hours(actor, target.id(), &WorkingHours::default()).await,
            "0",
        );
        assert_refused(
            &set_settings(
                actor,
                target.id(),
                json!({"workingHours/enable": false}),
                "wh-noop",
            )
            .await,
            "wh-noop",
        );
        assert!(stored_hours(test, id).await.is_none());

        // Upstream's own validation still answers first.
        let invalid = set_settings(actor, target.id(), json!({"name": "x"}), "wh-invalid").await;
        assert_eq!(invalid.call_id_at(0), "wh-invalid");
        assert_eq!(
            invalid.not_updated(&singleton())["type"],
            "invalidProperties",
            "{invalid:?}"
        );
        // Create and destroy keep upstream's refusals.
        let refused = actor
            .jmap_method_calls(json!([[
                "x:CalendarSettings/set",
                {"accountId": target.id(), "destroy": [singleton()]},
                "wh-destroy"
            ]]))
            .await;
        assert_eq!(refused.call_id_at(0), "wh-destroy");
        assert!(!refused.method_response()["notDestroyed"][singleton()].is_null());
    }
    let refusal = set_hours(&owner, owner.id(), &private_hours()).await;
    assert_eq!(
        refusal.not_updated(&singleton())["description"],
        "Working hours are unavailable for zero-access accounts.",
    );

    // DAV, valid set and remove in both namespaces, change and no-op: 403
    // and nothing stored.
    let client = owner.webdav_client();
    let id = owner.id().document_id();
    for ns in [Ns::CalDav, Ns::CalendarServer] {
        for body in [
            set_body(ns, VAVAILABILITY),
            set_body(ns, WHOLE_WEEK),
            remove_body(ns),
        ] {
            assert_eq!(
                proppatch(&client, &owner, &body).await,
                StatusCode::FORBIDDEN,
                "{body}"
            );
            assert!(stored_hours(test, id).await.is_none());
        }
        // Malformed and mixed requests keep upstream's multistatus.
        for body in [set_body(ns, INVALID_CALENDAR), mixed_body(ns)] {
            let response = client.request("PROPPATCH", &inbox(&owner), &body).await;
            assert_eq!(response.status, StatusCode::MULTI_STATUS, "{body}");
            assert!(stored_hours(test, id).await.is_none());
        }
    }

    // A pending account, through a keyless master-user session (the only
    // DAV session a passwordless account has), in both namespaces: the
    // whole-week set and the remove answer 403 and leave the stored record
    // as it was, both with no record (each a no-op) and over planted
    // private hours (each a change: the whole week maps to disable).
    let pending_client = master_client(
        &pending,
        "wh-write-pending@example.com%admin@example.com",
        admin,
    );
    let pending_id = pending.id().document_id();
    for planted in [None, Some(private_hours())] {
        if let Some(hours) = &planted {
            plant_hours(test, pending_id, hours.clone()).await;
        }
        for ns in [Ns::CalDav, Ns::CalendarServer] {
            for body in [set_body(ns, WHOLE_WEEK), remove_body(ns)] {
                assert_eq!(
                    proppatch(&pending_client, &pending, &body).await,
                    StatusCode::FORBIDDEN,
                    "{body}"
                );
                assert_eq!(stored_hours(test, pending_id).await, planted, "{body}");
            }
        }
    }
    remove_hours_fixture(test, pending_id).await;

    // The ordinary control takes upstream's paths, the same requests stored.
    let plain_client = plain.webdav_client();
    let plain_id = plain.id().document_id();
    assert_unparsable(&set_unparsable(&plain, &plain).await, "wh-schedule");
    assert!(stored_hours(test, plain_id).await.is_none());
    for ns in [Ns::CalDav, Ns::CalendarServer] {
        let before = stored_hours(test, plain_id).await;
        for body in [set_body(ns, INVALID_CALENDAR), mixed_body(ns)] {
            let response = plain_client
                .request("PROPPATCH", &inbox(&plain), &body)
                .await;
            assert_eq!(response.status, StatusCode::MULTI_STATUS, "{body}");
        }
        assert_eq!(stored_hours(test, plain_id).await, before);
        assert_eq!(
            proppatch(&plain_client, &plain, &set_body(ns, VAVAILABILITY)).await,
            StatusCode::MULTI_STATUS
        );
        let stored = stored_hours(test, plain_id).await.unwrap();
        assert!(stored.enable);
        assert_eq!(stored.slots, private_hours().slots);
        assert_eq!(
            proppatch(&plain_client, &plain, &remove_body(ns)).await,
            StatusCode::MULTI_STATUS
        );
        assert!(!stored_hours(test, plain_id).await.unwrap().enable);
    }
    assert_updated(&set_hours(&plain, plain.id(), &private_hours()).await);
    assert_eq!(stored_hours(test, plain_id).await, Some(private_hours()));
    assert_updated(&set_hours(admin, plain.id(), &WorkingHours::default()).await);
    assert_eq!(
        stored_hours(test, plain_id).await,
        Some(WorkingHours::default())
    );

    admin.destroy_account(owner).await;
    admin.destroy_account(pending).await;
    admin.destroy_account(plain).await;
}
