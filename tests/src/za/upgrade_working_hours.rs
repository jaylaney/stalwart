/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! Upgrade design, "Calendars, availability and side effects" and "Protocol
//! responses and setup precedence": a key account's working hours are
//! deferred (refused, fenced and withheld), saved private hours block setup,
//! and the earlier setup refusals keep their order.

use super::upgrade_passkey_masked::{
    CREDENTIALS_CONFLICT, MASKED_CONFLICT, assert_conflict, delete_masked_fixture,
    edit_account_fixture, insert_masked_fixture, setup_token_response,
};
use crate::{
    utils::{
        account::Account,
        jmap::JmapResponse,
        server::TestServer,
        za::{VaultReply, za_post, za_post_as},
    },
    za::{STRONG, user_permissions},
};
use registry::{
    schema::{
        enums::{TimeZone, Weekday},
        prelude::{Object, ObjectInner, ObjectType},
        structs::{
            Account as RegistryAccount, CalendarSettings, Credential, PasskeyCredential,
            ResourceAccount, WorkingHours, WorkingHoursSlot,
        },
    },
    types::{
        EnumImpl, datetime::UTCDateTime, id::ObjectId, list::List, localtime::LocalTime, map::Map,
    },
};
use serde_json::{Value, json};
use store::{
    registry::write::{RegistryWrite, RegistryWriteResult},
    write::{BatchBuilder, RegistryClass, ValueClass},
};
use types::id::Id;

mod reads;
mod transactions;
mod writes;

pub(super) const HOURS_CONFLICT: &str = "account already holds working hours";
const ADMIN: &str = "admin@example.com";

pub(super) async fn upgrade_working_hours_setup_and_availability(test: &TestServer) {
    println!("Running the working-hours upgrade checks...");
    writes::key_account_writes_are_refused(test).await;
    reads::private_hours_are_withheld(test).await;
    reads::read_funnel_withholds_a_pending_account(test).await;
    reads::tenant_members_see_nothing(test).await;
    saved_hours_block_setup(test).await;
    saved_hours_block_redemption(test).await;
    transactions::jmap_writer_and_setup_commit_orders(test).await;
    transactions::dav_writer_and_setup_commit_orders(test).await;
    overlapping_blockers_keep_their_order(test).await;
    resource_refusals_are_preserved(test).await;
}

/// The private schedule every fixture uses: weekdays 08:15 to 16:45 in an
/// explicit time zone, so the slot times and the zone name are both markers.
pub(super) fn private_hours() -> WorkingHours {
    WorkingHours {
        enable: true,
        time_zone: Some(TimeZone::EuropeLisbon),
        slots: List::from(vec![WorkingHoursSlot {
            days: Map::new(vec![
                Weekday::Monday,
                Weekday::Tuesday,
                Weekday::Wednesday,
                Weekday::Thursday,
                Weekday::Friday,
            ]),
            start: LocalTime::from_minutes(8 * 60 + 15),
            end: LocalTime::from_minutes(16 * 60 + 45),
        }]),
    }
}

pub(super) fn hours_value(hours: &WorkingHours) -> Value {
    serde_json::to_value(hours).unwrap()
}

pub(super) fn singleton() -> String {
    Id::singleton().to_string()
}

/// `x:CalendarSettings/set` of `patch` on `owner`'s singleton as `actor`,
/// with call id `call_id`.
pub(super) async fn set_settings(
    actor: &Account,
    owner: Id,
    patch: Value,
    call_id: &str,
) -> JmapResponse {
    actor
        .jmap_method_calls(json!([[
            "x:CalendarSettings/set",
            {"accountId": owner, "update": {singleton(): patch}},
            call_id
        ]]))
        .await
}

pub(super) async fn set_hours(actor: &Account, owner: Id, hours: &WorkingHours) -> JmapResponse {
    set_settings(
        actor,
        owner,
        json!({"workingHours": hours_value(hours)}),
        "0",
    )
    .await
}

/// The `notUpdated` entry of the singleton, after checking the envelope.
pub(super) fn assert_refused(response: &JmapResponse, call_id: &str) {
    assert_eq!(
        response.name_at(0),
        "x:CalendarSettings/set",
        "{response:?}"
    );
    assert_eq!(response.call_id_at(0), call_id, "{response:?}");
    let refusal = response.not_updated(&singleton());
    assert_eq!(refusal["type"], "forbidden", "{response:?}");
    assert!(
        response.method_response()["updated"]
            .as_object()
            .is_none_or(|updated| updated.is_empty()),
        "{response:?}"
    );
}

pub(super) fn assert_updated(response: &JmapResponse) {
    assert_eq!(
        response.name_at(0),
        "x:CalendarSettings/set",
        "{response:?}"
    );
    response.updated(&singleton());
}

/// The stored `CalendarSettings` record of `account_id`, read fresh.
pub(super) async fn stored_hours(test: &TestServer, account_id: u32) -> Option<WorkingHours> {
    match test
        .server
        .registry()
        .get_fresh(ObjectId::new(
            ObjectType::CalendarSettings,
            Id::from(account_id),
        ))
        .await
        .unwrap()
    {
        Some(Object {
            inner: ObjectInner::CalendarSettings(settings),
            ..
        }) => Some(settings.working_hours),
        Some(other) => panic!("unexpected registry object {other:?}"),
        None => None,
    }
}

/// Instrumented fixture setup: writes a `CalendarSettings` record straight
/// into the registry, below every refusal, to make the read checks and the
/// setup blocker meaningful for an account the public writers refuse.
pub(super) async fn plant_hours(test: &TestServer, account_id: u32, hours: WorkingHours) {
    let registry = test.server.registry();
    let id = Id::from(account_id);
    let object = Object::new(
        CalendarSettings {
            working_hours: hours,
        }
        .into(),
    );
    let outcome = match registry
        .get(ObjectId::new(ObjectType::CalendarSettings, id))
        .await
        .unwrap()
    {
        Some(old) => registry
            .write(RegistryWrite::update(id, &object, &old))
            .await
            .unwrap(),
        None => registry
            .write(RegistryWrite::insert_with_id(id, &object))
            .await
            .unwrap(),
    };
    assert_eq!(outcome, RegistryWriteResult::Success(id));
}

/// Instrumented fixture cleanup: removes the record as account destruction
/// does (`CalendarSettings` holds only its item key).
pub(super) async fn remove_hours_fixture(test: &TestServer, account_id: u32) {
    let mut batch = BatchBuilder::new();
    batch.clear(ValueClass::Registry(RegistryClass::Item {
        object_id: ObjectType::CalendarSettings.to_id(),
        item_id: u64::from(account_id),
    }));
    test.server
        .registry()
        .store()
        .write_batch(&mut batch)
        .await
        .unwrap();
    assert!(stored_hours(test, account_id).await.is_none());
}

pub(super) async fn passwordless(admin: &Account, name: &'static str) -> Account {
    admin
        .create_passwordless_user_account(
            name,
            STRONG,
            "Working-hours fixture",
            &[],
            user_permissions(),
        )
        .await
}

async fn insert_passkey_fixture(test: &TestServer, owner: &Account) {
    edit_account_fixture(test, owner, |account| {
        let credential_id = Id::new(account.next_credential_id());
        account
            .credentials
            .push(Credential::Passkey(PasskeyCredential {
                credential_id,
                key_id: "AA".to_owned(),
                public_key: "AA".to_owned(),
                description: "Inert working-hours fixture".to_owned(),
                created_at: UTCDateTime::now(),
                ..Default::default()
            }));
    })
    .await;
}

async fn remove_passkey_fixture(test: &TestServer, owner: &Account) {
    edit_account_fixture(test, owner, |account| {
        account.credentials = account
            .credentials
            .values()
            .filter(|credential| !matches!(credential, Credential::Passkey(_)))
            .cloned()
            .collect();
    })
    .await;
}

/// Saved private hours block issuance, whether enabled, disabled with their
/// slots kept, or reduced to an explicit time zone. Clearing `workingHours`
/// to its default value removes the private fields, and a default record
/// passes.
async fn saved_hours_block_setup(test: &TestServer) {
    println!("saved_hours_block_setup");
    let admin = test.account(ADMIN);
    let owner = passwordless(admin, "wh-setup@example.com").await;
    let id = owner.id().document_id();

    let assert_blocked = || async {
        assert_conflict(setup_token_response(admin, &owner).await, HOURS_CONFLICT);
        assert!(test.server.za_vault_record(id).await.unwrap().is_none());
    };

    // Enabled hours.
    assert_updated(&set_hours(admin, owner.id(), &private_hours()).await);
    assert_eq!(stored_hours(test, id).await, Some(private_hours()));
    assert_blocked().await;

    // Disabling alone keeps the slots and the zone.
    assert_updated(
        &set_settings(
            admin,
            owner.id(),
            json!({"workingHours/enable": false}),
            "0",
        )
        .await,
    );
    let disabled = stored_hours(test, id).await.unwrap();
    assert!(!disabled.enable);
    assert_eq!(disabled.slots, private_hours().slots);
    assert_blocked().await;

    // An explicit time zone alone.
    let zone_only = WorkingHours {
        enable: false,
        time_zone: Some(TimeZone::EuropeLisbon),
        slots: List::default(),
    };
    assert_updated(&set_hours(admin, owner.id(), &zone_only).await);
    assert_eq!(stored_hours(test, id).await, Some(zone_only));
    assert_blocked().await;

    // Cleared to the default value: the stored record holds no private field
    // and passes.
    assert_updated(&set_hours(admin, owner.id(), &WorkingHours::default()).await);
    assert_eq!(stored_hours(test, id).await, Some(WorkingHours::default()));
    assert_eq!(setup_token_response(admin, &owner).await.status, 200);
    admin.destroy_account(owner).await;
}

/// At redemption, and at a reissue of a pending token, saved private hours
/// answer 409 without rotating the token; removing them lets the original
/// token through.
async fn saved_hours_block_redemption(test: &TestServer) {
    println!("saved_hours_block_redemption");
    let admin = test.account(ADMIN);
    let owner = passwordless(admin, "wh-redeem@example.com").await;
    let id = owner.id().document_id();
    let issued = setup_token_response(admin, &owner).await;
    assert_eq!(issued.status, 200, "{:?}", issued.body);
    let setup = json!({
        "username": owner.name(), "token": issued.body["token"], "password": STRONG,
    });
    let before = test.server.za_vault_record(id).await.unwrap().unwrap();

    // The public writer refuses the pending account.
    assert_refused(&set_hours(admin, owner.id(), &private_hours()).await, "0");
    assert!(stored_hours(test, id).await.is_none());

    let disabled = WorkingHours {
        enable: false,
        ..private_hours()
    };
    let zone_only = WorkingHours {
        enable: false,
        time_zone: Some(TimeZone::EuropeLisbon),
        slots: List::default(),
    };
    for hours in [private_hours(), disabled, zone_only] {
        plant_hours(test, id, hours).await;
        assert_conflict(setup_token_response(admin, &owner).await, HOURS_CONFLICT);
        assert_conflict(za_post("setup", &setup).await, HOURS_CONFLICT);
        let after = test.server.za_vault_record(id).await.unwrap().unwrap();
        assert_eq!(after.record.revision, before.record.revision);
        assert!(after.record.setup_token_hash == before.record.setup_token_hash);
        remove_hours_fixture(test, id).await;
    }

    // A default record passes at redemption too.
    plant_hours(test, id, WorkingHours::default()).await;
    assert_eq!(
        za_post("setup", &setup).await.status,
        200,
        "the original token must still work"
    );
    admin.destroy_account(owner).await;
}

/// The three blockers that follow the search-term scans, all present at
/// issuance and at redemption, removed one by one: each retry answers the
/// next one in the design's order.
async fn overlapping_blockers_keep_their_order(test: &TestServer) {
    println!("overlapping_blockers_keep_their_order");
    let admin = test.account(ADMIN);

    // Issuance.
    let owner = passwordless(admin, "wh-overlap@example.com").await;
    let id = owner.id().document_id();
    assert_updated(&set_hours(admin, owner.id(), &private_hours()).await);
    let mask = insert_masked_fixture(test, &owner, false, None).await;
    insert_passkey_fixture(test, &owner).await;
    let issue = || async { setup_token_response(admin, &owner).await };
    assert_conflict(issue().await, CREDENTIALS_CONFLICT);
    remove_passkey_fixture(test, &owner).await;
    assert_conflict(issue().await, MASKED_CONFLICT);
    delete_masked_fixture(test, mask).await;
    assert_conflict(issue().await, HOURS_CONFLICT);
    assert!(test.server.za_vault_record(id).await.unwrap().is_none());
    assert_updated(&set_hours(admin, owner.id(), &WorkingHours::default()).await);
    assert_eq!(issue().await.status, 200);
    admin.destroy_account(owner).await;

    // Redemption, and the reissue of a pending token.
    let owner = passwordless(admin, "wh-overlap-redeem@example.com").await;
    let id = owner.id().document_id();
    let issued = setup_token_response(admin, &owner).await;
    assert_eq!(issued.status, 200, "{:?}", issued.body);
    let setup = json!({
        "username": owner.name(), "token": issued.body["token"], "password": STRONG,
    });
    let before = test.server.za_vault_record(id).await.unwrap().unwrap();
    plant_hours(test, id, private_hours()).await;
    let mask = insert_masked_fixture(test, &owner, true, None).await;
    insert_passkey_fixture(test, &owner).await;
    let both = |reason: &'static str| {
        let (admin, owner, setup) = (admin.clone(), owner.clone(), setup.clone());
        async move {
            assert_conflict(za_post("setup", &setup).await, reason);
            assert_conflict(setup_token_response(&admin, &owner).await, reason);
        }
    };
    both(CREDENTIALS_CONFLICT).await;
    remove_passkey_fixture(test, &owner).await;
    both(MASKED_CONFLICT).await;
    delete_masked_fixture(test, mask).await;
    both(HOURS_CONFLICT).await;
    let after = test.server.za_vault_record(id).await.unwrap().unwrap();
    assert_eq!(after.record.revision, before.record.revision);
    assert!(after.record.setup_token_hash == before.record.setup_token_hash);
    remove_hours_fixture(test, id).await;
    assert_eq!(za_post("setup", &setup).await.status, 200);
    admin.destroy_account(owner).await;
}

/// Design "Protocol responses and setup precedence": a resource principal
/// is not eligible for setup, and an enrolled or pending account cannot be
/// turned into a resource (upstream's `x:Account/set` refusal).
async fn resource_refusals_are_preserved(test: &TestServer) {
    println!("resource_refusals_are_preserved");
    let admin = test.account(ADMIN);
    let domain_id = admin.find_or_create_domain("example.com").await;
    let room = admin
        .registry_create_object(RegistryAccount::Resource(ResourceAccount {
            name: "wh-room".to_string(),
            domain_id,
            description: Some("Working-hours room".to_string()),
            ..Default::default()
        }))
        .await;
    let response: VaultReply = za_post_as(
        admin,
        "setup-token",
        &json!({"account": "wh-room@example.com"}),
    )
    .await;
    assert_conflict(response, "not a user account");
    admin
        .registry_destroy(ObjectType::Account, [room])
        .await
        .assert_destroyed(&[room]);

    let enrolled = admin
        .create_key_user_account(
            "wh-convert-key@example.com",
            STRONG,
            "Working-hours conversion",
            &[],
            user_permissions(),
        )
        .await;
    let pending = passwordless(admin, "wh-convert-pending@example.com").await;
    assert_eq!(setup_token_response(admin, &pending).await.status, 200);
    for account in [&enrolled, &pending] {
        let refusal = admin
            .registry_update_object_expect_err(
                ObjectType::Account,
                account.id(),
                json!({"@type": "Resource"}),
            )
            .await;
        assert_eq!(
            serde_json::to_value(&refusal.type_).unwrap(),
            json!("invalidProperties"),
            "{refusal:?}"
        );
        assert_eq!(refusal.properties, Some(vec!["@type".to_string()]));
        assert_eq!(
            refusal.description.as_deref(),
            Some("Cannot change the type of an existing account.")
        );
    }
    admin.destroy_account(enrolled).await;
    admin.destroy_account(pending).await;
}
