/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! Zero-access fork: the persisted key layouts the released fork
//! (fork-v0.4.0-beta.1, `adb417777`) wrote, pinned as byte literals. The
//! principal property keys of fields 150 to 153, the vanished-log keys of
//! collections 250 to 254 and the schema version key and value must read the
//! same at every later upstream merge; a merge that moves a byte fails here.

use crate::{
    Key, LogKey, SerializeInfallible, Store, Subspace, ValueKey, WITH_SUBSPACE,
    query::log::Query,
    write::{
        AnyClass, AnyKey, BatchBuilder, LogCollection, PRIVATE_LOG, ValueClass, key::SystemKind,
        log::CalendarTombstone, serialize::RawValue,
    },
};
use types::{
    collection::{Collection, SyncCollection, VanishedCollection},
    field::PrincipalField,
};

const ACCOUNT: u32 = 0x5a5a_0601;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// `p`, the account (big endian), the Principal collection (7), the field,
/// document 0 (big endian).
#[test]
fn released_principal_property_keys() {
    for (field, byte) in [
        (PrincipalField::ZeroAccessVault, 150u8),
        (PrincipalField::ZeroAccessPins, 151),
        (PrincipalField::ZeroAccessSearch, 152),
        (PrincipalField::ZeroAccessTokens, 153),
    ] {
        let key = ValueKey::property(ACCOUNT, Collection::Principal, 0, field);
        let released = [b'p', 0x5a, 0x5a, 0x06, 0x01, 7, byte, 0, 0, 0, 0];
        assert_eq!(key.serialize(WITH_SUBSPACE), released, "{field:?}");
        assert_eq!(key.serialize(0), released[1..], "{field:?}");
        assert_eq!(key.subspace(), Subspace::Property);
    }
}

/// `l`, the account (big endian), the vanished collection's byte, the change
/// id (big endian). No shared or private log collection serializes to the
/// fork's byte 250.
#[test]
fn released_vanished_log_keys() {
    for (collection, byte) in [
        (VanishedCollection::CalendarIdentity, 250u8),
        (VanishedCollection::Email, 251),
        (VanishedCollection::Calendar, 252),
        (VanishedCollection::AddressBook, 253),
        (VanishedCollection::FileNode, 254),
    ] {
        let key = LogCollection::Vanished(collection).log_key(ACCOUNT, 0x0102_0304_0506_0708);
        let released = [b'l', 0x5a, 0x5a, 0x06, 0x01, byte, 1, 2, 3, 4, 5, 6, 7, 8];
        assert_eq!(key.serialize(WITH_SUBSPACE), released, "{collection:?}");
        assert_eq!(u8::from(LogCollection::Vanished(collection)), byte);
    }
    let fork = u8::from(LogCollection::Vanished(
        VanishedCollection::CalendarIdentity,
    ));
    for collection in 0..=10u8 {
        let sync = SyncCollection::from(collection);
        assert_eq!(u8::from(sync), collection);
        assert_ne!(u8::from(LogCollection::Sync(sync)), fork, "{sync:?}");
        assert_ne!(PRIVATE_LOG | u8::from(sync), fork, "{sync:?}");
    }
}

/// The schema version: key `u` 0x00, value the u32 big endian.
#[test]
fn released_schema_version_key() {
    let key = AnyKey {
        subspace: Subspace::System,
        key: vec![SystemKind::SchemaVersion as u8],
    };
    assert_eq!(key.serialize(WITH_SUBSPACE), [b'u', 0x00]);
    // The OSS edition's version 7 with the edition flag, as the released
    // product wrote it.
    assert_eq!((7u32 | (1 << 31)).serialize(), [0x80, 0, 0, 7]);
}

/// The value bytes the released fork wrote for a `CalendarIdentity` record
/// and its Calendar twin decode as the same paths at HEAD.
#[tokio::test]
async fn released_calendar_identity_record_reads_back() {
    let store = crate::backend::ephemeral::EphemeralStore::open();
    store_schema_version_round_trip(&store).await;

    let mut batch = BatchBuilder::new();
    batch
        .with_account_id(ACCOUNT)
        .with_collection(Collection::Calendar)
        .with_document(3)
        .log_calendar_vanished(3, "/calendars/za/old".into());
    store.write_batch(&mut batch).await.unwrap();

    let identity = LogCollection::Vanished(VanishedCollection::CalendarIdentity);
    let read = store
        .vanished_with_change_id::<String>(ACCOUNT, identity, Query::All)
        .await
        .unwrap();
    let [(change_id, value)] = read.as_slice() else {
        panic!("one record: {read:?}");
    };
    assert_eq!(value, &CalendarTombstone::encode(3, "/calendars/za/old"));
    assert_eq!(value, "00000003:/calendars/za/old");
    let decoded = CalendarTombstone::decode(value).unwrap();
    assert_eq!(decoded.calendar_id, 3);
    assert_eq!(decoded.path, "/calendars/za/old");

    for (collection, released) in [
        (identity, RELEASED_IDENTITY_VALUE),
        (
            LogCollection::Vanished(VanishedCollection::Calendar),
            RELEASED_CALENDAR_VALUE,
        ),
    ] {
        let key = LogKey {
            account_id: ACCOUNT,
            collection: u8::from(collection),
            change_id: *change_id,
        };
        let raw = store
            .get_value::<RawValue>(AnyKey {
                subspace: Subspace::Logs,
                key: key.serialize(0),
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(hex(&raw.0), released, "{collection:?}");
    }
}

/// A varint length, then `00000003:/calendars/za/old`.
const RELEASED_IDENTITY_VALUE: &str = "1a30303030303030333a2f63616c656e646172732f7a612f6f6c64";
/// A varint length, then `/calendars/za/old`.
const RELEASED_CALENDAR_VALUE: &str = "112f63616c656e646172732f7a612f6f6c64";

async fn store_schema_version_round_trip(store: &Store) {
    let key = || AnyKey {
        subspace: Subspace::System,
        key: vec![SystemKind::SchemaVersion as u8],
    };
    let mut batch = BatchBuilder::new();
    batch.set(
        ValueClass::Any(AnyClass {
            subspace: Subspace::System,
            key: vec![SystemKind::SchemaVersion as u8],
        }),
        vec![0x80, 0, 0, 7],
    );
    store.write_batch(&mut batch).await.unwrap();
    assert_eq!(
        store.get_value::<u32>(key()).await.unwrap(),
        Some(7 | (1 << 31))
    );
}
