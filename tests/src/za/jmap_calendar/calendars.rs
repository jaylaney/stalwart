/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use super::{Pair, event_ics, finish, key_account, make_calendar, pair, put_event, share};
use crate::{
    utils::{
        account::Account,
        http::HttpRequest,
        jmap::JmapResponse,
        server::TestServer,
        smtp_sink::sink,
        tls::fixture_https_client_builder,
        webdav::DummyWebDavClient,
        za::{
            HookParked, delete_inbox_item, inbox_ids, item_method, open_pending_item_as,
            plant_sealed_event, stored_event, wait_for_index_queue, wait_for_queue,
            write_stored_event, za_post,
        },
    },
    za::{
        STRONG,
        dav_seal::{raw_calendar, resource_id},
        fanout::{NO_REPLY, invite, uid_copies},
        gating::method_error,
        mail::Traced,
        uid_lease::put,
        user_permissions,
    },
};
use ::registry::{
    schema::{
        enums::StorageQuota,
        prelude::{ObjectType, Property},
    },
    types::EnumImpl,
};
use calcard::icalendar::ICalendarMethod;
use common::za::{
    imip::ZA_IMIP_DROPPED,
    test_hooks::{
        CommitBytesOverride, ForceCommitSplit, set_calendar_default_write_pause,
        set_calendar_delete_built_pause, set_calendar_delete_fence_pause,
        set_delete_commit_fail_once, set_fan_out_pause, set_second_chunk_fail_once,
    },
};
use groupware::{
    cache::GroupwareCache,
    calendar::{CALENDAR_SUBSCRIBED, Calendar, CalendarPreferences, Timezone, seal::TokenPairs},
};
use hyper::{Method, StatusCode};
use jmap_proto::types::state::State;
use serde_json::{Value, json};
use std::time::Duration;
use store::{
    ValueKey,
    write::{Archive, ArchiveBytes, BatchBuilder, ValueClass},
};
use trc::{CalendarEvent, EventType, Key, StoreEvent};
use types::{
    collection::{Collection, SyncCollection},
    field::PrincipalField,
    id::Id,
};

const SLUG: &str = "jmapcal-work";
const PATH: &str = "/dav/cal/jmapcal-calendars%40example.com/jmapcal-work/";
const HOME: &str = "/dav/cal/jmapcal-calendars%40example.com/";
const OWNER_NAME: &str = "jmapcal owner name";
const READER_NAME: &str = "jmapcal reader name";
const OUTSIDE: &str = "jmapcal-calendars-out@remote.test";
const SHARE_TEXT: &str = "Calendar sharing is managed on the account page.";
const INCOMPLETE: &str = "The server could not complete this change, try again.";
const NOT_ALLOWED: &str = "You are not allowed to modify this calendar.";
const MODIFIED: &str = "Another process modified this calendar, please try again.";
const TOO_MANY: &str =
    "This calendar holds too many events to delete at once. Delete some of its events first.";
/// The fixed reason of `Calendar/set`'s store-failure trace (`calendar/set/za.rs`).
const FAILURE_REASON: &str = "zero-access: calendar write failed";
/// The delete-commit hook's own details: an inert canary that the original
/// error is never traced.
const HOOK_DETAILS: &str = "zero-access test hook: delete commit failure";

pub async fn test(test: &mut TestServer) {
    println!("Running zero-access JMAP calendar tests...");
    let pair = pair(test, "calendars").await;
    get_shows_own_entry(test, &pair).await;
    pair.dav
        .request_with_headers("DELETE", PATH, [NO_REPLY], "")
        .await
        .with_status(StatusCode::NO_CONTENT);
    let created = create_seals_name_description_colour(test, &pair).await;
    update_own_entry(test, &pair, &created).await;
    grantee_updates_only_its_entry(test, &pair).await;
    update_without_entry_refused(test, &pair).await;
    colour_before_and_after_sharing(test, &pair).await;
    destroy_with_events_sends_cancellations(test, &pair).await;
    destroy_is_one_transaction(test, &pair).await;
    destroy_fenced_against_a_concurrent_create(test, &pair).await;
    destroy_fence_lost_to_a_crossing_write(test, &pair).await;
    size_refusal_before_any_cancellation(test, &pair).await;
    child_moved_out_and_back_refused(test, &pair).await;
    same_calendar_copy_refused(test, &pair).await;
    delete_removes_every_name(test, &pair).await;
    delete_reaches_a_shadowed_document(test, &pair).await;
    remove_events_flag_sees_a_hidden_document(test, &pair).await;
    destroy_non_empty_without_flag_refused(test, &pair).await;
    grantee_destroy_refused(test, &pair).await;
    on_success_set_is_default(test, &pair).await;
    default_switch_is_logged(test, &pair).await;
    default_follows_the_destroy(test).await;
    share_with_refused(test, &pair).await;
    // PR #90 coverage: the key writer's remaining answers of upstream's checks.
    calendar_writer_answers(test, &pair).await;
    grantee_calendar_writes(test, &pair).await;
    default_without_a_stored_id(test, &pair).await;
    per_object_commits(&pair).await;
    store_failure_stops_the_call(test, &pair).await;
    finish(test, "calendars").await;
}

async fn set_display_name(dav: &DummyWebDavClient, name: &str) {
    let patch = format!(
        "<D:propertyupdate xmlns:D=\"DAV:\"><D:set><D:prop><D:displayname>{name}</D:displayname></D:prop></D:set></D:propertyupdate>"
    );
    let reply = dav
        .request("PROPPATCH", PATH, patch)
        .await
        .with_status(StatusCode::MULTI_STATUS);
    let body = reply.body.unwrap();
    assert!(body.contains("200 OK"), "{body}");
}

async fn get_shows_own_entry(test: &TestServer, pair: &Pair) {
    let shared_id = make_calendar(test, &pair.key, &pair.dav, SLUG).await;
    set_display_name(&pair.dav, OWNER_NAME).await;
    share(test, &pair.key, &pair.key2, pair.key2_id, SLUG, "edit").await;
    set_display_name(&pair.dav2, READER_NAME).await;

    let shared = Id::from(shared_id).to_string();
    let account_id = pair.key.id_string();
    let reply = pair
        .key
        .jmap_method_call(
            "Calendar/get",
            json!({ "accountId": account_id, "ids": [shared] }),
        )
        .await;
    assert_eq!(reply.list()[0]["name"], OWNER_NAME, "{reply:?}");

    let reply = pair
        .key2
        .jmap_method_call(
            "Calendar/get",
            json!({ "accountId": account_id, "ids": null }),
        )
        .await;
    let [calendar] = reply.list() else {
        panic!("Expected exactly the shared calendar: {reply:?}");
    };
    assert_eq!(calendar["id"], shared);
    assert_eq!(calendar["name"], READER_NAME);
    assert_eq!(calendar["myRights"]["mayReadItems"], true);

    let default = Id::from(resource_id(test, pair.key_id, "default").await).to_string();
    let reply = pair
        .key2
        .jmap_method_call(
            "Calendar/get",
            json!({ "accountId": account_id, "ids": [default] }),
        )
        .await;
    assert!(reply.list().is_empty(), "{reply:?}");
    assert_eq!(
        reply.response_at(0)["notFound"],
        json!([default]),
        "{reply:?}"
    );

    let raw = raw_calendar(test, pair.key_id, SLUG).await;
    let raw = String::from_utf8_lossy(raw.as_bytes());
    assert!(!raw.contains(OWNER_NAME) && !raw.contains(READER_NAME));

    let revoked = za_post(
        "shares/revoke",
        &json!({
            "username": pair.key.name(), "password": STRONG,
            "calendar": SLUG, "address": pair.key2.name()
        }),
    )
    .await
    .expect(200);
    assert_eq!(revoked["changed"], true);
    let reply = pair
        .key2
        .jmap_method_call(
            "Calendar/get",
            json!({ "accountId": account_id, "ids": null }),
        )
        .await;
    assert_eq!(method_error(&reply), Some("accountNotFound"), "{reply:?}");
}

/// The stored calendar, deserialised. Never printed: it holds sealed bytes.
async fn stored(test: &TestServer, owner_id: u32, document_id: u32) -> Calendar {
    test.server
        .store()
        .get_value::<Archive<ArchiveBytes>>(ValueKey::archive(
            owner_id,
            Collection::Calendar,
            document_id,
        ))
        .await
        .unwrap()
        .expect("calendar archive")
        .deserialize::<Calendar>()
        .unwrap()
}

/// The stored default calendar id of the account.
async fn stored_default(test: &TestServer, account_id: u32) -> Option<u32> {
    test.server
        .store()
        .get_value::<u32>(ValueKey {
            account_id,
            collection: Collection::Principal.into(),
            document_id: 0,
            class: ValueClass::Property(PrincipalField::DefaultCalendarId.into()),
        })
        .await
        .unwrap()
}

async fn calendar_set(caller: &Account, owner: &Account, mut args: Value) -> JmapResponse {
    args["accountId"] = json!(owner.id_string());
    caller.jmap_method_call("Calendar/set", args).await
}

/// `calendar_set` by the owner through a client that lives 60 seconds, for a
/// call parked across pause points: the module's client gives up after five
/// seconds, and this one outlives a relay's 30-second wait, so the relay's
/// limit is what bounds the case.
async fn calendar_set_parked(owner: &Account, mut args: Value) -> JmapResponse {
    args["accountId"] = json!(owner.id_string());
    let body = json!({
        "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:calendars"],
        "methodCalls": [["Calendar/set", args, "0"]],
    });
    let bytes = fixture_https_client_builder()
        .timeout(Duration::from_secs(60))
        .build()
        .unwrap()
        .post(owner.api_url())
        .header(hyper::header::AUTHORIZATION, owner.basic_auth())
        .body(body.to_string())
        .send()
        .await
        .unwrap_or_else(|_| panic!("the parked Calendar/set was not answered"))
        .bytes()
        .await
        .unwrap_or_else(|_| panic!("the parked Calendar/set's answer was not read"));
    JmapResponse(serde_json::from_slice(&bytes).unwrap())
}

async fn calendar_get(caller: &Account, owner: &Account) -> JmapResponse {
    let reply = caller
        .jmap_method_call(
            "Calendar/get",
            json!({ "accountId": owner.id_string(), "ids": null }),
        )
        .await;
    assert_eq!(reply.error_type_at(0), None, "{reply:?}");
    reply
}

/// The `Calendar/get` entry of `id`, as `caller` reads it in `owner`'s account.
async fn calendar_entry(caller: &Account, owner: &Account, id: &str) -> Value {
    let reply = caller
        .jmap_method_call(
            "Calendar/get",
            json!({ "accountId": owner.id_string(), "ids": [id] }),
        )
        .await;
    let [entry] = reply.list() else {
        panic!("Expected calendar {id}: {reply:?}");
    };
    entry.clone()
}

/// The JMAP id of the `Calendar/get` entry whose name is `name`.
async fn calendar_named(caller: &Account, owner: &Account, name: &str) -> String {
    let reply = calendar_get(caller, owner).await;
    reply
        .list()
        .iter()
        .find(|entry| entry["name"] == name)
        .unwrap_or_else(|| panic!("no calendar named {name}: {reply:?}"))["id"]
        .as_str()
        .unwrap()
        .to_string()
}

fn listed(reply: &JmapResponse, id: &str) -> bool {
    reply.list().iter().any(|entry| entry["id"] == id)
}

fn set_error(value: &Value) -> (&str, Option<&str>) {
    (
        value["type"].as_str().unwrap_or_default(),
        value["description"].as_str(),
    )
}

async fn destroy(pair: &Pair, id: &str) {
    let reply = calendar_set(
        &pair.key,
        &pair.key,
        json!({ "destroy": [id], "onDestroyRemoveEvents": true }),
    )
    .await;
    assert_eq!(reply.destroyed().collect::<Vec<_>>(), [id], "{reply:?}");
}

async fn dav_delete(pair: &Pair, slug: &str) {
    pair.dav
        .request_with_headers("DELETE", &format!("{HOME}{slug}/"), [NO_REPLY], "")
        .await
        .with_status(StatusCode::NO_CONTENT);
}

async fn regrant(pair: &Pair, slug: &str, level: &str) {
    za_post(
        "shares/grant",
        &json!({
            "username": pair.key.name(), "password": STRONG,
            "calendar": slug, "address": pair.key2.name(), "level": level,
        }),
    )
    .await
    .expect(200);
}

/// Spec 6.7: a create seals the name, description and colour under the
/// owner's keys; the visible values stay in the clear.
async fn create_seals_name_description_colour(test: &TestServer, pair: &Pair) -> String {
    let reply = calendar_set(
        &pair.key,
        &pair.key,
        json!({ "create": { "i0": {
            "name": "Name canary",
            "description": "Description canary",
            "color": "#ff8800",
            "sortOrder": 7,
            "timeZone": "Europe/Vienna",
            "isVisible": false,
        } } }),
    )
    .await;
    let id = reply.created_id(0).to_string();
    let entry = calendar_entry(&pair.key, &pair.key, &id).await;
    assert_eq!(entry["name"], "Name canary", "{entry}");
    assert_eq!(entry["description"], "Description canary", "{entry}");
    assert_eq!(entry["color"], "#ff8800", "{entry}");
    assert_eq!(entry["sortOrder"], 7, "{entry}");
    assert_eq!(entry["timeZone"], "Europe/Vienna", "{entry}");
    assert_eq!(entry["isVisible"], false, "{entry}");

    let calendar = stored(test, pair.key_id, document_id(&id)).await;
    let [entry] = calendar.preferences.as_slice() else {
        panic!(
            "create_seals_name_description_colour: {} stored entries",
            calendar.preferences.len()
        );
    };
    assert_eq!(entry.account_id, pair.key_id);
    assert!(
        entry.name.starts_with("$za$"),
        "the stored name is not sealed"
    );
    assert!(entry.description.is_none(), "a stored description");
    assert!(entry.color.is_none(), "a stored colour");
    assert_eq!(entry.sort_order, 7);
    assert!(calendar.acls.is_empty(), "stored grants");
    let debug = format!("{calendar:?}");
    for canary in ["Name canary", "Description canary", "#ff8800"] {
        assert!(!debug.contains(canary), "{canary} is stored in the clear");
    }

    let path = format!("{HOME}{}/", calendar.name);
    let props = pair.dav.propfind(&path, ["D:displayname"]).await;
    props
        .properties(&path)
        .get("D:displayname")
        .with_values(["Name canary"]);
    id
}

/// Spec 6.7: an update edits the caller's own entry and reseals it.
async fn update_own_entry(test: &TestServer, pair: &Pair, id: &str) {
    let reply = calendar_set(
        &pair.key,
        &pair.key,
        json!({ "update": { id: {
            "name": "Renamed canary",
            "description": null,
            "color": "#112233",
            "sortOrder": 9,
        } } }),
    )
    .await;
    reply.updated(id);
    let before = reply.response_at(0)["oldState"]
        .as_str()
        .unwrap()
        .to_string();
    let new_state = reply.new_state().to_string();

    let get = calendar_get(&pair.key, &pair.key).await;
    let entry = get
        .list()
        .iter()
        .find(|entry| entry["id"] == id)
        .expect("updated calendar");
    assert_eq!(entry["name"], "Renamed canary", "{entry}");
    assert_eq!(entry["description"], Value::Null, "{entry}");
    assert_eq!(entry["color"], "#112233", "{entry}");
    assert_eq!(entry["sortOrder"], 9, "{entry}");
    assert_ne!(new_state, before);
    assert_eq!(new_state, get.state());

    let calendar = stored(test, pair.key_id, document_id(id)).await;
    let [entry] = calendar.preferences.as_slice() else {
        panic!(
            "update_own_entry: {} stored entries",
            calendar.preferences.len()
        );
    };
    assert!(
        entry.name.starts_with("$za$"),
        "the stored name is not sealed"
    );
    assert_eq!(entry.sort_order, 9);
    let debug = format!("{calendar:?}");
    for canary in ["Renamed canary", "#112233"] {
        assert!(!debug.contains(canary), "{canary} is stored in the clear");
    }
    destroy(pair, id).await;
}

/// Spec 6.7: a grantee changes only its own entry. From the 1.2.3 upgrade
/// a grantee at `view` changes its own personal properties too, as upstream
/// lets the reader of an ordinary calendar; a shared property needs `edit`.
async fn grantee_updates_only_its_entry(test: &TestServer, pair: &Pair) {
    const OWN: &str = "jmapcal-own-entry";
    let document_id = make_calendar(test, &pair.key, &pair.dav, OWN).await;
    share(test, &pair.key, &pair.key2, pair.key2_id, OWN, "edit").await;
    let id = Id::from(document_id).to_string();
    let owner_before = stored(test, pair.key_id, document_id)
        .await
        .personal_preferences(pair.key_id)
        .cloned()
        .expect("owner entry");

    let update = json!({ "update": { &id: { "name": "Reader name canary", "sortOrder": 3 } } });
    let reply = calendar_set(&pair.key2, &pair.key, update.clone()).await;
    reply.updated(&id);

    let calendar = stored(test, pair.key_id, document_id).await;
    assert!(
        calendar.personal_preferences(pair.key_id) == Some(&owner_before),
        "grantee_updates_only_its_entry: the owner's entry changed"
    );
    assert_eq!(calendar.preferences.len(), 2, "a third entry");
    assert!(
        calendar
            .preferences
            .iter()
            .all(|entry| entry.name.starts_with("$za$")),
        "an entry is not sealed"
    );
    assert_eq!(
        calendar_entry(&pair.key2, &pair.key, &id).await["name"],
        "Reader name canary"
    );
    assert_eq!(calendar_entry(&pair.key, &pair.key, &id).await["name"], OWN);

    regrant(pair, OWN, "view").await;
    let update = json!({ "update": { &id: { "name": "Viewer name canary", "sortOrder": 4 } } });
    calendar_set(&pair.key2, &pair.key, update)
        .await
        .updated(&id);
    assert_eq!(
        calendar_entry(&pair.key2, &pair.key, &id).await["name"],
        "Viewer name canary"
    );
    assert_eq!(calendar_entry(&pair.key, &pair.key, &id).await["name"], OWN);
    let shared = json!({ "update": { &id: { "description": "Viewer description canary" } } });
    let reply = calendar_set(&pair.key2, &pair.key, shared).await;
    assert_eq!(
        set_error(reply.not_updated(&id)).0,
        "forbidden",
        "{reply:?}"
    );
    dav_delete(pair, OWN).await;
}

/// Plants a calendar shaped like upstream's `create_default_calendar`
/// (`tests/src/za/setup.rs`), then empties its stored preferences, which
/// `Calendar::insert` would refill.
async fn insert_calendar_without_entry(test: &TestServer, account_id: u32) -> u32 {
    let account_info = test.server.account_info(account_id).await.unwrap();
    let mut batch = BatchBuilder::new();
    let slot = batch.reserve_document_id(account_id, Collection::Calendar);
    Calendar {
        name: "jmapcal-no-entry".to_string(),
        preferences: vec![CalendarPreferences {
            account_id,
            name: "jmapcal-no-entry".to_string(),
            flags: CALENDAR_SUBSCRIBED,
            time_zone: Timezone::Default,
            ..Default::default()
        }],
        ..Default::default()
    }
    .insert(account_info.changed_by(), account_id, slot, &mut batch)
    .unwrap();
    let document_id = test.server.commit_batch(batch).await.unwrap().slot(slot);

    let archive = test
        .server
        .store()
        .get_value::<Archive<ArchiveBytes>>(ValueKey::archive(
            account_id,
            Collection::Calendar,
            document_id,
        ))
        .await
        .unwrap()
        .expect("calendar archive");
    let mut calendar = archive.deserialize::<Calendar>().unwrap();
    calendar.preferences.clear();
    let mut batch = BatchBuilder::new();
    calendar
        .update(
            account_info.changed_by(),
            archive.to_unarchived::<Calendar>().unwrap(),
            account_id,
            document_id,
            &mut batch,
        )
        .unwrap();
    test.server.commit_batch(batch).await.unwrap();
    document_id
}

async fn remove_calendar(test: &TestServer, account_id: u32, document_id: u32) {
    use groupware::DestroyArchive;
    let account_info = test.server.account_info(account_id).await.unwrap();
    let archive = test
        .server
        .store()
        .get_value::<Archive<ArchiveBytes>>(ValueKey::archive(
            account_id,
            Collection::Calendar,
            document_id,
        ))
        .await
        .unwrap()
        .expect("calendar archive");
    let mut batch = BatchBuilder::new();
    DestroyArchive(archive.to_unarchived::<Calendar>().unwrap())
        .delete(
            &test.server,
            account_info.changed_by(),
            account_id,
            document_id,
            None,
            &mut batch,
        )
        .await
        .unwrap();
    test.server.commit_batch(batch).await.unwrap();
}

/// Spec 6.7: the handler never adds a preference entry.
async fn update_without_entry_refused(test: &TestServer, pair: &Pair) {
    let document_id = insert_calendar_without_entry(test, pair.key_id).await;
    let id = Id::from(document_id).to_string();
    let reply = calendar_set(
        &pair.key,
        &pair.key,
        json!({ "update": { &id: { "name": "x" } } }),
    )
    .await;
    assert_eq!(
        set_error(reply.not_updated(&id)),
        ("forbidden", Some(NOT_ALLOWED)),
        "{reply:?}"
    );
    assert!(
        stored(test, pair.key_id, document_id)
            .await
            .preferences
            .is_empty(),
        "update_without_entry_refused: an entry was added"
    );
    remove_calendar(test, pair.key_id, document_id).await;
}

async fn set_colour(caller: &Account, owner: &Account, id: &str, colour: &str) {
    calendar_set(
        caller,
        owner,
        json!({ "update": { id: { "color": colour } } }),
    )
    .await
    .updated(id);
}

/// D14: a shared calendar's colour, before and after the grant.
async fn colour_before_and_after_sharing(test: &TestServer, pair: &Pair) {
    const COLOUR: &str = "jmapcal-colour";
    let document_id = make_calendar(test, &pair.key, &pair.dav, COLOUR).await;
    let id = Id::from(document_id).to_string();
    set_colour(&pair.key, &pair.key, &id, "#00aa55").await;
    share(test, &pair.key, &pair.key2, pair.key2_id, COLOUR, "edit").await;
    assert_eq!(calendar_named(&pair.key2, &pair.key, COLOUR).await, id);

    // 1. and 2.
    assert_eq!(
        calendar_entry(&pair.key, &pair.key, &id).await["color"],
        "#00aa55"
    );
    let entry = calendar_entry(&pair.key2, &pair.key, &id).await;
    assert_eq!(entry["color"], "#00aa55", "{entry}");
    assert_eq!(entry["name"], COLOUR, "{entry}");

    // 3.
    set_colour(&pair.key, &pair.key, &id, "#112233").await;
    assert_eq!(
        calendar_entry(&pair.key, &pair.key, &id).await["color"],
        "#112233"
    );

    // 4.
    set_colour(&pair.key2, &pair.key, &id, "#abcdef").await;
    assert_eq!(
        calendar_entry(&pair.key2, &pair.key, &id).await["color"],
        "#abcdef"
    );
    assert_eq!(
        calendar_entry(&pair.key, &pair.key, &id).await["color"],
        "#112233"
    );

    // 5.
    let calendar = stored(test, pair.key_id, document_id).await;
    assert!(
        calendar
            .preferences
            .iter()
            .all(|entry| entry.color.is_none() && entry.name.starts_with("$za$")),
        "colour_before_and_after_sharing: an entry holds a clear colour or name"
    );
    dav_delete(pair, COLOUR).await;
}

fn organized_invite(pair: &Pair, uid: &str) -> String {
    invite(uid, "20990301T100000Z", &[pair.key2.name(), OUTSIDE])
        .replace("key1@example.com", pair.key.name())
}

async fn put_invite(pair: &Pair, slug: &str, uid: &str) {
    assert_eq!(
        put(
            pair.key.name(),
            STRONG,
            format!("{HOME}{slug}/{uid}.ics"),
            organized_invite(pair, uid),
        )
        .await,
        StatusCode::CREATED.as_u16(),
        "{uid}"
    );
}

async fn delete_new_items(test: &TestServer, pair: &Pair, start: &[u32]) {
    for id in inbox_ids(test, pair.key2_id).await {
        if !start.contains(&id) {
            delete_inbox_item(test, &pair.dav2, pair.key2_id, id).await;
        }
    }
}

/// D16: destroying a calendar sends cancellations, as the CalDAV
/// collection DELETE does.
async fn destroy_with_events_sends_cancellations(test: &TestServer, pair: &Pair) {
    const JMAP: &str = "jmapcal-destroy-jmap";
    const DAV: &str = "jmapcal-destroy-dav";
    const UID_J: &str = "jmapcal-cal-destroy-j";
    const UID_D: &str = "jmapcal-cal-destroy-d";
    let start = inbox_ids(test, pair.key2_id).await;
    let jmap_id = Id::from(make_calendar(test, &pair.key, &pair.dav, JMAP).await).to_string();
    make_calendar(test, &pair.key, &pair.dav, DAV).await;
    put_invite(pair, JMAP, UID_J).await;
    put_invite(pair, DAV, UID_D).await;
    wait_for_queue(test).await;
    sink().clear();
    let before = inbox_ids(test, pair.key2_id).await;

    let reply = calendar_set(
        &pair.key,
        &pair.key,
        json!({ "destroy": [&jmap_id], "onDestroyRemoveEvents": true }),
    )
    .await;
    assert_eq!(
        reply.destroyed().collect::<Vec<_>>(),
        [jmap_id.as_str()],
        "{reply:?}"
    );
    let response = HttpRequest::with_credentials(8899, pair.key.name(), STRONG)
        .send_full(Method::DELETE, &format!("{HOME}{DAV}/"), None, None)
        .await;
    assert_eq!(response.status, StatusCode::NO_CONTENT);
    wait_for_queue(test).await;

    let mut cancelled = Vec::new();
    for id in inbox_ids(test, pair.key2_id).await {
        if before.contains(&id) {
            continue;
        }
        let (ical, _) = open_pending_item_as(test, pair.key2_id, STRONG, id).await;
        assert_eq!(item_method(&ical), Some(ICalendarMethod::Cancel));
        cancelled.push(ical.uids().next().expect("item UID").to_string());
    }
    cancelled.sort();
    assert_eq!(cancelled, [UID_D, UID_J], "key2's new items");

    let mail = sink().take_to(OUTSIDE);
    assert_eq!(mail.len(), 2, "outside attendee's cancellation mail");
    for uid in [UID_J, UID_D] {
        let uid_line = format!("UID:{uid}");
        let matching = mail
            .iter()
            .filter(|message| {
                message
                    .calendar_part()
                    .is_some_and(|part| part.lines().any(|line| line == uid_line))
            })
            .collect::<Vec<_>>();
        assert_eq!(matching.len(), 1, "{uid}: cancellation mail");
        assert_eq!(matching[0].calendar_method().as_deref(), Some("CANCEL"));
    }
    assert_eq!(uid_copies(test, pair.key_id, UID_J).await, 0);
    delete_new_items(test, pair, &start).await;
}

/// The owner's Calendar log records after `tip`.
async fn changes_after(test: &TestServer, owner: u32, tip: u64) -> Vec<u64> {
    let records = test
        .server
        .store()
        .za_changes_records_range(owner, SyncCollection::Calendar, tip, u64::MAX)
        .await
        .unwrap();
    assert!(!records.truncated, "{records:?}");
    records
        .records
        .into_iter()
        .map(|(change_id, _)| change_id)
        .collect()
}

async fn calendar_tip(test: &TestServer, owner: u32) -> u64 {
    test.server
        .store()
        .get_last_change_id(owner, SyncCollection::Calendar.into())
        .await
        .unwrap()
        .unwrap()
}

async fn calendar_stored(test: &TestServer, owner: u32, document_id: u32) -> bool {
    test.server
        .store()
        .get_value::<Archive<ArchiveBytes>>(ValueKey::archive(
            owner,
            Collection::Calendar,
            document_id,
        ))
        .await
        .unwrap()
        .is_some()
}

/// PR #90 review C4617611521: a calendar destroy is one physical transaction.
/// A forced split whose second chunk fails no longer leaves the first chunk's
/// events deleted (the release 5 residual of a chunked collection DELETE); a
/// failed commit leaves the calendar and every event, and mails nothing.
async fn destroy_is_one_transaction(test: &TestServer, pair: &Pair) {
    const SLUG: &str = "jmapcal-destroy-whole";
    const UIDS: [&str; 3] = [
        "jmapcal-cal-whole-1",
        "jmapcal-cal-whole-2",
        "jmapcal-cal-whole-3",
    ];
    let owner = pair.key_id;
    let start = inbox_ids(test, pair.key2_id).await;
    let calendar = make_calendar(test, &pair.key, &pair.dav, SLUG).await;
    let calendar_id = Id::from(calendar).to_string();
    put_invite(pair, SLUG, UIDS[0]).await;
    put_invite(pair, SLUG, UIDS[1]).await;
    put_event(test, &pair.key, &pair.dav, SLUG, UIDS[2], "whole").await;
    let invited = [
        resource_id(test, owner, &format!("{SLUG}/{}.ics", UIDS[0])).await,
        resource_id(test, owner, &format!("{SLUG}/{}.ics", UIDS[1])).await,
    ];
    wait_for_queue(test).await;
    // No queued index write of the account meets the forced split below.
    wait_for_index_queue(test, owner, Duration::from_secs(30)).await;

    // A forced commit failure: nothing is deleted and nothing is mailed; each
    // invitation's mail is traced dropped.
    sink().clear();
    let traced = Traced::start(&[EventType::Calendar(CalendarEvent::ItipMessageError)]);
    set_delete_commit_fail_once(Some(owner));
    let reply = calendar_set(
        &pair.key,
        &pair.key,
        json!({ "destroy": [&calendar_id], "onDestroyRemoveEvents": true }),
    )
    .await;
    set_delete_commit_fail_once(None);
    assert_eq!(
        set_error(reply.not_destroyed(&calendar_id)),
        ("forbidden", Some(INCOMPLETE)),
        "{reply:?}"
    );
    assert!(calendar_stored(test, owner, calendar).await);
    for uid in UIDS {
        assert_eq!(uid_copies(test, owner, uid).await, 1, "{uid}");
    }
    wait_for_queue(test).await;
    assert_eq!(sink().count_to(OUTSIDE), 0, "the failed destroy mailed");
    let mut dropped = traced
        .finish()
        .await
        .into_iter()
        .filter(|event| event.details == ZA_IMIP_DROPPED && event.account_id == Some(owner as u64))
        .map(|event| {
            event
                .keys
                .iter()
                .find_map(|(key, value)| match (key, value) {
                    (Key::DocumentId, trc::Value::UInt(id)) => Some(*id as u32),
                    _ => None,
                })
                .expect("a document id")
        })
        .collect::<Vec<_>>();
    dropped.sort_unstable();
    assert_eq!(dropped, invited, "one dropped trace per invitation");
    // The fan-out ran before the failed commit: key2's stranded items go.
    delete_new_items(test, pair, &start).await;

    // A forced split whose second chunk would fail: the destroy commits whole.
    sink().clear();
    let before = inbox_ids(test, pair.key2_id).await;
    let tip = calendar_tip(test, owner).await;
    let reply = {
        let _split = ForceCommitSplit::new(owner);
        set_second_chunk_fail_once(Some(owner));
        let reply = calendar_set(
            &pair.key,
            &pair.key,
            json!({ "destroy": [&calendar_id], "onDestroyRemoveEvents": true }),
        )
        .await;
        set_second_chunk_fail_once(None);
        reply
    };
    assert_eq!(
        reply.destroyed().collect::<Vec<_>>(),
        [calendar_id.as_str()],
        "{reply:?}"
    );
    for uid in UIDS {
        assert_eq!(uid_copies(test, owner, uid).await, 0, "{uid}");
    }
    assert!(!calendar_stored(test, owner, calendar).await);
    let records = changes_after(test, owner, tip).await;
    assert_eq!(records.len(), 1, "one log record: {records:?}");
    assert_eq!(
        reply.new_state().to_string(),
        State::Exact(records[0]).to_string()
    );
    wait_for_queue(test).await;
    let mail = sink().take_to(OUTSIDE);
    assert_eq!(mail.len(), 2, "outside attendee's cancellation mail");
    for message in &mail {
        assert_eq!(message.calendar_method().as_deref(), Some("CANCEL"));
    }
    let mut cancelled = Vec::new();
    for id in inbox_ids(test, pair.key2_id).await {
        if before.contains(&id) {
            continue;
        }
        let (ical, _) = open_pending_item_as(test, pair.key2_id, STRONG, id).await;
        assert_eq!(item_method(&ical), Some(ICalendarMethod::Cancel));
        cancelled.push(ical.uids().next().expect("item UID").to_string());
    }
    cancelled.sort();
    assert_eq!(cancelled, [UIDS[0], UIDS[1]], "key2's new items");
    delete_new_items(test, pair, &start).await;
}

/// PR #90 review C4617611506: a destroy parked in its fan-out while a CalDAV
/// PUT adds an event to the calendar is refused with upstream's "modified"
/// text; the calendar and both events stay, and the outside attendee's
/// cancellation is not mailed.
async fn destroy_fenced_against_a_concurrent_create(test: &TestServer, pair: &Pair) {
    const SLUG: &str = "jmapcal-destroy-fence";
    const INVITED: &str = "jmapcal-cal-fence-invited";
    const LATE: &str = "jmapcal-cal-fence-late";
    let owner = pair.key_id;
    let start = inbox_ids(test, pair.key2_id).await;
    let calendar = make_calendar(test, &pair.key, &pair.dav, SLUG).await;
    let calendar_id = Id::from(calendar).to_string();
    put_invite(pair, SLUG, INVITED).await;
    wait_for_queue(test).await;
    sink().clear();

    let parked = {
        let (key, calendar_id) = (pair.key.clone(), calendar_id.clone());
        HookParked::start(pair.key2_id, set_fan_out_pause, async move {
            calendar_set(
                &key,
                &key,
                json!({ "destroy": [&calendar_id], "onDestroyRemoveEvents": true }),
            )
            .await
        })
        .await
    };
    put_event(test, &pair.key, &pair.dav, SLUG, LATE, "late").await;
    let reply = parked.finish().await;
    assert_eq!(
        set_error(reply.not_destroyed(&calendar_id)),
        ("forbidden", Some(MODIFIED)),
        "{reply:?}"
    );
    assert!(calendar_stored(test, owner, calendar).await);
    assert_eq!(uid_copies(test, owner, INVITED).await, 1);
    assert_eq!(uid_copies(test, owner, LATE).await, 1);
    wait_for_queue(test).await;
    assert_eq!(sink().count_to(OUTSIDE), 0, "the refused destroy mailed");
    // The fan-out ran before the refusal: key2's stranded item goes.
    delete_new_items(test, pair, &start).await;

    destroy(pair, &calendar_id).await;
    assert_eq!(uid_copies(test, owner, INVITED).await, 0);
    assert_eq!(uid_copies(test, owner, LATE).await, 0);
    wait_for_queue(test).await;
    sink().clear();
    delete_new_items(test, pair, &start).await;
}

/// PR #90 review RA-3: both child-list comparisons pass and the change-id
/// fence alone refuses. The destroy is parked after its second comparison,
/// immediately before its commit, while an event is written to another
/// calendar of the account (the child list does not change); the commit is
/// assigned a later change id than the fence expects.
async fn destroy_fence_lost_to_a_crossing_write(test: &TestServer, pair: &Pair) {
    const SLUG: &str = "jmapcal-destroy-crossed";
    const KEPT: &str = "jmapcal-cal-crossed";
    const CROSSING: &str = "jmapcal-cal-crossing";
    const CROSSING_DAV: &str = "jmapcal-cal-crossing-dav";
    let owner = pair.key_id;
    let calendar = make_calendar(test, &pair.key, &pair.dav, SLUG).await;
    let calendar_id = Id::from(calendar).to_string();
    put_event(test, &pair.key, &pair.dav, SLUG, KEPT, "kept").await;

    let parked = {
        let (key, calendar_id) = (pair.key.clone(), calendar_id.clone());
        HookParked::start(owner, set_calendar_delete_fence_pause, async move {
            calendar_set(
                &key,
                &key,
                json!({ "destroy": [&calendar_id], "onDestroyRemoveEvents": true }),
            )
            .await
        })
        .await
    };
    put_event(test, &pair.key, &pair.dav, "default", CROSSING, "crossing").await;
    let reply = parked.finish().await;
    assert_eq!(
        set_error(reply.not_destroyed(&calendar_id)),
        ("forbidden", Some(MODIFIED)),
        "{reply:?}"
    );
    assert!(calendar_stored(test, owner, calendar).await);
    assert_eq!(uid_copies(test, owner, KEPT).await, 1);

    // The same over CalDAV: the fence's `Busy` answers a bare 503, where a lost
    // assertion would answer 503 with `Retry-After` (`dav::request`), so the
    // header tells the two apart (PR #90 review, fix round 2).
    let parked = {
        let name = pair.key.name().to_string();
        HookParked::start(owner, set_calendar_delete_fence_pause, async move {
            HttpRequest::with_credentials(8899, &name, STRONG)
                .send_full(Method::DELETE, &format!("{HOME}{SLUG}/"), None, None)
                .await
        })
        .await
    };
    put_event(
        test,
        &pair.key,
        &pair.dav,
        "default",
        CROSSING_DAV,
        "crossing",
    )
    .await;
    let response = parked.finish().await;
    assert_eq!(response.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        response.header("Retry-After"),
        None,
        "the fence's refusal answered as a lost assertion"
    );
    assert!(calendar_stored(test, owner, calendar).await);
    assert_eq!(uid_copies(test, owner, KEPT).await, 1);

    for uid in [CROSSING, CROSSING_DAV] {
        pair.dav
            .request_with_headers(
                "DELETE",
                &format!("{HOME}default/{uid}.ics"),
                [NO_REPLY],
                "",
            )
            .await
            .with_status(StatusCode::NO_CONTENT);
    }
    destroy(pair, &calendar_id).await;
    assert_eq!(uid_copies(test, owner, KEPT).await, 0);
}

/// PR #90 review, fix round 1 (F4): a key calendar's delete past the size cap
/// is refused before the fan-out, on both protocols: no cancellation item for
/// the key attendee, nothing at the sink and no mail guard armed (no dropped
/// trace). With the cap back the same delete succeeds.
async fn size_refusal_before_any_cancellation(test: &TestServer, pair: &Pair) {
    const SLUG: &str = "jmapcal-destroy-large";
    const UID: &str = "jmapcal-cal-large";
    let owner = pair.key_id;
    let start = inbox_ids(test, pair.key2_id).await;
    let calendar = make_calendar(test, &pair.key, &pair.dav, SLUG).await;
    let calendar_id = Id::from(calendar).to_string();
    put_invite(pair, SLUG, UID).await;
    wait_for_queue(test).await;
    sink().clear();
    let before = inbox_ids(test, pair.key2_id).await;

    let traced = Traced::start(&[EventType::Calendar(CalendarEvent::ItipMessageError)]);
    let cap = CommitBytesOverride::new(owner, 1);
    let reply = calendar_set(
        &pair.key,
        &pair.key,
        json!({ "destroy": [&calendar_id], "onDestroyRemoveEvents": true }),
    )
    .await;
    let response = HttpRequest::with_credentials(8899, pair.key.name(), STRONG)
        .send_full(Method::DELETE, &format!("{HOME}{SLUG}/"), None, None)
        .await;
    drop(cap);
    assert_eq!(
        set_error(reply.not_destroyed(&calendar_id)),
        ("forbidden", Some(TOO_MANY)),
        "{reply:?}"
    );
    assert_eq!(response.status, StatusCode::FORBIDDEN);
    assert!(calendar_stored(test, owner, calendar).await);
    assert_eq!(uid_copies(test, owner, UID).await, 1);
    assert_eq!(
        inbox_ids(test, pair.key2_id).await,
        before,
        "a cancellation reached key2"
    );
    wait_for_queue(test).await;
    assert!(sink().messages().is_empty(), "mail after a refused destroy");
    assert!(
        !traced
            .finish()
            .await
            .iter()
            .any(|event| event.details == ZA_IMIP_DROPPED
                && event.account_id == Some(owner as u64)),
        "a mail guard was armed"
    );

    destroy(pair, &calendar_id).await;
    assert_eq!(uid_copies(test, owner, UID).await, 0);
    wait_for_queue(test).await;
    sink().clear();
    delete_new_items(test, pair, &start).await;
}

/// PR #90 second review C4633314478: a child listed by the method's snapshot
/// that leaves the calendar before its archive is read, and comes back before
/// the first comparison, gets no write and no assertion in the batch; the
/// delete is refused (`Busy`, the "modified" text) and leaves the event in the
/// calendar. `Calendar/set` destroys X then A: parked in X's fan-out, E moves
/// from A to B; parked after A's build, E moves back.
async fn child_moved_out_and_back_refused(test: &TestServer, pair: &Pair) {
    const X: &str = "jmapcal-destroy-moved-x";
    const A: &str = "jmapcal-destroy-moved-a";
    const B: &str = "jmapcal-destroy-moved-b";
    const INVITE: &str = "jmapcal-cal-moved-invite";
    const E: &str = "jmapcal-cal-moved";
    let owner = pair.key_id;
    let start = inbox_ids(test, pair.key2_id).await;
    let x = Id::from(make_calendar(test, &pair.key, &pair.dav, X).await).to_string();
    let a = make_calendar(test, &pair.key, &pair.dav, A).await;
    let a_id = Id::from(a).to_string();
    make_calendar(test, &pair.key, &pair.dav, B).await;
    put_invite(pair, X, INVITE).await;
    put_event(test, &pair.key, &pair.dav, A, E, "moved").await;
    wait_for_queue(test).await;
    sink().clear();
    let moved = |from: &str, to: &str| {
        (
            format!("{HOME}{from}/{E}.ics"),
            format!("{HOME}{to}/{E}.ics"),
        )
    };

    let parked = {
        let (key, x, a_id) = (pair.key.clone(), x.clone(), a_id.clone());
        HookParked::start(pair.key2_id, set_fan_out_pause, async move {
            calendar_set_parked(
                &key,
                json!({ "destroy": [&x, &a_id], "onDestroyRemoveEvents": true }),
            )
            .await
        })
        .await
    };
    let (from, to) = moved(A, B);
    pair.dav
        .request_with_headers("MOVE", &from, [("destination", to.as_str())], "")
        .await
        .with_status(StatusCode::CREATED);
    // The rest of X's destroy (its comparison, commit and mail) and A's build:
    // longer than reaching a pause, so a loaded host gets 30 seconds. The relay
    // bounds the case: the parked call's client lives 60 seconds from its POST.
    let built = parked
        .relay(
            owner,
            set_calendar_delete_built_pause,
            Duration::from_secs(30),
        )
        .await;
    let (from, to) = moved(B, A);
    pair.dav
        .request_with_headers("MOVE", &from, [("destination", to.as_str())], "")
        .await
        .with_status(StatusCode::CREATED);
    drop(built);
    let reply = parked.finish().await;

    assert_eq!(
        reply.destroyed().collect::<Vec<_>>(),
        [x.as_str()],
        "{reply:?}"
    );
    assert_eq!(
        set_error(reply.not_destroyed(&a_id)),
        ("forbidden", Some(MODIFIED)),
        "{reply:?}"
    );
    assert!(calendar_stored(test, owner, a).await);
    assert_eq!(uid_copies(test, owner, E).await, 1);
    pair.dav
        .request("GET", &format!("{HOME}{A}/{E}.ics"), "")
        .await
        .with_status(StatusCode::OK);

    destroy(pair, &a_id).await;
    assert_eq!(uid_copies(test, owner, E).await, 0);
    assert!(!calendar_stored(test, owner, a).await);
    dav_delete(pair, B).await;
    wait_for_queue(test).await;
    sink().clear();
    delete_new_items(test, pair, &start).await;
}

/// The parents of a stored event's names, sorted.
async fn name_parents(test: &TestServer, owner: u32, document_id: u32) -> Vec<u32> {
    let mut parents = stored_event(test, owner, document_id)
        .await
        .za_event()
        .meta
        .names
        .iter()
        .map(|name| name.parent_id)
        .collect::<Vec<_>>();
    parents.sort_unstable();
    parents
}

/// Adds a second name of `document_id` under `parent_id`, at store level.
async fn plant_name(test: &TestServer, owner: u32, document_id: u32, parent_id: u32, name: &str) {
    let stored = stored_event(test, owner, document_id).await;
    let mut event = stored.za_event();
    event.meta.names.push(common::DavName {
        name: name.into(),
        parent_id,
    });
    write_stored_event(test, owner, document_id, &stored, event).await;
}

/// PR #90 second review C4633314492: a COPY of an event onto another event's
/// name in the same calendar is refused with `no-uid-conflict`, as upstream
/// refuses it for an ordinary account (a name the path index hides is not seen
/// by the check).
async fn same_calendar_copy_refused(test: &TestServer, pair: &Pair) {
    const SLUG: &str = "jmapcal-copy-same";
    const ONE: &str = "jmapcal-cal-copy-one";
    const TWO: &str = "jmapcal-cal-copy-two";
    let owner = pair.key_id;
    make_calendar(test, &pair.key, &pair.dav, SLUG).await;
    let one = put_event(test, &pair.key, &pair.dav, SLUG, ONE, ONE).await;
    put_event(test, &pair.key, &pair.dav, SLUG, TWO, TWO).await;
    let before = stored_event(test, owner, one).await.meta;
    let response = pair
        .dav
        .request_with_headers(
            "COPY",
            &format!("{HOME}{SLUG}/{ONE}.ics"),
            [("destination", format!("{HOME}{SLUG}/{TWO}.ics").as_str())],
            "",
        )
        .await
        .with_status(StatusCode::FORBIDDEN);
    let body = response.body.as_ref().cloned().unwrap_or_default();
    assert!(body.contains("no-uid-conflict"), "{body}");
    assert!(
        stored_event(test, owner, one).await.meta.as_bytes() == before.as_bytes(),
        "same_calendar_copy_refused: the copied event's archive changed"
    );
    let body = pair
        .dav
        .request("GET", &format!("{HOME}{SLUG}/{TWO}.ics"), "")
        .await
        .with_status(StatusCode::OK)
        .body
        .as_ref()
        .cloned()
        .unwrap_or_default();
    assert!(body.contains(&format!("UID:{TWO}")), "{body}");
    dav_delete(pair, SLUG).await;
}

/// PR #90 second review C4633314492: a calendar's delete removes every name an
/// event has under it. Two names under the deleted calendar (planted at store
/// level): the event is deleted, over JMAP and over a CalDAV collection DELETE.
/// With a third name under another calendar, the event keeps exactly that one.
async fn delete_removes_every_name(test: &TestServer, pair: &Pair) {
    const TWICE: &str = "jmapcal-destroy-twice";
    const TWICE_DAV: &str = "jmapcal-destroy-twice-dav";
    const KEPT: &str = "jmapcal-destroy-twice-kept";
    let owner = pair.key_id;
    for (slug, uid, over_jmap) in [
        (TWICE, "jmapcal-cal-twice", true),
        (TWICE_DAV, "jmapcal-cal-twice-dav", false),
    ] {
        let calendar = make_calendar(test, &pair.key, &pair.dav, slug).await;
        let event = put_event(test, &pair.key, &pair.dav, slug, uid, uid).await;
        plant_name(test, owner, event, calendar, "second.ics").await;
        assert_eq!(name_parents(test, owner, event).await, [calendar, calendar]);
        if over_jmap {
            destroy(pair, &Id::from(calendar).to_string()).await;
        } else {
            dav_delete(pair, slug).await;
        }
        assert_eq!(uid_copies(test, owner, uid).await, 0, "{slug}");
        assert!(!calendar_stored(test, owner, calendar).await, "{slug}");
    }

    let uid = "jmapcal-cal-twice-kept";
    let calendar = make_calendar(test, &pair.key, &pair.dav, TWICE).await;
    let kept = make_calendar(test, &pair.key, &pair.dav, KEPT).await;
    let event = put_event(test, &pair.key, &pair.dav, TWICE, uid, uid).await;
    plant_name(test, owner, event, calendar, "second.ics").await;
    plant_name(test, owner, event, kept, "kept.ics").await;
    destroy(pair, &Id::from(calendar).to_string()).await;
    assert_eq!(uid_copies(test, owner, uid).await, 1);
    assert_eq!(name_parents(test, owner, event).await, [kept]);
    pair.dav
        .request("GET", &format!("{HOME}{KEPT}/kept.ics"), "")
        .await
        .with_status(StatusCode::OK);
    dav_delete(pair, KEPT).await;
    assert_eq!(uid_copies(test, owner, uid).await, 0);
}

/// Model two sealed events left at one href by a historical writer.
async fn plant_shadowed_events(
    test: &TestServer,
    owner: u32,
    calendar: &str,
    name: &str,
    uids: [&str; 2],
) {
    let pairs = TokenPairs::new();
    for uid in uids {
        plant_sealed_event(
            test,
            owner,
            calendar,
            name,
            &event_ics(uid, uid),
            STRONG,
            &pairs,
        )
        .await;
    }
    for uid in uids {
        assert_eq!(uid_copies(test, owner, uid).await, 1, "{uid}");
    }
}

/// PR #90 second review C4633314503: two stored documents at one href show
/// as one in the path index. Calendar deletion reads the stored membership
/// and removes both through JMAP and CalDAV.
async fn delete_reaches_a_shadowed_document(test: &TestServer, pair: &Pair) {
    let owner = pair.key_id;
    for (slug, uids, over_jmap) in [
        (
            "jmapcal-destroy-shadowed",
            ["jmapcal-cal-shadow-1", "jmapcal-cal-shadow-2"],
            true,
        ),
        (
            "jmapcal-destroy-shadowed-dav",
            ["jmapcal-cal-shadow-dav-1", "jmapcal-cal-shadow-dav-2"],
            false,
        ),
    ] {
        let calendar = make_calendar(test, &pair.key, &pair.dav, slug).await;
        plant_shadowed_events(test, owner, slug, "shadowed.ics", uids).await;
        let resources = test
            .server
            .fetch_groupware_resources(owner, owner, SyncCollection::Calendar)
            .await
            .unwrap();
        assert_eq!(
            resources.children_ids(calendar).count(),
            1,
            "{slug}: the path index shows one document"
        );
        if over_jmap {
            destroy(pair, &Id::from(calendar).to_string()).await;
        } else {
            dav_delete(pair, slug).await;
        }
        for uid in uids {
            assert_eq!(uid_copies(test, owner, uid).await, 0, "{uid}");
        }
        assert!(!calendar_stored(test, owner, calendar).await, "{slug}");
    }
}

/// PR #90 second review RC-1: `onDestroyRemoveEvents` is decided from the
/// members the delete removes. Two documents at one href, then a CalDAV DELETE
/// of the href, which removes the document the path index lists: the other is
/// hidden from the index. A destroy without the flag answers
/// `calendarHasEvent` and keeps the calendar and the event; with the flag both go.
async fn remove_events_flag_sees_a_hidden_document(test: &TestServer, pair: &Pair) {
    const SLUG: &str = "jmapcal-destroy-hidden";
    const UIDS: [&str; 2] = ["jmapcal-cal-hidden-1", "jmapcal-cal-hidden-2"];
    let owner = pair.key_id;
    let calendar = make_calendar(test, &pair.key, &pair.dav, SLUG).await;
    let calendar_id = Id::from(calendar).to_string();
    let href = format!("{HOME}{SLUG}/hidden.ics");
    plant_shadowed_events(test, owner, SLUG, "hidden.ics", UIDS).await;
    pair.dav
        .request_with_headers("DELETE", &href, [NO_REPLY], "")
        .await
        .with_status(StatusCode::NO_CONTENT);
    let mut remaining = Vec::new();
    for uid in UIDS {
        if uid_copies(test, owner, uid).await == 1 {
            remaining.push(uid);
        }
    }
    let [hidden] = remaining[..] else {
        panic!("expected one remaining document: {remaining:?}");
    };
    let resources = test
        .server
        .fetch_groupware_resources(owner, owner, SyncCollection::Calendar)
        .await
        .unwrap();
    assert_eq!(
        resources.children_ids(calendar).count(),
        0,
        "the path index lists the remaining document"
    );

    let reply = calendar_set(&pair.key, &pair.key, json!({ "destroy": [&calendar_id] })).await;
    assert_eq!(
        set_error(reply.not_destroyed(&calendar_id)).0,
        "calendarHasEvent",
        "{reply:?}"
    );
    assert!(calendar_stored(test, owner, calendar).await);
    assert_eq!(uid_copies(test, owner, hidden).await, 1);

    destroy(pair, &calendar_id).await;
    assert!(!calendar_stored(test, owner, calendar).await);
    assert_eq!(uid_copies(test, owner, hidden).await, 0);
}

/// Upstream's refusal of a non-empty calendar stays, and sends nothing.
async fn destroy_non_empty_without_flag_refused(test: &TestServer, pair: &Pair) {
    const KEPT: &str = "jmapcal-destroy-kept";
    const UID: &str = "jmapcal-cal-destroy-k";
    let start = inbox_ids(test, pair.key2_id).await;
    let id = Id::from(make_calendar(test, &pair.key, &pair.dav, KEPT).await).to_string();
    put_invite(pair, KEPT, UID).await;
    wait_for_queue(test).await;
    sink().clear();
    let before = inbox_ids(test, pair.key2_id).await;

    let reply = calendar_set(&pair.key, &pair.key, json!({ "destroy": [&id] })).await;
    assert_eq!(
        set_error(reply.not_destroyed(&id)).0,
        "calendarHasEvent",
        "{reply:?}"
    );
    assert_eq!(uid_copies(test, pair.key_id, UID).await, 1);
    wait_for_queue(test).await;
    assert_eq!(inbox_ids(test, pair.key2_id).await, before, "key2's items");
    assert!(sink().messages().is_empty(), "mail after a refused destroy");
    dav_delete(pair, KEPT).await;
    delete_new_items(test, pair, &start).await;
}

/// A grantee cannot destroy a shared calendar, as on CalDAV.
async fn grantee_destroy_refused(test: &TestServer, pair: &Pair) {
    const SHARED: &str = "jmapcal-grantee-destroy";
    make_calendar(test, &pair.key, &pair.dav, SHARED).await;
    share(test, &pair.key, &pair.key2, pair.key2_id, SHARED, "edit").await;
    let id = calendar_named(&pair.key, &pair.key, SHARED).await;
    let reply = calendar_set(
        &pair.key2,
        &pair.key,
        json!({ "destroy": [&id], "onDestroyRemoveEvents": true }),
    )
    .await;
    assert_eq!(
        set_error(reply.not_destroyed(&id)).0,
        "forbidden",
        "{reply:?}"
    );
    assert!(listed(&calendar_get(&pair.key, &pair.key).await, &id));
    assert!(listed(&calendar_get(&pair.key2, &pair.key).await, &id));
    dav_delete(pair, SHARED).await;
}

async fn the_default(pair: &Pair) -> String {
    let reply = calendar_get(&pair.key, &pair.key).await;
    let defaults = reply
        .list()
        .iter()
        .filter(|entry| entry["isDefault"] == true)
        .map(|entry| entry["id"].as_str().unwrap().to_string())
        .collect::<Vec<_>>();
    let [id] = defaults.as_slice() else {
        panic!("Expected exactly one default: {reply:?}");
    };
    id.clone()
}

/// Spec 6.7: `onSuccessSetIsDefault` writes the default calendar id.
async fn on_success_set_is_default(test: &TestServer, pair: &Pair) {
    let former = the_default(pair).await;

    let reply = calendar_set(
        &pair.key,
        &pair.key,
        json!({
            "create": { "i0": { "name": "jmapcal-default" } },
            "onSuccessSetIsDefault": "#i0",
        }),
    )
    .await;
    assert_eq!(reply.created(0)["isDefault"], true, "{reply:?}");
    let created = reply.created_id(0).to_string();
    assert_eq!(the_default(pair).await, created);
    assert_eq!(
        stored_default(test, pair.key_id).await,
        Some(document_id(&created))
    );

    let reply = calendar_set(
        &pair.key,
        &pair.key,
        json!({
            "create": { "i0": { "color": "#000000" } },
            "onSuccessSetIsDefault": &former,
        }),
    )
    .await;
    reply.not_created(0);
    assert_eq!(the_default(pair).await, created);
    assert_eq!(
        stored_default(test, pair.key_id).await,
        Some(document_id(&created))
    );

    let reply = calendar_set(
        &pair.key,
        &pair.key,
        json!({ "onSuccessSetIsDefault": &former }),
    )
    .await;
    assert_eq!(reply.error_type_at(0), None, "{reply:?}");
    assert_eq!(the_default(pair).await, former);
    assert_eq!(
        stored_default(test, pair.key_id).await,
        Some(document_id(&former))
    );
    destroy(pair, &created).await;
}

/// `Calendar/changes` of `owner`'s account from `since`, as `caller` reads it.
async fn calendar_changes(caller: &Account, owner: &Account, since: &str) -> JmapResponse {
    let reply = caller
        .jmap_method_call(
            "Calendar/changes",
            json!({ "accountId": owner.id_string(), "sinceState": since }),
        )
        .await;
    assert_eq!(method_error(&reply), None, "{reply:?}");
    reply
}

/// The created, updated and destroyed ids of a `/changes` answer, each sorted.
fn changed(reply: &JmapResponse) -> [Vec<String>; 3] {
    ["created", "updated", "destroyed"].map(|kind| {
        let mut ids = reply
            .pointer(&format!("/methodResponses/0/1/{kind}"))
            .and_then(Value::as_array)
            .unwrap_or_else(|| panic!("no {kind} list: {reply:?}"))
            .iter()
            .map(|id| id.as_str().unwrap().to_string())
            .collect::<Vec<_>>();
        ids.sort();
        ids
    })
}

fn sorted(ids: &[&str]) -> Vec<String> {
    let mut ids = ids.iter().map(|id| id.to_string()).collect::<Vec<_>>();
    ids.sort();
    ids
}

fn old_state(reply: &JmapResponse) -> String {
    reply
        .pointer("/methodResponses/0/1/oldState")
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("no oldState: {reply:?}"))
        .to_string()
}

/// External review F3 (upstream 1.2.2's rule, `calendar/set.rs`): a default
/// switch logs a container update for the new and the previous default, in
/// the commit that writes the default, so `newState` moves and
/// `Calendar/changes` lists both. A previous default destroyed by the same
/// call is not listed as updated; a repeated selection writes nothing.
async fn default_switch_is_logged(test: &TestServer, pair: &Pair) {
    const SLUG: &str = "jmapcal-default-switch";
    let former = the_default(pair).await;
    let switched = Id::from(make_calendar(test, &pair.key, &pair.dav, SLUG).await).to_string();
    share(test, &pair.key, &pair.key2, pair.key2_id, SLUG, "view").await;
    // An item change after the grant, so the grantee's exact state lies past
    // its sharing boundary (`ZaSyncBoundary::refuses` refuses a state at it).
    put_event(
        test,
        &pair.key,
        &pair.dav,
        SLUG,
        "jmapcal-cal-default-switch",
        "jmapcal default switch",
    )
    .await;
    let owner_state = calendar_get(&pair.key, &pair.key).await.state().to_string();
    let grantee_state = calendar_get(&pair.key2, &pair.key)
        .await
        .state()
        .to_string();

    // A switch with `onSuccessSetIsDefault` alone.
    let reply = calendar_set(
        &pair.key,
        &pair.key,
        json!({ "onSuccessSetIsDefault": &switched }),
    )
    .await;
    assert_eq!(reply.error_type_at(0), None, "{reply:?}");
    assert_eq!(the_default(pair).await, switched);
    let new_state = reply.new_state().to_string();
    assert_ne!(new_state, old_state(&reply), "the switch kept the state");
    let changes = calendar_changes(&pair.key, &pair.key, &owner_state).await;
    assert_eq!(
        changed(&changes),
        [Vec::<String>::new(), sorted(&[&former, &switched]), vec![]],
        "the switch's changes: {changes:?}"
    );
    assert_eq!(changes.new_state(), new_state, "{changes:?}");
    // The grantee's sync crosses no sharing boundary: it sees the shared
    // calendar updated. The calendar it cannot read comes, as upstream's
    // filter gives a non-owner every change it may not see, as a
    // destroyed id (spec 6.8's inherited rule, an id only).
    let changes = calendar_changes(&pair.key2, &pair.key, &grantee_state).await;
    assert_eq!(
        changed(&changes),
        [
            Vec::<String>::new(),
            vec![switched.clone()],
            vec![former.clone()]
        ],
        "the grantee's changes: {changes:?}"
    );

    // A repeated selection changes nothing.
    let reply = calendar_set(
        &pair.key,
        &pair.key,
        json!({ "onSuccessSetIsDefault": &switched }),
    )
    .await;
    assert_eq!(reply.error_type_at(0), None, "{reply:?}");
    assert_eq!(reply.new_state(), new_state, "{reply:?}");
    assert_eq!(old_state(&reply), new_state, "{reply:?}");
    let changes = calendar_changes(&pair.key, &pair.key, &new_state).await;
    assert_eq!(
        changed(&changes),
        [Vec::<String>::new(), vec![], vec![]],
        "{changes:?}"
    );
    assert_eq!(changes.new_state(), new_state, "{changes:?}");

    // A switch in the same call as a create lists the previous default.
    let reply = calendar_set(
        &pair.key,
        &pair.key,
        json!({
            "create": { "i0": { "name": "jmapcal-default-new" } },
            "onSuccessSetIsDefault": "#i0",
        }),
    )
    .await;
    assert_eq!(reply.created(0)["isDefault"], true, "{reply:?}");
    let created = reply.created_id(0).to_string();
    let created_state = reply.new_state().to_string();
    let changes = calendar_changes(&pair.key, &pair.key, &new_state).await;
    assert_eq!(
        changed(&changes),
        [vec![created.clone()], vec![switched.clone()], vec![]],
        "the create's changes: {changes:?}"
    );
    assert_eq!(changes.new_state(), created_state, "{changes:?}");

    // A switch in the same call as the destroy of the previous default does
    // not list it as updated.
    let reply = calendar_set(
        &pair.key,
        &pair.key,
        json!({
            "destroy": [&created],
            "onDestroyRemoveEvents": true,
            "onSuccessSetIsDefault": &former,
        }),
    )
    .await;
    assert_eq!(
        reply.destroyed().collect::<Vec<_>>(),
        [&created],
        "{reply:?}"
    );
    assert_eq!(the_default(pair).await, former);
    let destroyed_state = reply.new_state().to_string();
    assert_ne!(destroyed_state, created_state, "{reply:?}");
    let changes = calendar_changes(&pair.key, &pair.key, &created_state).await;
    assert_eq!(
        changed(&changes),
        [
            Vec::<String>::new(),
            vec![former.clone()],
            vec![created.clone()]
        ],
        "the destroy's changes: {changes:?}"
    );
    assert_eq!(changes.new_state(), destroyed_state, "{changes:?}");

    default_switch_windows(test, pair, &former, &switched).await;

    dav_delete(pair, SLUG).await;
}

/// The ids of `reply`'s calendars, a `Calendar/get`, as document ids.
fn calendar_ids(reply: &JmapResponse) -> Vec<u32> {
    reply
        .list()
        .iter()
        .filter_map(|entry| entry["id"].as_str().map(document_id))
        .collect()
}

/// External review S1. Whether a destroy in the same call moved the default
/// is decided by what that destroy's own transaction read
/// (`ZaDeleted::moved_default`), not by a read at the call's head, on an
/// account of its own (`jmapcal-calendars-default`), whose calendars are
/// `s` (the lowest), `a` and `x`.
///
/// - The review's scenario: the stored default is `x`; a call destroys `a`
///   and selects `s`, held after its delete is built
///   (`CALENDAR_DELETE_BUILT_PAUSE`) while another call switches the default
///   to `a`. The destroy clears the stored `a`, so the held call writes `s`
///   although the fallback already names it, and a sync from the state after
///   the switch lists `s` as updated and `a` as destroyed, as upstream does
///   in either serial order.
/// - With no stored id, a destroy of the lowest calendar `s` (the fallback
///   default) and a selection of the next lowest calendar `next`, which the
///   fallback names once `s` is gone, writes and logs `next`: the destroy
///   reports that it moved the fallback (`za_reset_default`), so the no-op
///   rule does not fire.
async fn default_follows_the_destroy(test: &mut TestServer) {
    let (key, owner) = key_account(test, "calendars-default", user_permissions()).await;
    let key = &key;
    // A first read, so a default calendar the server creates lazily exists
    // before the module's own calendars.
    calendar_get(key, key).await;
    let reply = calendar_set(
        key,
        key,
        json!({
            "create": {
                "i0": { "name": "jmapcal-default-s" },
                "i1": { "name": "jmapcal-default-a" },
                "i2": { "name": "jmapcal-default-x" },
            },
        }),
    )
    .await;
    let mut created = (0..3)
        .map(|index| reply.created_id(index).document_id())
        .collect::<Vec<_>>();
    created.sort_unstable();
    let [_, a, x] = created[..] else {
        unreachable!()
    };
    let s = calendar_ids(&calendar_get(key, key).await)
        .into_iter()
        .min()
        .unwrap();
    let (s_id, a_id, x_id) = (
        Id::from(s).to_string(),
        Id::from(a).to_string(),
        Id::from(x).to_string(),
    );

    // The review's scenario.
    set_stored_default(test, owner, Some(x)).await;
    let parked = {
        let (key, a_id, s_id) = (key.clone(), a_id.clone(), s_id.clone());
        HookParked::start(owner, set_calendar_delete_built_pause, async move {
            calendar_set(
                &key,
                &key,
                json!({ "destroy": [a_id], "onSuccessSetIsDefault": s_id }),
            )
            .await
        })
        .await
    };
    let concurrent = calendar_set(key, key, json!({ "onSuccessSetIsDefault": &a_id })).await;
    assert_eq!(concurrent.error_type_at(0), None, "{concurrent:?}");
    assert_eq!(stored_default(test, owner).await, Some(a));
    let switched_state = concurrent.new_state().to_string();
    let reply = parked.finish().await;
    assert_eq!(reply.error_type_at(0), None, "{reply:?}");
    assert_eq!(reply.destroyed().collect::<Vec<_>>(), [&a_id], "{reply:?}");
    let changes = calendar_changes(key, key, &switched_state).await;
    assert_eq!(
        changed(&changes),
        [Vec::<String>::new(), vec![s_id.clone()], vec![a_id.clone()]],
        "the changes after the concurrent switch: {changes:?}"
    );
    assert_eq!(changes.new_state(), reply.new_state(), "{changes:?}");
    assert_eq!(stored_default(test, owner).await, Some(s));
    let after = calendar_get(key, key).await;
    assert_eq!(
        is_default(&after, &s_id, &x_id),
        (json!(true), json!(false)),
        "{after:?}"
    );

    // No stored id: the destroy of the lowest calendar moves the fallback to
    // the next lowest, which the call selects.
    set_stored_default(test, owner, None).await;
    let before = calendar_get(key, key).await;
    let next = calendar_ids(&before)
        .into_iter()
        .filter(|id| *id != s)
        .min()
        .unwrap();
    let next_id = Id::from(next).to_string();
    assert_eq!(
        is_default(&before, &s_id, &next_id),
        (json!(true), json!(false)),
        "{before:?}"
    );
    let before_state = before.state().to_string();
    let reply = calendar_set(
        key,
        key,
        json!({ "destroy": [&s_id], "onSuccessSetIsDefault": &next_id }),
    )
    .await;
    assert_eq!(reply.error_type_at(0), None, "{reply:?}");
    assert_eq!(reply.destroyed().collect::<Vec<_>>(), [&s_id], "{reply:?}");
    let changes = calendar_changes(key, key, &before_state).await;
    assert_eq!(
        changed(&changes),
        [
            Vec::<String>::new(),
            vec![next_id.clone()],
            vec![s_id.clone()]
        ],
        "the changes after the fallback's destroy: {changes:?}"
    );
    assert_eq!(changes.new_state(), reply.new_state(), "{changes:?}");
    assert_eq!(stored_default(test, owner).await, Some(next));
}

/// `default`'s and `other`'s `isDefault` in `reply`, a `Calendar/get`.
fn is_default(reply: &JmapResponse, default: &str, other: &str) -> (Value, Value) {
    let flag = |id: &str| {
        reply
            .list()
            .iter()
            .find(|entry| entry["id"] == id)
            .unwrap_or_else(|| panic!("no calendar {id}: {reply:?}"))["isDefault"]
            .clone()
    };
    (flag(default), flag(other))
}

/// External review F3, second round. Each object of a key account's
/// `Calendar/set` commits on its own (D3), so a reader can run between the
/// objects' commits and the default write (`CALENDAR_DEFAULT_WRITE_PAUSE`
/// holds the call there).
///
/// - Create and select, read in between: the reader sees the new calendar
///   as not the default; its `Calendar/changes` afterwards lists both the
///   old and the new default as updated, and `get` shows the new default.
/// - A concurrent switch to `switched` in that window: the held call reads
///   the effective previous default at its write, so a sync from the state
///   after that switch lists `switched` and the held call's new default.
/// - Whole-branch review B3: a destroy of the selected calendar by another
///   call in that window. The held call's write asserts the selected
///   calendar's archive, so it fails every attempt and the stored default
///   stays `former`, never naming the destroyed calendar.
///
/// The default is `former` at the start and at the end.
async fn default_switch_windows(test: &TestServer, pair: &Pair, former: &str, switched: &str) {
    assert_eq!(the_default(pair).await, former);

    // Create and select, with a `Calendar/get` between the create's commit
    // and the default write.
    let parked = {
        let key = pair.key.clone();
        HookParked::start(pair.key_id, set_calendar_default_write_pause, async move {
            calendar_set(
                &key,
                &key,
                json!({
                    "create": { "i0": { "name": "jmapcal-default-window" } },
                    "onSuccessSetIsDefault": "#i0",
                }),
            )
            .await
        })
        .await
    };
    let between = calendar_get(&pair.key, &pair.key).await;
    let created =
        between
            .list()
            .iter()
            .find(|entry| entry["name"] == "jmapcal-default-window")
            .unwrap_or_else(|| panic!("the create did not commit before the default: {between:?}"))
            ["id"]
            .as_str()
            .unwrap()
            .to_string();
    assert_eq!(
        is_default(&between, former, &created),
        (json!(true), json!(false)),
        "the reader between the commits: {between:?}"
    );
    let between_state = between.state().to_string();
    let reply = parked.finish().await;
    assert_eq!(reply.created_id(0).to_string(), created, "{reply:?}");
    assert_eq!(reply.created(0)["isDefault"], true, "{reply:?}");
    assert_eq!(the_default(pair).await, created);
    let changes = calendar_changes(&pair.key, &pair.key, &between_state).await;
    assert_eq!(
        changed(&changes),
        [Vec::<String>::new(), sorted(&[former, &created]), vec![]],
        "the changes after the reader's state: {changes:?}"
    );
    assert_eq!(changes.new_state(), reply.new_state(), "{changes:?}");
    let after = calendar_get(&pair.key, &pair.key).await;
    assert_eq!(
        is_default(&after, &created, former),
        (json!(true), json!(false)),
        "{after:?}"
    );

    // A switch to `switched` by another call while this one waits before
    // its default write.
    let parked = {
        let (key, former) = (pair.key.clone(), former.to_string());
        HookParked::start(pair.key_id, set_calendar_default_write_pause, async move {
            calendar_set(&key, &key, json!({ "onSuccessSetIsDefault": former })).await
        })
        .await
    };
    let concurrent = calendar_set(
        &pair.key,
        &pair.key,
        json!({ "onSuccessSetIsDefault": switched }),
    )
    .await;
    assert_eq!(concurrent.error_type_at(0), None, "{concurrent:?}");
    let switched_state = concurrent.new_state().to_string();
    assert_eq!(the_default(pair).await, switched);
    let reply = parked.finish().await;
    assert_eq!(reply.error_type_at(0), None, "{reply:?}");
    assert_eq!(the_default(pair).await, former);
    let changes = calendar_changes(&pair.key, &pair.key, &switched_state).await;
    assert_eq!(
        changed(&changes),
        [Vec::<String>::new(), sorted(&[switched, former]), vec![]],
        "the changes after the concurrent switch: {changes:?}"
    );
    assert_eq!(changes.new_state(), reply.new_state(), "{changes:?}");

    // The selected calendar destroyed by another call while this one waits
    // before its default write.
    let reply = calendar_set(
        &pair.key,
        &pair.key,
        json!({ "create": { "i0": { "name": "jmapcal-default-doomed" } } }),
    )
    .await;
    let doomed = reply.created_id(0).to_string();
    let parked = {
        let (key, doomed) = (pair.key.clone(), doomed.clone());
        HookParked::start(pair.key_id, set_calendar_default_write_pause, async move {
            calendar_set(&key, &key, json!({ "onSuccessSetIsDefault": doomed })).await
        })
        .await
    };
    destroy(pair, &doomed).await;
    let reply = parked.finish().await;
    assert_eq!(reply.error_type_at(0), None, "{reply:?}");
    assert_eq!(
        stored_default(test, pair.key_id).await,
        Some(document_id(former)),
        "the default names the destroyed calendar"
    );
    assert_eq!(the_default(pair).await, former);

    destroy(pair, &created).await;
}

/// Spec 6.11: `shareWith` is refused, as a property or a patch pointer.
async fn share_with_refused(test: &TestServer, pair: &Pair) {
    const TARGET: &str = "jmapcal-share";
    let key2 = pair.key2.id_string().to_string();
    let grant = json!({ &key2: { "mayReadItems": true } });
    let reply = calendar_set(
        &pair.key,
        &pair.key,
        json!({ "create": { "i0": { "name": TARGET, "shareWith": grant } } }),
    )
    .await;
    assert_eq!(
        set_error(reply.not_created(0)),
        ("forbidden", Some(SHARE_TEXT)),
        "{reply:?}"
    );

    let document_id = make_calendar(test, &pair.key, &pair.dav, TARGET).await;
    let id = Id::from(document_id).to_string();
    for update in [
        json!({ "shareWith": grant }),
        json!({ format!("shareWith/{key2}"): { "mayReadItems": true } }),
    ] {
        let reply = calendar_set(&pair.key, &pair.key, json!({ "update": { &id: update } })).await;
        assert_eq!(
            set_error(reply.not_updated(&id)),
            ("forbidden", Some(SHARE_TEXT)),
            "{reply:?}"
        );
    }
    assert!(
        stored(test, pair.key_id, document_id).await.acls.is_empty(),
        "share_with_refused: stored grants"
    );
    dav_delete(pair, TARGET).await;
}

/// D3: each object is its own commit.
async fn per_object_commits(pair: &Pair) {
    let reply = calendar_set(
        &pair.key,
        &pair.key,
        json!({ "create": {
            "i0": { "name": "jmapcal-first" },
            "i1": { "color": "#000000" },
        } }),
    )
    .await;
    let first = reply.created_id(0).to_string();
    assert_eq!(
        set_error(reply.not_created(1)).0,
        "invalidProperties",
        "{reply:?}"
    );
    let new_state = reply.new_state().to_string();
    let get = calendar_get(&pair.key, &pair.key).await;
    assert!(listed(&get, &first));
    assert_eq!(new_state, get.state());

    let reply = calendar_set(
        &pair.key,
        &pair.key,
        json!({ "create": { "i0": { "color": "#000000" } } }),
    )
    .await;
    reply.not_created(0);
    assert_eq!(
        reply.new_state(),
        reply.response_at(0)["oldState"].as_str().unwrap()
    );

    let missing = Id::from(1_000_000u32).to_string();
    let reply = calendar_set(
        &pair.key,
        &pair.key,
        json!({
            "create": { "i0": { "name": "jmapcal-second" } },
            "update": { &missing: { "name": "x" } },
            "destroy": [&first],
        }),
    )
    .await;
    let second = reply.created_id(0).to_string();
    reply.not_updated(&missing);
    assert_eq!(
        reply.destroyed().collect::<Vec<_>>(),
        [first.as_str()],
        "{reply:?}"
    );
    let get = calendar_get(&pair.key, &pair.key).await;
    assert!(listed(&get, &second) && !listed(&get, &first), "{get:?}");
    destroy(pair, &second).await;
}

/// 5.3 (D28): a store error on one object answers it and every later one.
async fn store_failure_stops_the_call(test: &TestServer, pair: &Pair) {
    let x = Id::from(make_calendar(test, &pair.key, &pair.dav, "jmapcal-fail-x").await).to_string();
    let y = Id::from(make_calendar(test, &pair.key, &pair.dav, "jmapcal-fail-y").await).to_string();
    let traced = Traced::start(trc::EventType::variants());
    set_delete_commit_fail_once(Some(pair.key_id));
    let reply = calendar_set(
        &pair.key,
        &pair.key,
        json!({
            "create": { "i0": { "name": "jmapcal-fail-new" } },
            "destroy": [&x, &y],
        }),
    )
    .await;
    set_delete_commit_fail_once(None);
    let events = traced.finish().await;

    // Spec 8, D28 (I §7.5): the store failure is traced as a fresh event of
    // its kind with the ids and the fixed reason, never as the original error.
    let x_id = u64::from(document_id(&x));
    assert!(
        events.iter().any(|event| {
            event.typ == EventType::Store(StoreEvent::UnexpectedError)
                && event.account_id == Some(u64::from(pair.key_id))
                && event.details == FAILURE_REASON
                && event.keys.iter().any(|(key, value)| {
                    *key == Key::DocumentId && matches!(value, trc::Value::UInt(id) if *id == x_id)
                })
        }),
        "store_failure_stops_the_call: no store-failure trace of the destroyed calendar"
    );
    assert!(
        !events.iter().any(|event| event.text.contains(HOOK_DETAILS)),
        "store_failure_stops_the_call: the original error was traced"
    );

    assert_eq!(method_error(&reply), None, "{reply:?}");
    let created = reply.created_id(0).to_string();
    for id in [&x, &y] {
        assert_eq!(
            set_error(reply.not_destroyed(id)),
            ("forbidden", Some(INCOMPLETE)),
            "{reply:?}"
        );
    }
    let new_state = reply.new_state().to_string();
    let get = calendar_get(&pair.key, &pair.key).await;
    assert!(listed(&get, &created) && listed(&get, &x) && listed(&get, &y));
    assert_eq!(new_state, get.state());
    for id in [&created, &x, &y] {
        destroy(pair, id).await;
    }
}

fn document_id(id: &str) -> u32 {
    id.parse::<Id>()
        .unwrap_or_else(|_| panic!("invalid id {id}"))
        .document_id()
}

/// A display alert, as JMAP writes one.
fn default_alert(offset: &str) -> Value {
    json!({
        "@type": "Alert",
        "action": "display",
        "trigger": { "@type": "OffsetTrigger", "relativeTo": "start", "offset": offset },
    })
}

/// Upstream's answers the key writer of `Calendar/set` gives with upstream's
/// texts: an update id that is malformed or also destroyed, a destroy of an id
/// that names no calendar, object metadata without its capability, a value
/// that cannot be set, a default alert id another calendar holds, and the
/// calendar count quota. Nothing of a refused object is stored.
async fn calendar_writer_answers(test: &TestServer, pair: &Pair) {
    const UNSUPPORTED: &str = "Metadata is not supported on this object.";
    const DUPLICATE: &str = "Default alert ids must be unique across all calendars in the account.";
    let (key, owner) = (&pair.key, pair.key_id);
    let reply = calendar_set(
        key,
        key,
        json!({ "create": {
            "i0": { "name": "jmapcal-writer-a", "defaultAlertsWithTime": { "jmapcal-t1": default_alert("-PT15M") } },
            "i1": { "name": "jmapcal-writer-b" },
        } }),
    )
    .await;
    let (a, b) = (
        reply.created_id(0).to_string(),
        reply.created_id(1).to_string(),
    );
    let before = calendar_entry(key, key, &b).await;

    // Ids: a malformed one, one also destroyed, one that names no calendar.
    let missing = Id::from(999_997u32).to_string();
    let reply = calendar_set(
        key,
        key,
        json!({
            "update": { "jmapcal-not-an-id!": { "name": "x" }, &a: { "name": "x" } },
            "destroy": [&a, &missing],
            "onDestroyRemoveEvents": true,
        }),
    )
    .await;
    assert_eq!(reply.error_type_at(0), None, "{reply:?}");
    assert_eq!(
        set_error(reply.not_updated("jmapcal-not-an-id!")).0,
        "notFound",
        "{reply:?}"
    );
    assert_eq!(
        set_error(reply.not_updated(&a)).0,
        "willDestroy",
        "{reply:?}"
    );
    assert_eq!(
        reply.destroyed().collect::<Vec<_>>(),
        [a.as_str()],
        "{reply:?}"
    );
    assert_eq!(
        set_error(reply.not_destroyed(&missing)).0,
        "notFound",
        "{reply:?}"
    );
    assert!(!listed(&calendar_get(key, key).await, &a));

    // Object metadata without its capability, and a value that cannot be set.
    let reply = calendar_set(
        key,
        key,
        json!({
            "create": { "i0": { "name": "jmapcal-writer-c", "metadata": { "example.com": { "note": "jmapcal canary" } } } },
            "update": { &b: { "metadata": { "example.com": { "note": "jmapcal canary" } } } },
        }),
    )
    .await;
    assert_eq!(
        set_error(reply.not_created(0)),
        ("invalidProperties", Some(UNSUPPORTED)),
        "{reply:?}"
    );
    assert_eq!(
        set_error(reply.not_updated(&b)),
        ("invalidProperties", Some(UNSUPPORTED)),
        "{reply:?}"
    );
    let reply = calendar_set(
        key,
        key,
        json!({ "update": { &b: { "color": "not a colour" } } }),
    )
    .await;
    assert_eq!(
        set_error(reply.not_updated(&b)),
        ("invalidProperties", Some("Field could not be set.")),
        "{reply:?}"
    );

    // A default alert id that another calendar of the account holds.
    let reply = calendar_set(
        key,
        key,
        json!({ "create": { "i0": {
            "name": "jmapcal-writer-d",
            "defaultAlertsWithTime": { "jmapcal-t2": default_alert("-PT5M") },
        } } }),
    )
    .await;
    let d = reply.created_id(0).to_string();
    let reply = calendar_set(
        key,
        key,
        json!({
            "create": { "i0": {
                "name": "jmapcal-writer-e",
                "defaultAlertsWithTime": { "jmapcal-t2": default_alert("-PT1H") },
            } },
            "update": { &b: { "defaultAlertsWithTime": { "jmapcal-t2": default_alert("-PT2H") } } },
        }),
    )
    .await;
    assert_eq!(
        set_error(reply.not_created(0)),
        ("invalidProperties", Some(DUPLICATE)),
        "{reply:?}"
    );
    assert_eq!(
        set_error(reply.not_updated(&b)),
        ("invalidProperties", Some(DUPLICATE)),
        "{reply:?}"
    );
    assert_eq!(calendar_entry(key, key, &b).await, before);

    // The calendar count quota.
    let admin = test.account("admin@example.com");
    admin
        .registry_update_object(
            ObjectType::Account,
            key.id(),
            json!({ Property::Quotas: { StorageQuota::MaxCalendars.as_str(): 1 } }),
        )
        .await;
    let reply = calendar_set(
        key,
        key,
        json!({ "create": { "i0": { "name": "jmapcal-writer-f" } } }),
    )
    .await;
    assert_eq!(
        set_error(reply.not_created(0)),
        (
            "overQuota",
            Some("There are too many calendars, please delete some before adding a new one.")
        ),
        "{reply:?}"
    );
    admin
        .registry_update_object(
            ObjectType::Account,
            key.id(),
            json!({ Property::Quotas: {} }),
        )
        .await;
    let names = calendar_get(key, key)
        .await
        .list()
        .iter()
        .filter_map(|entry| entry["name"].as_str().map(str::to_string))
        .collect::<Vec<_>>();
    for name in ["jmapcal-writer-c", "jmapcal-writer-e", "jmapcal-writer-f"] {
        assert!(
            !names.iter().any(|stored| stored == name),
            "{name} was stored"
        );
    }
    for id in [&b, &d] {
        destroy(pair, id).await;
    }
    assert!(!calendar_stored(test, owner, document_id(&b)).await);
}

/// A grantee's `Calendar/set` in the owner's account: an update of a calendar
/// not shared with it is `notFound`, an update of a calendar shared at
/// `view` is `forbidden`, and its `onSuccessSetIsDefault` leaves the owner's
/// default as it is. The owner's own request naming the current default
/// writes nothing.
async fn grantee_calendar_writes(test: &TestServer, pair: &Pair) {
    const VIEWED: &str = "jmapcal-grantee-viewed";
    make_calendar(test, &pair.key, &pair.dav, VIEWED).await;
    share(test, &pair.key, &pair.key2, pair.key2_id, VIEWED, "view").await;
    let viewed = calendar_named(&pair.key, &pair.key, VIEWED).await;
    let default = the_default(pair).await;
    let stored = stored_default(test, pair.key_id).await;

    let reply = calendar_set(
        &pair.key2,
        &pair.key,
        // A shared property: from the 1.2.3 upgrade a `view` grantee sets its
        // own personal ones (`grantee_updates_only_its_entry`).
        json!({ "update": { &default: { "name": "x" }, &viewed: { "description": "x" } } }),
    )
    .await;
    assert_eq!(reply.error_type_at(0), None, "{reply:?}");
    assert_eq!(
        set_error(reply.not_updated(&default)),
        ("notFound", None),
        "{reply:?}"
    );
    assert_eq!(
        set_error(reply.not_updated(&viewed)),
        ("forbidden", Some(NOT_ALLOWED)),
        "{reply:?}"
    );
    assert_eq!(the_default(pair).await, default);
    assert_eq!(stored_default(test, pair.key_id).await, stored);

    // The grantee's `onSuccessSetIsDefault` in a call of its own: the
    // shared-account filter alone leaves the owner's default.
    let reply = calendar_set(
        &pair.key2,
        &pair.key,
        json!({ "onSuccessSetIsDefault": &viewed }),
    )
    .await;
    assert_eq!(reply.error_type_at(0), None, "{reply:?}");
    assert!(
        reply
            .pointer(&format!("/methodResponses/0/1/updated/{viewed}"))
            .is_none(),
        "{reply:?}"
    );
    assert_eq!(the_default(pair).await, default);
    assert_eq!(stored_default(test, pair.key_id).await, stored);

    // The owner naming the current default writes nothing: a write would
    // answer the id among `updated` with `isDefault`.
    let reply = calendar_set(
        &pair.key,
        &pair.key,
        json!({ "onSuccessSetIsDefault": &default }),
    )
    .await;
    assert_eq!(reply.error_type_at(0), None, "{reply:?}");
    assert!(
        reply
            .pointer(&format!("/methodResponses/0/1/updated/{default}"))
            .is_none(),
        "a write of the current default: {reply:?}"
    );
    assert_eq!(the_default(pair).await, default);
    assert_eq!(stored_default(test, pair.key_id).await, stored);
    dav_delete(pair, VIEWED).await;
}

/// Writes, or with `None` clears, the account's stored default calendar id.
async fn set_stored_default(test: &TestServer, account_id: u32, id: Option<u32>) {
    let mut batch = BatchBuilder::new();
    batch
        .with_account_id(account_id)
        .with_collection(Collection::Principal)
        .with_document(0);
    match id {
        Some(id) => batch.set(
            PrincipalField::DefaultCalendarId,
            store::write::PendingId::Assigned(id),
        ),
        None => batch.clear(PrincipalField::DefaultCalendarId),
    };
    test.server.commit_batch(batch).await.unwrap();
}

/// Upstream's default rule when the account stores no default calendar id: a
/// created calendar is the default only when it has the lowest id, and
/// `onSuccessSetIsDefault` naming the lowest id writes nothing.
async fn default_without_a_stored_id(test: &TestServer, pair: &Pair) {
    let (key, owner) = (&pair.key, pair.key_id);
    let stored = stored_default(test, owner).await;
    set_stored_default(test, owner, None).await;
    let lowest = calendar_get(key, key)
        .await
        .list()
        .iter()
        .filter_map(|entry| entry["id"].as_str().map(document_id))
        .min()
        .expect("the account has a calendar");
    let reply = calendar_set(
        key,
        key,
        json!({
            "create": { "i0": { "name": "jmapcal-writer-g" } },
            "onSuccessSetIsDefault": Id::from(lowest).to_string(),
        }),
    )
    .await;
    assert_eq!(reply.error_type_at(0), None, "{reply:?}");
    assert_eq!(reply.created(0)["isDefault"], false, "{reply:?}");
    let created = reply.created_id(0).to_string();
    assert_eq!(stored_default(test, owner).await, None);

    // External review S6: with no stored id, selecting a calendar other than
    // the lowest writes it and logs both it and the lowest, the fallback
    // default the reader saw (`AssertValue::None` and the fallback's archive
    // asserted).
    let lowest_id = Id::from(lowest).to_string();
    let before = calendar_get(key, key).await;
    assert_eq!(
        is_default(&before, &lowest_id, &created),
        (json!(true), json!(false)),
        "{before:?}"
    );
    let before_state = before.state().to_string();
    let reply = calendar_set(key, key, json!({ "onSuccessSetIsDefault": &created })).await;
    assert_eq!(reply.error_type_at(0), None, "{reply:?}");
    assert_eq!(
        stored_default(test, owner).await,
        Some(document_id(&created))
    );
    let after = calendar_get(key, key).await;
    assert_eq!(
        is_default(&after, &created, &lowest_id),
        (json!(true), json!(false)),
        "{after:?}"
    );
    let changes = calendar_changes(key, key, &before_state).await;
    assert_eq!(
        changed(&changes),
        [
            Vec::<String>::new(),
            sorted(&[&lowest_id, &created]),
            vec![]
        ],
        "the changes of the selection: {changes:?}"
    );
    assert_eq!(changes.new_state(), reply.new_state(), "{changes:?}");

    set_stored_default(test, owner, stored).await;
    destroy(pair, &created).await;
}
