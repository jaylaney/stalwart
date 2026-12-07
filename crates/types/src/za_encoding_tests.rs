/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! Zero-access fork: the numbers and byte layouts the released fork
//! (fork-v0.4.0-beta.1, `adb417777`) persisted under shared upstream
//! enumerations. Each match below is exhaustive, so an upstream variant
//! added at a merge stops the build here until it is checked against the
//! fork's reservations (principal fields 150 to 153, vanished collection 250).

use crate::{
    collection::{Collection, SyncCollection, VanishedCollection},
    field::PrincipalField,
    metadata::{MetadataBuilder, MetadataKinds, MetadataView, XmlName, XmlNode, XmlValue},
};
use std::borrow::Cow;

const ZA_FIELDS: [u8; 4] = [150, 151, 152, 153];

fn principal_field_number(field: PrincipalField) -> (u8, bool) {
    match field {
        PrincipalField::Archive
        | PrincipalField::ParticipantIdentities
        | PrincipalField::IdentityAddresses
        | PrincipalField::DefaultCalendarId
        | PrincipalField::DefaultAddressBookId
        | PrincipalField::ActiveScriptId
        | PrincipalField::PushSubscriptions => (u8::from(field), false),
        PrincipalField::ZeroAccessVault
        | PrincipalField::ZeroAccessPins
        | PrincipalField::ZeroAccessSearch
        | PrincipalField::ZeroAccessTokens => (u8::from(field), true),
    }
}

#[test]
fn principal_fields_keep_the_released_numbers() {
    let all = [
        PrincipalField::Archive,
        PrincipalField::ParticipantIdentities,
        PrincipalField::IdentityAddresses,
        PrincipalField::DefaultCalendarId,
        PrincipalField::DefaultAddressBookId,
        PrincipalField::ActiveScriptId,
        PrincipalField::PushSubscriptions,
        PrincipalField::ZeroAccessVault,
        PrincipalField::ZeroAccessPins,
        PrincipalField::ZeroAccessSearch,
        PrincipalField::ZeroAccessTokens,
    ];
    assert_eq!(u8::from(PrincipalField::ZeroAccessVault), 150);
    assert_eq!(u8::from(PrincipalField::ZeroAccessPins), 151);
    assert_eq!(u8::from(PrincipalField::ZeroAccessSearch), 152);
    assert_eq!(u8::from(PrincipalField::ZeroAccessTokens), 153);
    let mut seen = Vec::new();
    for field in all {
        let (number, fork) = principal_field_number(field);
        assert_eq!(number, field as u8, "{field:?}: repr and conversion agree");
        assert_eq!(ZA_FIELDS.contains(&number), fork, "{field:?} = {number}");
        assert!(!seen.contains(&number), "{field:?} reuses {number}");
        seen.push(number);
    }
    assert_eq!(PrincipalField::Archive as u8, 50);
    assert_eq!(u8::from(Collection::Principal), 7);
}

fn vanished_number(collection: VanishedCollection) -> (u8, bool) {
    match collection {
        VanishedCollection::Email
        | VanishedCollection::Calendar
        | VanishedCollection::AddressBook
        | VanishedCollection::FileNode => (u8::from(collection), false),
        VanishedCollection::CalendarIdentity => (u8::from(collection), true),
    }
}

fn sync_number(collection: SyncCollection) -> u8 {
    match collection {
        SyncCollection::Email
        | SyncCollection::Thread
        | SyncCollection::Calendar
        | SyncCollection::AddressBook
        | SyncCollection::FileNode
        | SyncCollection::Identity
        | SyncCollection::EmailSubmission
        | SyncCollection::SieveScript
        | SyncCollection::CalendarEventNotification
        | SyncCollection::ShareNotification
        | SyncCollection::None => u8::from(collection),
    }
}

#[test]
fn log_collections_keep_the_released_numbers() {
    for (collection, released) in [
        (VanishedCollection::CalendarIdentity, 250),
        (VanishedCollection::Email, 251),
        (VanishedCollection::Calendar, 252),
        (VanishedCollection::AddressBook, 253),
        (VanishedCollection::FileNode, 254),
    ] {
        let (number, fork) = vanished_number(collection);
        assert_eq!(number, released, "{collection:?}");
        assert_eq!(fork, number == 250, "{collection:?}");
    }
    // Shared logs use the sync collection's byte and private logs set 0x80
    // on it; neither reaches the vanished range.
    for collection in 0..=10u8 {
        let number = sync_number(SyncCollection::from(collection));
        assert_eq!(number, collection);
        assert!(number < 250 && (0x80 | number) < 250);
    }
}

/// A container shaped as the fork's sealed wrapper (one DAV entry with one
/// text child) beside an IMAP entry, as the released fork's builder encoded
/// it. The sealed calendar and event containers ride in this format.
#[test]
fn released_metadata_container_bytes_decode() {
    let mut builder = MetadataBuilder::new();
    builder
        .set_dav(
            XmlName::borrowed(Some("urn:x-zero-access:sealed"), "container"),
            &XmlValue {
                lang: None,
                attributes: Vec::new(),
                children: vec![XmlNode::Text(Cow::Borrowed("AQBzZWFsZWQ="))],
            },
        )
        .unwrap();
    builder.set_imap(Cow::Borrowed("/private/comment"), b"note");
    let encoded = builder.encode().unwrap();
    let hex: String = encoded
        .as_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert_eq!(hex, RELEASED_CONTAINER);

    let released: Vec<u8> = (0..RELEASED_CONTAINER.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&RELEASED_CONTAINER[i..i + 2], 16).unwrap())
        .collect();
    let view = MetadataView::new(&released).expect("the released bytes parse");
    assert_eq!(view.kinds().bits(), 0b110);
    assert!(
        view.kinds().contains(MetadataKinds::DAV) && view.kinds().contains(MetadataKinds::IMAP)
    );
    assert_eq!(view.len(), 2);
    let value = view
        .dav_property(&XmlName::borrowed(
            Some("urn:x-zero-access:sealed"),
            "container",
        ))
        .and_then(|value| value.to_value())
        .unwrap();
    assert_eq!(
        value.children,
        vec![XmlNode::Text(Cow::Borrowed("AQBzZWFsZWQ="))]
    );
    assert_eq!(view.imap_entry("/private/comment"), Some(&b"note"[..]));
}

const RELEASED_CONTAINER: &str = "0106024aff1875726e3a782d7a65726f2d6163636573733a7365616c6564636f6e7461696e657211000001010c4151427a5a5746735a57513d83012f707269766174652f636f6d6d656e74046e6f7465";
