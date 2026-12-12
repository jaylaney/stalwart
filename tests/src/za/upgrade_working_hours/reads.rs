/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! Design "Calendars, availability and side effects": no key principal's
//! working hours or own busy periods appear through JMAP, DAV or scheduling,
//! for the owner, a grantee, an unrelated caller or the administrator, under
//! the server-wide `shareFreeBusy` and through group and tenant membership.
//! A private record planted below every refusal shows each read path
//! withholds it; the ordinary control and an ordinary group keep upstream's
//! answers.
//!
//! The groupware read funnel (`working_hours`, `working_schedule`,
//! `working_hours_vavailability`) is called directly, since two of its
//! protocol callers stop a key principal earlier, at older fork gates:
//! `Principal/getAvailability` skips a key account before it reads the
//! principal's schedule, and the outbox answers `3.7` before it builds a
//! free-busy object. Those two protocol checks stay as end-to-end checks of
//! the gates; only the PROPFIND and `x:CalendarSettings/get` checks reach
//! the new withholding through a protocol.

use super::{
    ADMIN, assert_updated, passwordless, plant_hours, private_hours, remove_hours_fixture,
    set_hours, setup_token_response, stored_hours,
};
use crate::{
    utils::{account::Account, server::TestServer, webdav::DummyWebDavClient},
    za::{STRONG, dav_seal::share_calendar, user_permissions},
};
use groupware::calendar::working_hours::{WorkingHoursHandler, za::za_working_hours_withheld};
use hyper::StatusCode;
use registry::{
    schema::{
        prelude::{ObjectType, Property},
        structs::{Calendar, Tenant},
    },
    types::datetime::UTCDateTime,
};
use serde_json::{Value, json};
use store::write::now;

/// Text the planted schedule yields in any rendering of it.
const MARKERS: [&str; 4] = ["081500", "164500", "08:15", "Lisbon"];

const CONTENT_TYPE: (&str, &str) = ("content-type", "text/calendar; charset=utf-8");

/// A one-hour event at 10:00 UTC on 2006-01-0`day`.
fn event(uid: &str, day: u8) -> String {
    format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//wh//EN\r\nBEGIN:VEVENT\r\n\
         UID:{uid}\r\nDTSTAMP:20060101T000000Z\r\nDTSTART:2006010{day}T100000Z\r\n\
         DTEND:2006010{day}T110000Z\r\nSUMMARY:wh busy\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
    )
}

fn assert_no_markers(text: &str, context: &str) {
    for marker in MARKERS {
        assert!(
            !text.contains(marker),
            "{context}: working-hours marker {marker:?} in {text}"
        );
    }
}

async fn set_share_free_busy(admin: &Account, value: bool) {
    admin
        .registry_update_setting(
            Calendar {
                share_free_busy: value,
                ..Default::default()
            },
            &[Property::ShareFreeBusy],
        )
        .await;
    admin.reload_settings().await;
}

async fn get_availability(actor: &Account, principal: &Account) -> Value {
    actor
        .jmap_method_calls(json!([[
            "Principal/getAvailability",
            {
                "accountId": actor.id(),
                "id": principal.id(),
                "utcStart": "2006-01-01T00:00:00Z",
                "utcEnd": "2006-01-08T00:00:00Z",
            },
            "wh-availability"
        ]]))
        .await
        .0
}

async fn get_settings(actor: &Account, owner: &Account) -> Value {
    actor
        .jmap_method_calls(json!([[
            "x:CalendarSettings/get",
            {"accountId": owner.id()},
            "wh-get"
        ]]))
        .await
        .0
}

fn propfind_body(ns: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <D:propfind xmlns:D=\"DAV:\" xmlns:X=\"{ns}\"><D:prop>\
         <X:calendar-availability/></D:prop></D:propfind>"
    )
}

async fn propfind_availability(
    client: &DummyWebDavClient,
    account: &Account,
    ns: &str,
) -> (StatusCode, String) {
    let response = client
        .request_with_headers(
            "PROPFIND",
            &super::writes::inbox(account),
            [("depth", "0")],
            &propfind_body(ns),
        )
        .await;
    (
        response.status,
        response.body.clone().unwrap_or_else(|err| err),
    )
}

/// One recipient's answer in a schedule-response.
#[derive(Debug, Default)]
struct Answer {
    recipient: String,
    status: String,
    data: String,
}

/// The outbox free-busy of `targets` as `sender`, over the next hundred
/// hours (which always hold a weekday and a weekend hour): the raw body and
/// the per-recipient answers.
async fn outbox_free_busy(
    client: &DummyWebDavClient,
    sender: &Account,
    targets: &[&Account],
) -> (String, Vec<Answer>) {
    let stamp = |offset: i64| {
        mail_parser::DateTime::from_timestamp(now() as i64 + offset)
            .to_rfc3339()
            .replace(['-', ':'], "")
    };
    let mut body = format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//wh//EN\r\nMETHOD:REQUEST\r\n\
         BEGIN:VFREEBUSY\r\nUID:wh-freebusy\r\nDTSTAMP:20090602T190420Z\r\n\
         DTSTART:{}\r\nDTEND:{}\r\nORGANIZER:mailto:{}\r\n",
        stamp(0),
        stamp(100 * 60 * 60),
        sender.name()
    );
    for target in targets {
        body.push_str(&format!("ATTENDEE:mailto:{}\r\n", target.name()));
    }
    body.push_str("END:VFREEBUSY\r\nEND:VCALENDAR\r\n");
    let response = client
        .request_with_headers(
            "POST",
            &format!("/dav/itip/{}/outbox/", sender.name()),
            [CONTENT_TYPE],
            &body,
        )
        .await
        .with_status(StatusCode::OK);
    let mut answers: Vec<Answer> = Vec::new();
    for (key, value) in &response.xml {
        match key.as_str() {
            "A:schedule-response.A:response.A:recipient.D:href" => answers.push(Answer {
                recipient: value.trim_start_matches("mailto:").to_string(),
                ..Default::default()
            }),
            "A:schedule-response.A:response.A:request-status" => {
                answers.last_mut().unwrap().status = value.clone();
            }
            "A:schedule-response.A:response.A:calendar-data" => {
                answers.last_mut().unwrap().data = value.replace("\r\n ", "");
            }
            _ => {}
        }
    }
    (response.body.clone().unwrap(), answers)
}

fn answer_for<'x>(answers: &'x [Answer], name: &str) -> &'x Answer {
    answers
        .iter()
        .find(|answer| answer.recipient == name)
        .unwrap_or_else(|| panic!("no schedule answer for {name}: {answers:?}"))
}

/// The groupware read funnel for `account_id`: what `working_hours`,
/// `working_schedule` and `working_hours_vavailability` serve.
struct Funnel {
    hours: Option<registry::schema::structs::WorkingHours>,
    schedule: bool,
    vavailability: Option<String>,
}

async fn read_funnel(test: &TestServer, account_id: u32) -> Funnel {
    let account = test.server.account(account_id).await.unwrap();
    Funnel {
        hours: test
            .server
            .working_hours(&account)
            .await
            .unwrap()
            .map(|(hours, _)| hours),
        schedule: test
            .server
            .working_schedule(&account)
            .await
            .unwrap()
            .is_some(),
        vavailability: test
            .server
            .working_hours_vavailability(&account)
            .await
            .unwrap(),
    }
}

/// The funnel withholds a key account's stored, active schedule: every entry
/// point answers nothing, though the record is the one an ordinary account's
/// funnel serves (checked by the caller's control).
async fn assert_funnel_withholds(test: &TestServer, account_id: u32) {
    let account = test.server.account(account_id).await.unwrap();
    assert!(account.is_key_account());
    assert!(za_working_hours_withheld(&account));
    assert_eq!(stored_hours(test, account_id).await, Some(private_hours()));
    let funnel = read_funnel(test, account_id).await;
    assert_eq!(funnel.hours, None);
    assert!(!funnel.schedule);
    assert_eq!(funnel.vavailability, None);
}

pub(super) async fn private_hours_are_withheld(test: &TestServer) {
    println!("private_hours_are_withheld");
    let admin = test.account(ADMIN);
    let share_free_busy = test.server.core.groupware.share_free_busy;
    set_share_free_busy(admin, true).await;

    let owner = admin
        .create_key_user_account(
            "wh-owner@example.com",
            STRONG,
            "Working-hours owner",
            &["wh-owner@example.com"],
            user_permissions(),
        )
        .await;
    let grantee = admin
        .create_key_user_account(
            "wh-grantee@example.com",
            STRONG,
            "Working-hours grantee",
            &["wh-grantee@example.com"],
            user_permissions(),
        )
        .await;
    let stranger = admin
        .create_user_account(
            "wh-stranger@example.com",
            STRONG,
            "Working-hours stranger",
            &["wh-stranger@example.com"],
            user_permissions(),
        )
        .await;
    let plain = admin
        .create_user_account(
            "wh-plain@example.com",
            STRONG,
            "Working-hours control",
            &["wh-plain@example.com"],
            user_permissions(),
        )
        .await;
    let group = admin
        .create_group_account("wh-group@example.com", "Working-hours group", &[])
        .await;
    for member in [&owner, &plain] {
        admin
            .registry_update_object(
                registry::schema::prelude::ObjectType::Account,
                member.id(),
                json!({"memberGroupIds": {group.id().to_string(): true}}),
            )
            .await;
    }
    let owner_id = owner.id().document_id();

    // The owner's busy period, its calendar shared with the grantee; the
    // group's busy period, written by its ordinary member.
    let owner_client = owner.webdav_client();
    owner_client
        .request_with_headers(
            "PUT",
            &format!("/dav/cal/{}/default/wh-owner.ics", owner.name()),
            [CONTENT_TYPE],
            event("wh-owner-event", 2),
        )
        .await
        .with_status(StatusCode::CREATED);
    share_calendar(
        test,
        owner.name(),
        grantee.name(),
        grantee.id().document_id(),
        "default",
        "view",
    )
    .await;
    let plain_client = plain.webdav_client();
    plain_client
        .request_with_headers(
            "PUT",
            &format!("/dav/cal/{}/default/wh-group.ics", group.name()),
            [CONTENT_TYPE],
            event("wh-group-event", 3),
        )
        .await
        .with_status(StatusCode::CREATED);
    plain_client
        .request_with_headers(
            "PUT",
            &format!("/dav/cal/{}/default/wh-plain.ics", plain.name()),
            [CONTENT_TYPE],
            event("wh-plain-event", 4),
        )
        .await
        .with_status(StatusCode::CREATED);

    // Private hours: the key owner's planted below every refusal, the
    // ordinary control's through upstream's writer.
    plant_hours(test, owner_id, private_hours()).await;
    assert_updated(&set_hours(&plain, plain.id(), &private_hours()).await);
    assert_eq!(stored_hours(test, owner_id).await, Some(private_hours()));

    // The groupware read funnel, called directly: the key owner's planted
    // schedule is withheld at every entry point; the control's identical
    // record is served by each of them.
    assert_funnel_withholds(test, owner_id).await;
    let control = read_funnel(test, plain.id().document_id()).await;
    assert_eq!(control.hours, Some(private_hours()));
    assert!(control.schedule);
    let vavailability = control.vavailability.unwrap_or_default();
    assert!(vavailability.contains("T081500"), "{vavailability}");

    let grantee_client = grantee.webdav_client();
    let stranger_client = stranger.webdav_client();

    // JMAP x:CalendarSettings/get: the owner and the administrator read the
    // default value; the control's hours stay readable.
    for actor in [&owner, admin] {
        let response = get_settings(actor, &owner).await;
        let text = response.to_string();
        assert_no_markers(&text, "x:CalendarSettings/get");
        let hours = &response["methodResponses"][0][1]["list"][0]["workingHours"];
        assert_eq!(hours["enable"], json!(false), "{response}");
        assert!(
            hours["slots"]
                .as_array()
                .is_none_or(|slots| slots.is_empty())
                && hours["slots"]
                    .as_object()
                    .is_none_or(|slots| slots.is_empty()),
            "{response}"
        );
    }
    let control = get_settings(&plain, &plain).await.to_string();
    assert!(control.contains("Lisbon"), "{control}");

    // JMAP Principal/getAvailability of the key owner: nothing of its own,
    // for every caller; the ordinary group's period stays visible to a
    // caller upstream lets read it (the stranger, under `shareFreeBusy`).
    // An end-to-end check: the key-account skip in getAvailability stops
    // the owner before its schedule is read, so this does not reach the
    // funnel's withholding (checked directly above).
    for actor in [&owner, &grantee, &stranger, admin] {
        let response = get_availability(actor, &owner).await;
        let text = response.to_string();
        assert_no_markers(&text, "Principal/getAvailability");
        assert!(!text.contains("unavailable"), "{text}");
        assert!(!text.contains("2006-01-02T10:00:00Z"), "{text}");
    }
    let through_group = get_availability(&stranger, &owner).await;
    assert!(
        through_group.to_string().contains("2006-01-03T10:00:00Z"),
        "the ordinary group's busy period: {through_group}"
    );
    let group_direct = get_availability(&stranger, &group).await.to_string();
    assert_no_markers(&group_direct, "Principal/getAvailability of the group");
    let control = get_availability(&stranger, &plain).await.to_string();
    assert!(control.contains("unavailable"), "{control}");

    // DAV PROPFIND calendar-availability on the key owner's inbox: nothing
    // in the CalDAV namespace, upstream's generic always-available value in
    // the CalendarServer one; the control's schedule stays readable.
    for (client, account) in [(&owner_client, &owner), (&plain_client, &plain)] {
        for ns in [
            "urn:ietf:params:xml:ns:caldav",
            "http://calendarserver.org/ns/",
        ] {
            let (status, body) = propfind_availability(client, account, ns).await;
            assert_eq!(status, StatusCode::MULTI_STATUS, "{body}");
            if account.name() == owner.name() {
                assert_no_markers(&body, "PROPFIND calendar-availability");
            } else {
                assert!(body.contains("T081500"), "{body}");
            }
        }
    }

    // CalDAV free-busy REPORT on the owner's calendar: the owner's keyed
    // answer keeps its busy period; no hours appear for anyone.
    let report = "<?xml version=\"1.0\"?><A:free-busy-query xmlns:A=\"urn:ietf:params:xml:ns:caldav\">\
                  <A:time-range start=\"20060101T000000Z\" end=\"20060108T000000Z\"/></A:free-busy-query>";
    let path = format!("/dav/cal/{}/default/", owner.name());
    let body = owner_client
        .request("REPORT", &path, report)
        .await
        .with_status(StatusCode::OK)
        .body
        .clone()
        .unwrap();
    assert!(
        body.contains("FREEBUSY") && body.contains("20060102T100000Z/20060102T110000Z"),
        "{body}"
    );
    assert!(!body.contains("BUSY-UNAVAILABLE"), "{body}");
    // The keyed grantee holds `view` on the shared calendar but not the
    // owner's keys: ruling R6 withholds the owner's busy times, so the
    // answer is 200 with an empty VFREEBUSY over the requested range (its
    // DTSTAMP is the time of the request).
    {
        let body = grantee_client
            .request("REPORT", &path, report)
            .await
            .with_status(StatusCode::OK)
            .body
            .clone()
            .unwrap();
        let lines: Vec<&str> = body
            .split("\r\n")
            .filter(|line| !line.starts_with("DTSTAMP:"))
            .collect();
        assert_eq!(
            lines,
            [
                "BEGIN:VCALENDAR",
                "VERSION:2.0",
                "PRODID:-//Stalwart Labs LLC//Stalwart Server//EN",
                "BEGIN:VFREEBUSY",
                "DTSTART:20060101T000000Z",
                "DTEND:20060108T000000Z",
                "END:VFREEBUSY",
                "END:VCALENDAR",
                "",
            ],
            "{body}"
        );
        assert_eq!(body.matches("DTSTAMP:").count(), 1, "{body}");
    }
    {
        let response = stranger_client.request("REPORT", &path, report).await;
        let body = response.body.clone().unwrap_or_else(|err| err);
        assert!(!response.status.is_server_error(), "{body}");
        assert!(!body.contains("BUSY-UNAVAILABLE"), "{body}");
        assert_no_markers(&body, "free-busy REPORT");
    }

    // Scheduling: the outbox answers 3.7 for the key owner, whoever asks
    // (the owner included); the ordinary control and group answer as
    // upstream does. An end-to-end check: the outbox's 3.7 for a key account
    // comes before the free-busy object, so this does not reach the funnel's
    // withholding (checked directly above).
    for (client, sender) in [
        (&owner_client, &owner),
        (&grantee_client, &grantee),
        (&stranger_client, &stranger),
    ] {
        let (body, answers) = outbox_free_busy(client, sender, &[&owner, &plain, &group]).await;
        // The ordinary control's answer carries its own hours (the same
        // schedule), so the markers are checked per answer.
        let answer = answer_for(&answers, owner.name());
        assert!(answer.status.starts_with("3.7"), "{body}");
        assert!(answer.data.is_empty(), "{body}");
        if sender.name() == stranger.name() {
            let answer = answer_for(&answers, plain.name());
            assert!(answer.status.starts_with("2.0"), "{body}");
            assert!(answer.data.contains("BUSY-UNAVAILABLE"), "{body}");
        }
        let answer = answer_for(&answers, group.name());
        assert!(!answer.status.is_empty(), "{body}");
        assert!(!answer.data.contains("BUSY-UNAVAILABLE"), "{body}");
        assert_no_markers(&answer.data, "outbox free-busy of the group");
    }

    // Cleanup.
    remove_hours_fixture(test, owner_id).await;
    set_share_free_busy(admin, share_free_busy).await;
    admin.destroy_account(owner).await;
    admin.destroy_account(grantee).await;
    admin.destroy_account(plain).await;
    admin.destroy_account(stranger).await;
    admin.destroy_account(group).await;
}

/// A pending account (setup token issued, marker published) is a key account
/// to the read funnel: a planted active schedule is withheld at every entry
/// point. No protocol reaches this: the account has no keyed session.
pub(super) async fn read_funnel_withholds_a_pending_account(test: &TestServer) {
    println!("read_funnel_withholds_a_pending_account");
    let admin = test.account(ADMIN);
    let pending = passwordless(admin, "wh-funnel-pending@example.com").await;
    let id = pending.id().document_id();
    assert_eq!(setup_token_response(admin, &pending).await.status, 200);
    plant_hours(test, id, private_hours()).await;
    assert_funnel_withholds(test, id).await;
    remove_hours_fixture(test, id).await;
    admin.destroy_account(pending).await;
}

/// Tenant membership under `shareFreeBusy`: a caller in the key owner's
/// tenant sees none of its working hours or own busy periods. The ordinary
/// control in the same tenant shows that tenant scoping is in force: the
/// same-tenant caller reads its hours, a caller outside the tenant does not.
pub(super) async fn tenant_members_see_nothing(test: &TestServer) {
    println!("tenant_members_see_nothing");
    let admin = test.account(ADMIN);
    let share_free_busy = test.server.core.groupware.share_free_busy;
    set_share_free_busy(admin, true).await;

    let tenant = admin
        .registry_create_object(Tenant {
            name: "wh-tenant".to_string(),
            created_at: UTCDateTime::now(),
            ..Default::default()
        })
        .await;
    let domain = admin.create_domain("wh-tenant.test").await;
    admin
        .registry_update_object(
            ObjectType::Domain,
            domain,
            json!({"memberTenantId": tenant}),
        )
        .await;

    let owner = admin
        .create_key_user_account(
            "wh-tenant-key@wh-tenant.test",
            STRONG,
            "Working-hours tenant owner",
            &["wh-tenant-key@wh-tenant.test"],
            user_permissions(),
        )
        .await;
    let peer = admin
        .create_user_account(
            "wh-tenant-peer@wh-tenant.test",
            STRONG,
            "Working-hours tenant peer",
            &["wh-tenant-peer@wh-tenant.test"],
            user_permissions(),
        )
        .await;
    let control = admin
        .create_user_account(
            "wh-tenant-plain@wh-tenant.test",
            STRONG,
            "Working-hours tenant control",
            &["wh-tenant-plain@wh-tenant.test"],
            user_permissions(),
        )
        .await;
    let outsider = admin
        .create_user_account(
            "wh-tenant-outsider@example.com",
            STRONG,
            "Working-hours tenant outsider",
            &["wh-tenant-outsider@example.com"],
            user_permissions(),
        )
        .await;
    for member in [&owner, &peer, &control] {
        admin
            .registry_update_object(
                ObjectType::Account,
                member.id(),
                json!({"memberTenantId": tenant}),
            )
            .await;
        let cached = test
            .server
            .account(member.id().document_id())
            .await
            .unwrap();
        assert_eq!(cached.id_tenant, Some(tenant.document_id()));
    }
    let owner_id = owner.id().document_id();

    owner
        .webdav_client()
        .request_with_headers(
            "PUT",
            &format!("/dav/cal/{}/default/wh-tenant-owner.ics", owner.name()),
            [CONTENT_TYPE],
            event("wh-tenant-owner-event", 2),
        )
        .await
        .with_status(StatusCode::CREATED);
    control
        .webdav_client()
        .request_with_headers(
            "PUT",
            &format!("/dav/cal/{}/default/wh-tenant-plain.ics", control.name()),
            [CONTENT_TYPE],
            event("wh-tenant-plain-event", 4),
        )
        .await
        .with_status(StatusCode::CREATED);
    plant_hours(test, owner_id, private_hours()).await;
    assert_updated(&set_hours(&control, control.id(), &private_hours()).await);
    assert_funnel_withholds(test, owner_id).await;

    // Tenant scoping is in force: the same-tenant peer reads the control's
    // hours and busy period; the outsider reads neither.
    let shared = get_availability(&peer, &control).await.to_string();
    assert!(shared.contains("unavailable"), "{shared}");
    assert!(shared.contains("2006-01-04T10:00:00Z"), "{shared}");
    let outside = get_availability(&outsider, &control).await.to_string();
    assert!(!outside.contains("unavailable"), "{outside}");
    assert!(!outside.contains("2006-01-04T10:00:00Z"), "{outside}");

    // The same-tenant peer reads nothing of the key owner's: no hours and
    // no busy period through getAvailability, 3.7 from the outbox.
    let response = get_availability(&peer, &owner).await.to_string();
    assert_no_markers(&response, "Principal/getAvailability in the tenant");
    assert!(!response.contains("unavailable"), "{response}");
    assert!(!response.contains("2006-01-02T10:00:00Z"), "{response}");
    let peer_client = peer.webdav_client();
    let (body, answers) = outbox_free_busy(&peer_client, &peer, &[&owner, &control]).await;
    let answer = answer_for(&answers, owner.name());
    assert!(answer.status.starts_with("3.7"), "{body}");
    assert!(answer.data.is_empty(), "{body}");
    let answer = answer_for(&answers, control.name());
    assert!(answer.status.starts_with("2.0"), "{body}");
    assert!(answer.data.contains("BUSY-UNAVAILABLE"), "{body}");

    // Cleanup.
    remove_hours_fixture(test, owner_id).await;
    set_share_free_busy(admin, share_free_busy).await;
    for account in [owner, peer, control, outsider] {
        admin.destroy_account(account).await;
    }
    admin
        .registry_destroy(ObjectType::Domain, [domain])
        .await
        .assert_destroyed(&[domain]);
    admin
        .registry_destroy(ObjectType::Tenant, [tenant])
        .await
        .assert_destroyed(&[tenant]);
}
