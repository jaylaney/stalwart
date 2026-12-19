/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! Key-account variants of copy_move, acl, cal_alarm and cal_scheduling (spec 11).

use super::{TEST_ICAL_1, TEST_ICAL_2};
use crate::utils::{
    server::TestServer,
    za::{
        copy_href, envelope_wrap, hold_task_consumer, inbox_ids, item_method, itip_tasks_for,
        mail_count, new_inbox_items, pending_ids, plant_event, queued_recipients, raw_pins,
        schedule_statuses, wait_for_delivery,
    },
};
use crate::za::{
    fanout::{stored_sequence, uid_copies},
    mail::open_message,
};
use calcard::common::timezone::Tz;
use calcard::icalendar::{ICalendarMethod, ICalendarProperty};
use email::cache::MessageCacheFetch;
use groupware::{
    calendar::{CalendarEvent, EVENT_NOTIFICATION_ZA_PENDING},
    scheduling::{
        ItipTime, ItipValue,
        format::{DateStyle, TextFormatter},
    },
};
use hyper::StatusCode;
use mail_parser::{DateTime, MessageParser};
use std::time::{Duration, Instant};
use store::write::now;

pub async fn copy_move(test: &TestServer) {
    println!("Running key-account copy/move tests...");
    let john = test.account("john@example.com").webdav_client();
    let jane = test.account("jane@example.com").webdav_client();

    // In-account copy and move succeed.
    john.request_with_headers(
        "PUT",
        "/dav/cal/john@example.com/default/a.ics",
        [("content-type", "text/calendar")],
        TEST_ICAL_1,
    )
    .await
    .with_status(StatusCode::CREATED);
    john.mkcol(
        "MKCALENDAR",
        "/dav/cal/john@example.com/other/",
        [],
        [("D:displayname", "Other")],
    )
    .await
    .with_status(StatusCode::CREATED);
    john.request_with_headers(
        "COPY",
        "/dav/cal/john@example.com/default/a.ics",
        [("destination", "/dav/cal/john@example.com/other/a.ics")],
        "",
    )
    .await
    .with_status(StatusCode::CREATED);
    john.request_with_headers(
        "MOVE",
        "/dav/cal/john@example.com/other/a.ics",
        [("destination", "/dav/cal/john@example.com/other/b.ics")],
        "",
    )
    .await
    .with_status(StatusCode::CREATED);
    let body = john
        .request("GET", "/dav/cal/john@example.com/other/b.ics", "")
        .await
        .with_status(StatusCode::OK)
        .body
        .unwrap();
    assert!(
        body.contains("What a nice present") && !body.contains("X-ZA-"),
        "{body}"
    );
    john.request_with_headers(
        "COPY",
        "/dav/cal/john@example.com/other/",
        [
            ("destination", "/dav/cal/john@example.com/other-copy/"),
            ("depth", "infinity"),
        ],
        "",
    )
    .await
    .with_status(StatusCode::CREATED);
    john.request("GET", "/dav/cal/john@example.com/other-copy/b.ics", "")
        .await
        .with_status(StatusCode::OK);

    // Across accounts: refused in both directions, including to a group the
    // caller belongs to (Jane is a member of support).
    john.request_with_headers(
        "COPY",
        "/dav/cal/john@example.com/default/a.ics",
        [("destination", "/dav/cal/jane@example.com/default/a.ics")],
        "",
    )
    .await
    .with_status(StatusCode::FORBIDDEN);
    john.request_with_headers(
        "MOVE",
        "/dav/cal/john@example.com/default/a.ics",
        [("destination", "/dav/cal/support@example.com/default/a.ics")],
        "",
    )
    .await
    .with_status(StatusCode::FORBIDDEN);
    jane.request_with_headers(
        "PUT",
        "/dav/cal/jane@example.com/default/j.ics",
        [("content-type", "text/calendar")],
        TEST_ICAL_2,
    )
    .await
    .with_status(StatusCode::CREATED);
    jane.request_with_headers(
        "COPY",
        "/dav/cal/jane@example.com/default/j.ics",
        [("destination", "/dav/cal/support@example.com/default/j.ics")],
        "",
    )
    .await
    .with_status(StatusCode::FORBIDDEN);
    jane.request_with_headers(
        "COPY",
        "/dav/cal/jane@example.com/default/",
        [
            ("destination", "/dav/cal/support@example.com/jane/"),
            ("depth", "infinity"),
        ],
        "",
    )
    .await
    .with_status(StatusCode::FORBIDDEN);
    // Jane (key account, member of support) moves from her own calendar into
    // the group: refused by the gate, not by permissions.
    jane.request_with_headers(
        "MOVE",
        "/dav/cal/jane@example.com/default/j.ics",
        [("destination", "/dav/cal/support@example.com/default/j2.ics")],
        "",
    )
    .await
    .with_status(StatusCode::FORBIDDEN);
    // From the group's calendar into Jane's account: refused too.
    jane.request_with_headers(
        "PUT",
        "/dav/cal/support@example.com/default/g.ics",
        [("content-type", "text/calendar")],
        TEST_ICAL_2,
    )
    .await
    .with_status(StatusCode::CREATED);
    jane.request_with_headers(
        "COPY",
        "/dav/cal/support@example.com/default/g.ics",
        [("destination", "/dav/cal/jane@example.com/default/g.ics")],
        "",
    )
    .await
    .with_status(StatusCode::FORBIDDEN);
    // A DELETE that overtakes a pending index task can leave orphaned index
    // entries (issue #29).
    test.wait_for_tasks().await;
    jane.request("DELETE", "/dav/cal/support@example.com/default/g.ics", "")
        .await
        .with_status(StatusCode::NO_CONTENT);

    test.wait_for_tasks().await;
    for (client, path) in [
        (&john, "/dav/cal/john@example.com/other-copy/"),
        (&john, "/dav/cal/john@example.com/other/"),
        (&john, "/dav/cal/john@example.com/default/a.ics"),
        (&jane, "/dav/cal/jane@example.com/default/j.ics"),
    ] {
        client
            .request("DELETE", path, "")
            .await
            .with_status(StatusCode::NO_CONTENT);
    }
    john.delete_default_containers().await;
    jane.delete_default_containers().await;
    jane.delete_default_containers_by_account("support@example.com")
        .await;
    test.assert_is_empty().await;
}

pub async fn acl(test: &TestServer) {
    println!("Running key-account ACL tests...");
    let john = test.account("john@example.com").webdav_client();
    let jane = test.account("jane@example.com").webdav_client();
    let grant = "<?xml version=\"1.0\"?><D:acl xmlns:D=\"DAV:\"><D:ace><D:principal><D:href>/dav/pal/jane@example.com/</D:href></D:principal><D:grant><D:privilege><D:read/></D:privilege></D:grant></D:ace></D:acl>";
    john.request("ACL", "/dav/cal/john@example.com/default/", grant)
        .await
        .with_status(StatusCode::FORBIDDEN);
    jane.request("PROPFIND", "/dav/cal/john@example.com/default/", "")
        .await
        .with_status(StatusCode::FORBIDDEN);
    // The public pin/grant endpoint is the only path to a collection grant.
    let owner = test.account("john@example.com");
    let reader = test.account("jane@example.com");
    let key = test
        .server
        .za_served_public_key(reader.id().document_id())
        .await
        .unwrap()
        .unwrap();
    crate::utils::za::za_post("contacts/pin", &serde_json::json!({"username":owner.name(),"password":owner.secret(),"address":reader.name(),"fingerprint":vault::keys::display_fingerprint(&key)})).await.expect(200);
    let mut sharing = serde_json::json!({"username":owner.name(),"password":owner.secret(),"calendar":"default","address":reader.name(),"level":"view"});
    crate::utils::za::za_post("shares/grant", &sharing)
        .await
        .expect(200);
    jane.request("PROPFIND", "/dav/cal/john@example.com/default/", "")
        .await
        .with_status(StatusCode::MULTI_STATUS);
    jane.request_with_headers(
        "PUT",
        "/dav/cal/john@example.com/default/shared.ics",
        [("content-type", "text/calendar")],
        TEST_ICAL_1,
    )
    .await
    .with_status(StatusCode::FORBIDDEN);
    sharing["level"] = serde_json::json!("edit");
    crate::utils::za::za_post("shares/grant", &sharing)
        .await
        .expect(200);
    jane.request_with_headers(
        "PUT",
        "/dav/cal/john@example.com/default/shared.ics",
        [("content-type", "text/calendar")],
        TEST_ICAL_1,
    )
    .await
    .with_status(StatusCode::CREATED);
    john.request("GET", "/dav/cal/john@example.com/default/shared.ics", "")
        .await
        .with_status(StatusCode::OK);
    crate::utils::za::za_post("shares/revoke", &serde_json::json!({"username":owner.name(),"password":owner.secret(),"calendar":"default","grant":reader.id().document_id()})).await.expect(200);
    jane.request("GET", "/dav/cal/john@example.com/default/shared.ics", "")
        .await
        .with_status(StatusCode::FORBIDDEN);
    john.request("DELETE", "/dav/cal/john@example.com/default/shared.ics", "")
        .await
        .with_status(StatusCode::NO_CONTENT);
    // A key account that is a group member reads the group's calendar (Review Focus 1).
    jane.request_with_headers(
        "PUT",
        "/dav/cal/support@example.com/default/member.ics",
        [("content-type", "text/calendar")],
        TEST_ICAL_2,
    )
    .await
    .with_status(StatusCode::CREATED);
    let body = jane
        .request("GET", "/dav/cal/support@example.com/default/member.ics", "")
        .await
        .with_status(StatusCode::OK)
        .body
        .unwrap();
    assert!(body.contains("BEGIN:VEVENT"), "{body}");
    let listing = jane
        .request_with_headers(
            "PROPFIND",
            "/dav/cal/support@example.com/default/",
            [("depth", "1")],
            "",
        )
        .await
        .with_status(StatusCode::MULTI_STATUS);
    assert!(
        listing.hrefs().iter().any(|h| h.ends_with("member.ics")),
        "{:?}",
        listing.hrefs()
    );
    jane.request("PROPFIND", "/dav/cal/support@example.com/", "")
        .await
        .with_status(StatusCode::MULTI_STATUS);
    john.request("PROPFIND", "/dav/cal/support@example.com/", "")
        .await
        .with_status(StatusCode::FORBIDDEN);
    jane.request(
        "DELETE",
        "/dav/cal/support@example.com/default/member.ics",
        "",
    )
    .await
    .with_status(StatusCode::NO_CONTENT);
    john.delete_default_containers().await;
    jane.delete_default_containers().await;
    jane.delete_default_containers_by_account("support@example.com")
        .await;
    test.assert_is_empty().await;
}

pub async fn alarm(test: &TestServer) {
    println!("Running key-account alarm tests...");
    let account = test.account("john@example.com");
    let client = account.webdav_client();
    let start = now() as i64 + 5;
    client
        .request_with_headers(
            "PUT",
            "/dav/cal/john%40example.com/default/its-alarming-how-charming-i-feel.ics",
            [("content-type", "text/calendar; charset=utf-8")],
            super::cal_alarm::TEST_ALARM_1.replace(
                "$START",
                &DateTime::from_timestamp(start)
                    .to_rfc3339()
                    .replace(['-', ':'], ""),
            ),
        )
        .await
        .with_status(StatusCode::CREATED);
    // Ruling 129: both alarms fall due about 5 s from now; their delivery is
    // awaited for a bounded time, as `cal_alarm` waits (a fixed 6 s wait
    // failed once while the alarm task and the delivery ran on their own).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let messages = loop {
        let messages = test
            .server
            .get_cached_messages(client.account_id)
            .await
            .unwrap();
        if messages.emails.len() >= 2 || std::time::Instant::now() >= deadline {
            break messages;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    };
    assert_eq!(messages.emails.len(), 2);
    // Spec 11: the generic email still carries the event's start time.
    let start = TextFormatter::new("en").unwrap().field_to_string(
        &ItipValue::Time(ItipTime {
            start,
            tz_id: Tz::UTC.as_id(),
            kind: Default::default(),
        }),
        DateStyle::Short,
    );
    for message in messages.emails.iter() {
        // Mail spec 5.1: a key account's message is stored sealed, so it is
        // read opened with the account's keys.
        let (_, contents) = open_message(
            test,
            client.account_id,
            account.secret(),
            message.document_id(),
        )
        .await;
        let message = MessageParser::new().parse(&contents).unwrap();
        let to = message
            .to()
            .and_then(|t| t.first())
            .and_then(|a| a.address())
            .unwrap_or_default()
            .to_string();
        // External alarm recipients are allowed on this server (key mode),
        // so only the key-account override keeps the VALARM ATTENDEE out.
        assert_eq!(
            to, "john@example.com",
            "recipient is the account address, not the alarm attendee"
        );
        let html =
            String::from_utf8(message.html_bodies().next().unwrap().as_bytes().to_vec()).unwrap();
        let text = message.html_bodies().next().unwrap().to_string();
        assert!(
            html.contains(
                "/dav/cal/john%40example.com/default/its-alarming-how-charming-i-feel.ics"
            ),
            "{html}"
        );
        assert!(text.contains(&start), "{start} missing from: {text}");
        // Spec 9: no organizer row. The account address appears only in the
        // headers; the link carries it percent-encoded, which is why the
        // plain form is a usable canary for the organizer row.
        assert!(
            !html.contains("john@example.com") && !text.contains("john@example.com"),
            "organizer row present in the generic alarm email: {text}"
        );
        for canary in [
            "See the pretty girl",
            "What mirror where",
            "I feel pretty",
            "alarming how charming",
            "meet.example.com/west-side",
            "West Side",
            "john_doe@unknown.com",
        ] {
            assert!(
                !html.contains(canary) && !text.contains(canary),
                "{canary} leaked into the alarm email: {html}"
            );
        }
        let subject = message.subject().unwrap_or_default();
        assert!(
            !subject.contains("pretty")
                && !subject.contains("mirror")
                && !subject.contains("No Subject"),
            "{subject}"
        );
    }
    client.delete_default_containers().await;
    test.destroy_all_mailboxes(account).await;
    test.assert_is_empty().await
}

pub async fn scheduling(test: &TestServer) {
    println!("Running key-account scheduling tests...");
    let john = test.account("john@example.com").webdav_client();
    let jane = test.account("jane@example.com").webdav_client();
    let jane_mail = mail_count(test, jane.account_id).await;
    let jane_items = inbox_ids(test, jane.account_id).await;
    let invite = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//t//EN\r\nBEGIN:VEVENT\r\nUID:za-sched-1\r\nDTSTAMP:20240101T000000Z\r\nDTSTART:20990102T090000Z\r\nDTEND:20990102T100000Z\r\nSUMMARY:sched-canary\r\nORGANIZER:mailto:john@example.com\r\nATTENDEE;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:jane@example.com\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    // Invitations spec 5: john and jane are key accounts, so john's PUT
    // delivers a sealed pending item into jane's inbox instead of queueing
    // mail. The consumer is held so the task-queue read cannot miss a task.
    let held = hold_task_consumer(test).await;
    let response = john
        .request_with_headers(
            "PUT",
            "/dav/cal/john@example.com/default/s.ics",
            [("content-type", "text/calendar; charset=utf-8")],
            invite,
        )
        .await
        .with_status(StatusCode::CREATED);
    // Upstream asserts the organizer's schedule tag; it holds in key mode
    // too (spec 5.1).
    assert!(
        response.headers.get("schedule-tag").is_some(),
        "{:?}",
        response.headers
    );
    assert_eq!(
        itip_tasks_for(test, john.account_id).await,
        0,
        "a CalendarItipMessage task was queued for john"
    );
    drop(held);
    wait_for_delivery(test).await;
    // No iMIP email reached jane's mailbox.
    assert_eq!(mail_count(test, jane.account_id).await, jane_mail);
    // Store level: exactly one new item in jane's inbox, pending and sealed
    // to her public key.
    let items = new_inbox_items(test, jane.account_id, &jane_items).await;
    assert_eq!(
        items.len(),
        1,
        "jane's inbox holds {} new items",
        items.len()
    );
    // Key pinning spec 4.4: the delivery pinned jane at first use, so john
    // holds a pin record (field 151), which `assert_is_empty` exempts while
    // his account exists.
    assert!(
        raw_pins(test, john.account_id).await.is_some(),
        "a first-use pin record exists when assert_is_empty runs"
    );
    let (_, item) = &items[0];
    assert_ne!(
        item.flags & EVENT_NOTIFICATION_ZA_PENDING,
        0,
        "the item is pending"
    );
    assert_eq!(
        envelope_wrap(&item.event),
        Some(2),
        "the item has a pk envelope"
    );
    assert!(!item.event.to_string().contains("sched-canary"));
    // Invitations spec 6: jane's next request drains the item before it is
    // answered. Her inbox lists the item (the collection's href and the
    // item's), its GET shows the invitation, and her default calendar
    // holds the copy, sealed under her master key.
    let inbox = jane
        .request_with_headers(
            "PROPFIND",
            "/dav/itip/jane@example.com/inbox/",
            [("depth", "1")],
            "",
        )
        .await
        .with_status(StatusCode::MULTI_STATUS);
    assert_eq!(inbox.hrefs().len(), 2, "{:?}", inbox.hrefs());
    assert!(pending_ids(test, jane.account_id).await.is_empty());
    let item_id = items[0].0;
    let shown = jane
        .request(
            "GET",
            &format!("/dav/itip/jane@example.com/inbox/{item_id}.ics"),
            "",
        )
        .await
        .with_status(StatusCode::OK)
        .body
        .unwrap();
    assert!(
        shown.contains("sched-canary")
            && shown.contains("METHOD:REQUEST")
            && !shown.contains("X-ZA-"),
        "{shown}"
    );
    assert_eq!(uid_copies(test, jane.account_id, "za-sched-1").await, 1);
    let copy = copy_href(test, jane.account_id, "za-sched-1").await;
    let copy_body = jane
        .request("GET", &copy, "")
        .await
        .with_status(StatusCode::OK)
        .body
        .unwrap();
    assert!(
        copy_body.contains("sched-canary")
            && copy_body.contains("ORGANIZER:mailto:john@example.com")
            && !copy_body.contains("X-ZA-")
            && !copy_body.contains("METHOD:"),
        "{copy_body}"
    );
    // At 1.0 the copy is a row and a content record; the scan covers both.
    let (copy_records, _) = crate::za::dav_seal::raw_event_records(
        test,
        jane.account_id,
        &format!("default/{}", copy.rsplit('/').next().unwrap()),
    )
    .await;
    assert!(!copy_records.bytes().contains("sched-canary"));
    // The event is readable by its owner with attendees intact, and jane's
    // ATTENDEE says delivered.
    let body = john
        .request("GET", "/dav/cal/john@example.com/default/s.ics", "")
        .await
        .with_status(StatusCode::OK)
        .body
        .unwrap();
    // Unfolded (RFC 5545 3.1): the SCHEDULE-STATUS lengthens jane's
    // ATTENDEE line past the fold width.
    let unfolded = body.replace("\r\n ", "");
    assert!(
        unfolded.contains("mailto:jane@example.com") && !unfolded.contains("X-ZA-"),
        "{body}"
    );
    assert_eq!(
        schedule_statuses(&body, ICalendarProperty::Attendee, "jane@example.com"),
        ["1.2"]
    );
    // The schedule tag is on the row.
    let (records, _) =
        crate::za::dav_seal::raw_event_records(test, john.account_id, "default/s.ics").await;
    assert!(
        records
            .meta
            .unarchive::<CalendarEvent>()
            .unwrap()
            .schedule_tag
            .is_some()
    );
    // Update (spec 4.2): john moves the event and renames it. As in the za
    // suite's drain test, the PUT carries the first PUT's SEQUENCE (none, so
    // 0) and upstream's organizer path raises it to 1 for the significant change
    // (a PUT carrying SEQUENCE:1 would be raised to 2). A second item
    // reaches jane, pending, and still no mail; her next request drains it
    // into the same copy, which takes the new time, title and SEQUENCE.
    let moved = invite
        .replace("DTSTART:20990102T090000Z", "DTSTART:20990103T090000Z")
        .replace("DTEND:20990102T100000Z", "DTEND:20990103T100000Z")
        .replace("SUMMARY:sched-canary", "SUMMARY:sched-canary-moved");
    john.request_with_headers(
        "PUT",
        "/dav/cal/john@example.com/default/s.ics",
        [("content-type", "text/calendar; charset=utf-8")],
        &moved,
    )
    .await
    .with_status(StatusCode::NO_CONTENT);
    wait_for_delivery(test).await;
    assert_eq!(mail_count(test, jane.account_id).await, jane_mail);
    let items = new_inbox_items(test, jane.account_id, &jane_items).await;
    assert_eq!(
        items.len(),
        2,
        "jane's inbox holds the REQUEST and the update"
    );
    assert_eq!(
        item_method(&items[1].1.event),
        Some(ICalendarMethod::Request)
    );
    assert_eq!(envelope_wrap(&items[1].1.event), Some(2));
    assert_eq!(pending_ids(test, jane.account_id).await, [items[1].0]);
    let updated = jane
        .request("GET", &copy, "")
        .await
        .with_status(StatusCode::OK)
        .body
        .unwrap();
    assert!(
        updated.contains("DTSTART:20990103T090000Z")
            && updated.contains("SUMMARY:sched-canary-moved")
            && !updated.contains("X-ZA-"),
        "{updated}"
    );
    assert_eq!(
        stored_sequence(&john, "/dav/cal/john@example.com/default/s.ics").await,
        1
    );
    assert_eq!(stored_sequence(&jane, &copy).await, 1);
    assert!(pending_ids(test, jane.account_id).await.is_empty());
    assert_eq!(uid_copies(test, jane.account_id, "za-sched-1").await, 1);
    let (copy_records, _) = crate::za::dav_seal::raw_event_records(
        test,
        jane.account_id,
        &format!("default/{}", copy.rsplit('/').next().unwrap()),
    )
    .await;
    assert!(
        !copy_records.bytes().contains("sched-canary-moved"),
        "the drained update left the moved title in the clear"
    );
    assert_eq!(copy_href(test, jane.account_id, "za-sched-1").await, copy);
    // john's DELETE cancels: a third item, a CANCEL, still no mail (spec
    // 5.5); jane's next request drains it and her copy is cancelled (spec
    // 4.3). The DELETE's task-queue check lives in the za suite.
    john.request("DELETE", "/dav/cal/john@example.com/default/s.ics", "")
        .await
        .with_status(StatusCode::NO_CONTENT);
    wait_for_delivery(test).await;
    assert_eq!(mail_count(test, jane.account_id).await, jane_mail);
    let items = new_inbox_items(test, jane.account_id, &jane_items).await;
    assert_eq!(
        items.len(),
        3,
        "jane's inbox holds the REQUEST, the update and the CANCEL"
    );
    assert_eq!(
        item_method(&items[2].1.event),
        Some(ICalendarMethod::Cancel)
    );
    assert_eq!(envelope_wrap(&items[2].1.event), Some(2));
    let cancelled = jane
        .request("GET", &copy, "")
        .await
        .with_status(StatusCode::OK)
        .body
        .unwrap();
    assert!(cancelled.contains("STATUS:CANCELLED"), "{cancelled}");
    assert!(pending_ids(test, jane.account_id).await.is_empty());
    // Cleanup: the copy with `Schedule-Reply: F` (no declined REPLY to
    // john), then the items by href.
    jane.request_with_headers("DELETE", &copy, [("schedule-reply", "F")], "")
        .await
        .with_status(StatusCode::NO_CONTENT);
    // Pending items are deleted by href, as any inbox item.
    let ids: Vec<u32> = inbox_ids(test, jane.account_id)
        .await
        .into_iter()
        .filter(|id| !jane_items.contains(id))
        .collect();
    for id in ids {
        jane.request(
            "DELETE",
            &format!("/dav/itip/jane@example.com/inbox/{id}.ics"),
            "",
        )
        .await
        .with_status(StatusCode::NO_CONTENT);
    }
    john.delete_default_containers().await;
    jane.delete_default_containers().await;
    // Counting jane's mail created her default mailboxes.
    test.destroy_all_mailboxes(test.account("jane@example.com"))
        .await;
    test.assert_is_empty().await;
}

/// A legacy plaintext event whose VALARM names an external recipient.
const R15_ALARM: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//za//EN\r\nBEGIN:VEVENT\r\nUID:za-r15\r\nDTSTAMP:20240101T000000Z\r\nDTSTART:$START\r\nDURATION:PT1H\r\nSUMMARY:r15-canary\r\nBEGIN:VALARM\r\nTRIGGER:-P2S\r\nACTION:EMAIL\r\nATTENDEE:mailto:r15-external@unknown.com\r\nSUMMARY:r15-canary-summary\r\nDESCRIPTION:r15-canary-description\r\nEND:VALARM\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

/// R15: a key account's alarm email goes to the account's own address even
/// when the VALARM names an external ATTENDEE and the server allows external
/// alarm recipients (key mode sets `allow_external_rcpts`). Sealing hides a
/// VALARM's ATTENDEE in every event written with keys, so only a legacy
/// plaintext event, planted here, reaches the override in the alarm task.
pub async fn alarm_override(test: &TestServer) {
    println!("Running key-account alarm recipient override test...");
    let account = test.account("john@example.com");
    let client = account.webdav_client();
    let id = client.account_id;
    let cal = "/dav/cal/john%40example.com/r15/";
    client
        .request(
            "MKCALENDAR",
            cal,
            "<?xml version=\"1.0\" encoding=\"utf-8\" ?><A:mkcalendar xmlns:D=\"DAV:\" xmlns:A=\"urn:ietf:params:xml:ns:caldav\"/>",
        )
        .await
        .with_status(StatusCode::CREATED);
    // The alarm is scheduled only if its time is still ahead when the event
    // is written (`next_alarm` drops it otherwise), so leave a wide lead: it
    // fires eight seconds from now, two seconds before the start.
    let start = DateTime::from_timestamp(now() as i64 + 10)
        .to_rfc3339()
        .replace(['-', ':'], "");
    plant_event(
        test,
        id,
        "r15",
        "r15.ics",
        &R15_ALARM.replace("$START", &start),
        None,
    )
    .await;

    let deadline = Instant::now() + Duration::from_secs(25);
    while mail_count(test, id).await == 0 {
        assert!(
            Instant::now() < deadline,
            "no alarm email reached the account; queued for {:?}",
            queued_recipients(test).await
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    wait_for_delivery(test).await;
    let messages = test.server.get_cached_messages(id).await.unwrap();
    assert_eq!(
        messages.emails.len(),
        1,
        "exactly one email reached the account"
    );
    // Mail spec 5.1: opened with the account's keys, as `alarm` reads it.
    let (_, contents) = open_message(
        test,
        id,
        account.secret(),
        messages.emails.at(0).unwrap().document_id(),
    )
    .await;
    let message = MessageParser::new().parse(&contents).unwrap();
    // The email is the alarm itself, not a delivery-failure bounce.
    let from = message
        .from()
        .and_then(|f| f.first())
        .and_then(|a| a.address())
        .unwrap_or_default();
    let alarm_from = test.server.core.groupware.alarms_from_email.as_deref();
    assert_eq!(
        from,
        alarm_from.unwrap_or("calendar-notification@example.com"),
        "the email is the alarm: {}",
        String::from_utf8_lossy(&contents)
    );
    assert_eq!(
        message
            .headers()
            .get("Auto-Submitted")
            .map(|header| std::str::from_utf8(header.raw_value()).unwrap().trim()),
        Some("auto-generated"),
        "the alarm email is auto-generated"
    );
    let to = message
        .to()
        .and_then(|t| t.first())
        .and_then(|a| a.address())
        .unwrap_or_default();
    assert_eq!(to, "john@example.com", "recipient is the account address");
    // Spec 9: the generic email carries neither the alarm's title nor its
    // description (`r15-canary-summary`, `r15-canary-description`), nor the
    // external attendee. The bodies may be transfer-encoded, so check them
    // decoded; the raw check, last, still covers every header.
    let subject = message.subject().unwrap_or_default().to_string();
    let text = message.body_text(0).unwrap_or_default().to_string();
    let html = message.body_html(0).unwrap_or_default().to_string();
    let raw = String::from_utf8_lossy(&contents).to_string();
    for (part, value) in [
        ("subject", &subject),
        ("text body", &text),
        ("html body", &html),
        ("raw message", &raw),
    ] {
        for canary in ["r15-canary", "r15-external"] {
            assert!(
                !value.contains(canary),
                "{canary} appears in the alarm email's {part}: {value}"
            );
        }
    }

    test.wait_for_tasks().await;
    client
        .request("DELETE", &format!("{cal}r15.ics"), "")
        .await
        .with_status(StatusCode::NO_CONTENT);
    client
        .request("DELETE", cal, "")
        .await
        .with_status(StatusCode::NO_CONTENT);
    // The MKCALENDAR above recreated the default containers that `alarm`
    // deleted.
    client.delete_default_containers().await;
    test.destroy_all_mailboxes(account).await;
    test.assert_is_empty().await
}

/// Task 8 of the 1.2.3 upgrade, in both account modes: an event written over
/// CalDAV is read and updated over JMAP and read back over CalDAV, the
/// owner's colour and order set over JMAP read back over CalDAV, a reader
/// sees a private event's private view only, a revoked reader sees nothing,
/// and in key mode a CalDAV create of a UID while a JMAP create of the same
/// UID holds its lease is refused, so one event and one scheduling item
/// result, and in reverse a JMAP create of a UID while a CalDAV create holds
/// its lease is refused on that object only (`notCreated`, upstream's
/// "please try again"), the method's other object created.
pub async fn calendar_writer_parity(test: &TestServer) {
    use crate::utils::za::{HookParked, key_accounts_mode};
    use common::za::test_hooks;
    use serde_json::json;
    use types::id::Id;
    println!("Running calendar writer parity tests...");
    const HOME: &str = "/dav/cal/john@example.com/default/";
    let key_mode = key_accounts_mode();
    let owner = test.account("john@example.com");
    let reader = test.account("jane@example.com");
    let john = owner.webdav_client();
    let jane = reader.webdav_client();
    let ical = |uid: &str, summary: &str, extra: &str| {
        format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//za//parity//EN\r\n\
BEGIN:VEVENT\r\nUID:{uid}\r\nDTSTAMP:20240101T000000Z\r\n\
DTSTART:20990105T090000Z\r\nDTEND:20990105T100000Z\r\nSUMMARY:{summary}\r\n\
{extra}END:VEVENT\r\nEND:VCALENDAR\r\n"
        )
    };
    let put = async |name: &str, body: String| {
        john.request_with_headers(
            "PUT",
            &format!("{HOME}{name}"),
            [("content-type", "text/calendar")],
            body,
        )
        .await
    };
    let get_events = async |caller: &crate::utils::account::Account, ids: &[&str]| {
        caller
            .jmap_method_call(
                "CalendarEvent/get",
                json!({ "accountId": owner.id_string(), "ids": ids, "properties": ["title", "uid"] }),
            )
            .await
    };

    // Created over CalDAV, read and updated over JMAP, read over CalDAV.
    put("parity.ics", ical("za-parity-1", "parity-dav", ""))
        .await
        .with_status(StatusCode::CREATED);
    let event_id = Id::from(
        crate::za::dav_seal::resource_id(test, john.account_id, "default/parity.ics").await,
    )
    .to_string();
    let reply = get_events(owner, &[&event_id]).await;
    assert_eq!(reply.list()[0]["title"], "parity-dav", "{reply:?}");
    let reply = owner
        .jmap_method_call(
            "CalendarEvent/set",
            json!({ "accountId": owner.id_string(), "update": { &event_id: { "title": "parity-jmap" } } }),
        )
        .await;
    reply.updated(&event_id);
    let body = john
        .request("GET", &format!("{HOME}parity.ics"), "")
        .await
        .with_status(StatusCode::OK)
        .body
        .unwrap();
    assert!(body.contains("SUMMARY:parity-jmap"), "{body}");

    // The owner's personal colour and order, set over JMAP, read over CalDAV.
    let calendar_id =
        Id::from(crate::za::dav_seal::resource_id(test, john.account_id, "default").await)
            .to_string();
    let reply = owner
        .jmap_method_call(
            "Calendar/set",
            json!({ "accountId": owner.id_string(), "update": { &calendar_id: { "color": "#336699", "sortOrder": 7 } } }),
        )
        .await;
    reply.updated(&calendar_id);
    let body = john
        .request_with_headers(
            "PROPFIND",
            HOME,
            [("depth", "0")],
            concat!(
                "<?xml version=\"1.0\" encoding=\"utf-8\"?>",
                "<D:propfind xmlns:D=\"DAV:\" xmlns:I=\"http://apple.com/ns/ical/\">",
                "<D:prop><I:calendar-color/><I:calendar-order/></D:prop></D:propfind>"
            ),
        )
        .await
        .with_status(StatusCode::MULTI_STATUS)
        .body
        .unwrap();
    assert!(
        body.to_ascii_lowercase().contains("#336699") && body.contains(">7<"),
        "{body}"
    );

    // A reader sees a private event's private view only.
    put(
        "parity-private.ics",
        ical(
            "za-parity-private",
            "parity-private-canary",
            "CLASS:PRIVATE\r\n",
        ),
    )
    .await
    .with_status(StatusCode::CREATED);
    let private_id = Id::from(
        crate::za::dav_seal::resource_id(test, john.account_id, "default/parity-private.ics").await,
    )
    .to_string();
    let share = json!({"username": owner.name(), "password": owner.secret(),
        "calendar": "default", "address": reader.name(), "level": "view"});
    if key_mode {
        crate::utils::za::za_post("shares/grant", &share)
            .await
            .expect(200);
    } else {
        john.acl(HOME, "/dav/pal/jane@example.com/", ["read"])
            .await
            .with_status(StatusCode::OK);
    }
    let body = jane
        .request("GET", &format!("{HOME}parity-private.ics"), "")
        .await
        .with_status(StatusCode::OK)
        .body
        .unwrap();
    assert!(!body.contains("parity-private-canary"), "{body}");
    let body = jane
        .request("GET", &format!("{HOME}parity.ics"), "")
        .await
        .with_status(StatusCode::OK)
        .body
        .unwrap();
    assert!(body.contains("SUMMARY:parity-jmap"), "{body}");
    let reply = get_events(reader, &[&private_id, &event_id]).await;
    let titles = reply
        .list()
        .iter()
        .map(|event| event["title"].as_str().unwrap_or_default().to_string())
        .collect::<Vec<_>>();
    assert!(
        titles.contains(&"parity-jmap".to_string())
            && !titles.iter().any(|title| title.contains("canary")),
        "{reply:?}"
    );

    // A revoked reader sees nothing.
    if key_mode {
        crate::utils::za::za_post(
            "shares/revoke",
            &json!({"username": owner.name(), "password": owner.secret(),
                "calendar": "default", "grant": reader.id().document_id()}),
        )
        .await
        .expect(200);
    } else {
        john.request(
            "ACL",
            HOME,
            "<?xml version=\"1.0\" encoding=\"utf-8\"?><D:acl xmlns:D=\"DAV:\"/>",
        )
        .await
        .with_status(StatusCode::OK);
    }
    let status = jane
        .request("GET", &format!("{HOME}parity.ics"), "")
        .await
        .status;
    assert!(
        matches!(status, StatusCode::FORBIDDEN | StatusCode::NOT_FOUND),
        "{status}"
    );
    let reply = get_events(reader, &[&event_id]).await;
    assert!(
        reply.0["methodResponses"][0][0] == "error" || reply.list().is_empty(),
        "{reply:?}"
    );

    // Key mode: a CalDAV create of a UID while a JMAP create of the same UID
    // holds the UID lease gives one event and one scheduling item.
    if key_mode {
        let jane_items = inbox_ids(test, jane.account_id).await;
        let invitation = json!({
            "@type": "Event",
            "uid": "za-parity-race",
            "title": "parity race",
            "start": "2099-01-06T10:00:00",
            "duration": "PT1H",
            "timeZone": "Etc/UTC",
            "calendarIds": { &calendar_id: true },
            "participants": {
                "p0": { "@type": "Participant", "calendarAddress": "mailto:john@example.com",
                    "roles": { "owner": true, "chair": true }, "participationStatus": "accepted" },
                "p1": { "@type": "Participant", "calendarAddress": "mailto:jane@example.com",
                    "kind": "individual", "participationStatus": "needs-action", "expectReply": true },
            },
        });
        let account = owner.clone();
        let parked = HookParked::start(john.account_id, test_hooks::set_commit_pause, async move {
            account
                .jmap_create(
                    "CalendarEvent",
                    [invitation],
                    [("sendSchedulingMessages", serde_json::Value::Bool(true))],
                )
                .await
        })
        .await;
        // The PUT waits out the held lease's retries (about a second), past
        // the DAV client's 500 ms timeout, so it takes the 5-second client.
        let competing = crate::za::uid_lease::put(
            owner.name(),
            owner.secret(),
            format!("{HOME}parity-race.ics"),
            ical(
                "za-parity-race",
                "parity race dav",
                "ORGANIZER:mailto:john@example.com\r\n\
ATTENDEE;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:jane@example.com\r\n",
            ),
        )
        .await;
        let created = parked.finish().await;
        assert!(
            !(200..300).contains(&competing),
            "the competing create: {competing}"
        );
        let race_id = created.created_id(0).to_string();
        assert_eq!(
            uid_copies(test, john.account_id, "za-parity-race").await,
            1,
            "one event of the raced UID"
        );
        assert_eq!(
            new_inbox_items(test, jane.account_id, &jane_items)
                .await
                .len(),
            1,
            "one scheduling item for the raced UID"
        );
        let reply = owner
            .jmap_method_call(
                "CalendarEvent/set",
                json!({ "accountId": owner.id_string(), "destroy": [race_id],
                    "sendSchedulingMessages": true }),
            )
            .await;
        assert_eq!(
            reply.0["methodResponses"][0][1]["destroyed"][0].as_str(),
            Some(race_id.as_str()),
            "{reply:?}"
        );
        // Jane's pending items (the REQUEST and the CANCEL), by href.
        let ids: Vec<u32> = inbox_ids(test, jane.account_id)
            .await
            .into_iter()
            .filter(|id| !jane_items.contains(id))
            .collect();
        for id in ids {
            jane.request(
                "DELETE",
                &format!("/dav/itip/jane@example.com/inbox/{id}.ics"),
                "",
            )
            .await
            .with_status(StatusCode::NO_CONTENT);
        }

        // The reverse race: JMAP loses. A CalDAV create holds the UID lease
        // at its commit; a JMAP create of the same UID is refused on that
        // object only, and the method's other object is created.
        let jane_items = inbox_ids(test, jane.account_id).await;
        let parked = HookParked::start(
            john.account_id,
            test_hooks::set_commit_pause,
            crate::za::uid_lease::put(
                owner.name(),
                owner.secret(),
                format!("{HOME}parity-race-dav.ics"),
                ical(
                    "za-parity-race-dav",
                    "parity race dav wins",
                    "ORGANIZER:mailto:john@example.com\r\n\
ATTENDEE;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:jane@example.com\r\n",
                ),
            ),
        )
        .await;
        let event = |uid: &str, title: &str| {
            json!({
                "@type": "Event",
                "uid": uid,
                "title": title,
                "start": "2099-01-07T10:00:00",
                "duration": "PT1H",
                "timeZone": "Etc/UTC",
                "calendarIds": { &calendar_id: true },
            })
        };
        let reply = owner
            .jmap_method_call(
                "CalendarEvent/set",
                json!({ "accountId": owner.id_string(), "create": {
                    "loser": event("za-parity-race-dav", "parity race jmap loses"),
                    "other": event("za-parity-race-other", "parity race other"),
                } }),
            )
            .await;
        let created = parked.finish().await;
        let answer = &reply.0["methodResponses"][0];
        assert_eq!(answer[0], "CalendarEvent/set", "{reply:?}");
        assert_eq!(
            answer[1]["notCreated"]["loser"]["type"], "forbidden",
            "{reply:?}"
        );
        assert_eq!(
            answer[1]["notCreated"]["loser"]["description"],
            "Another process modified this calendar event, please try again.",
            "{reply:?}"
        );
        let other_id = answer[1]["created"]["other"]["id"]
            .as_str()
            .unwrap_or_else(|| panic!("the other object was not created: {reply:?}"))
            .to_string();
        assert_eq!(created, 201, "the CalDAV create that held the lease");
        assert_eq!(
            uid_copies(test, john.account_id, "za-parity-race-dav").await,
            1,
            "one event of the UID JMAP lost"
        );
        assert_eq!(
            uid_copies(test, john.account_id, "za-parity-race-other").await,
            1
        );
        let body = john
            .request("GET", &format!("{HOME}parity-race-dav.ics"), "")
            .await
            .with_status(StatusCode::OK)
            .body
            .unwrap();
        assert!(body.contains("SUMMARY:parity race dav wins"), "{body}");
        assert_eq!(
            new_inbox_items(test, jane.account_id, &jane_items)
                .await
                .len(),
            1,
            "one scheduling item, the CalDAV create's"
        );
        let reply = owner
            .jmap_method_call(
                "CalendarEvent/set",
                json!({ "accountId": owner.id_string(), "destroy": [&other_id] }),
            )
            .await;
        assert_eq!(
            reply.0["methodResponses"][0][1]["destroyed"][0].as_str(),
            Some(other_id.as_str()),
            "{reply:?}"
        );
        john.request("DELETE", &format!("{HOME}parity-race-dav.ics"), "")
            .await
            .with_status(StatusCode::NO_CONTENT);
        // Jane's pending items (the REQUEST and the CANCEL), by href.
        let ids: Vec<u32> = inbox_ids(test, jane.account_id)
            .await
            .into_iter()
            .filter(|id| !jane_items.contains(id))
            .collect();
        for id in ids {
            jane.request(
                "DELETE",
                &format!("/dav/itip/jane@example.com/inbox/{id}.ics"),
                "",
            )
            .await
            .with_status(StatusCode::NO_CONTENT);
        }
    }

    // Deleted over CalDAV; JMAP reads nothing.
    for name in ["parity.ics", "parity-private.ics"] {
        john.request("DELETE", &format!("{HOME}{name}"), "")
            .await
            .with_status(StatusCode::NO_CONTENT);
    }
    let reply = get_events(owner, &[&event_id]).await;
    assert_eq!(
        reply.not_found().collect::<Vec<_>>(),
        vec![event_id.as_str()],
        "{reply:?}"
    );
    john.delete_default_containers().await;
    jane.delete_default_containers().await;
    test.assert_is_empty().await;
}
