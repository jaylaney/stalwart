/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use super::{
    Checkpoint, SegmentId, ZaSearchKey,
    manifest::{
        ContentCursor, ContentHead, ContentTo, FailingDocument, Manifest, ManifestError,
        ManifestFill, ManifestValue, ManifestWrite, RebuildCursor, ReconciliationMarker,
        ThreadBlobEntry, manifest_assertion, manifest_hash,
    },
    thread::RevisionRow,
};
use crate::write::{AssignedIds, ChangeCounter, SerializeWithIds, assert::AssertValue};
use types::{
    blob_hash::BlobHash,
    collection::{Collection, SyncCollection},
};
use xxhash_rust::xxh3::xxh3_64;

fn manifest() -> Manifest {
    Manifest {
        revision: 3,
        newest_row: RevisionRow {
            revision: 3,
            change_id: 150,
        },
        indexed_to: Checkpoint {
            change_id: 149,
            position: 11,
            complete: false,
        },
        epoch: 30,
        thread_blobs: (1..=3)
            .map(|i| ThreadBlobEntry {
                segment: SegmentId([i; 16]),
                hash: BlobHash([i + 10; 32]),
                size: 60_000 + u32::from(i),
            })
            .collect(),
        content: Some(ContentHead {
            hash: BlobHash([42; 32]),
            segment: SegmentId([44; 16]),
            length: 17,
            size: 750_000,
        }),
        content_to: ContentTo {
            checkpoint: Checkpoint {
                change_id: 143,
                position: 12,
                complete: true,
            },
            suspended: true,
            cursor: Some(ContentCursor { next_below: 11 }),
        },
        cursor: Some(RebuildCursor { next: 19, end: 31 }),
        reconciliation: Some(ReconciliationMarker {
            bound: 122,
            gap_next: 13,
        }),
        failing: Some(FailingDocument {
            document_id: 81,
            attempts: 2,
        }),
    }
}

#[test]
fn s42_manifest_round_trips_every_field() {
    let key = ZaSearchKey::new([7; 32]);
    for manifest in [Manifest::default(), manifest()] {
        let version = (manifest.epoch, manifest.revision);
        assert_eq!(manifest.identity_version(), version);
        let value = ManifestValue::Index(manifest);
        assert_eq!(ManifestValue::decode(&value.encode(&key), &key), Ok(value));
    }
}

#[test]
fn h9_r33_tag_is_computed_at_commit_over_the_filled_change_id() {
    let key = ZaSearchKey::new([7; 32]);
    let mut m = manifest();
    let mut write = ManifestWrite::new(
        ManifestValue::Index(m.clone()),
        key.clone(),
        ManifestFill {
            newest_row: true,
            epoch: true,
        },
    );
    let ids = AssignedIds::with_current_change_id(4242);
    let (mut bytes, changed) = write.serialize_with_ids(&ids).unwrap();
    assert_eq!(changed, None);
    assert_eq!(write.size_hint(), bytes.len());
    m.newest_row.change_id = 4242;
    m.epoch = 4242;
    assert_eq!(
        ManifestValue::decode(&bytes, &key),
        Ok(ManifestValue::Index(m.clone()))
    );
    assert_eq!(
        ManifestValue::decode(&bytes, &ZaSearchKey::new([9; 32])),
        Err(ManifestError::Tag)
    );
    assert_eq!(
        write.serialize_with_ids(&ids).unwrap(),
        (bytes.clone(), None)
    );
    bytes[10] ^= 1;
    assert_eq!(ManifestValue::decode(&bytes, &key), Err(ManifestError::Tag));

    let new_ids = AssignedIds::with_current_change_id(4243);
    m.newest_row.change_id = 4243;
    m.epoch = 4243;
    let (new_bytes, _) = write.serialize_with_ids(&new_ids).unwrap();
    assert_eq!(
        ManifestValue::decode(&new_bytes, &key),
        Ok(ManifestValue::Index(m))
    );
}

#[test]
fn h9_a_manifest_without_fill_keeps_its_change_ids() {
    let key = ZaSearchKey::new([7; 32]);
    let value = ManifestValue::Index(manifest());
    let mut write = ManifestWrite::new(value.clone(), key.clone(), ManifestFill::default());
    let (bytes, changed) = write.serialize_with_ids(&AssignedIds::default()).unwrap();
    assert_eq!(changed, None);
    assert_eq!(ManifestValue::decode(&bytes, &key), Ok(value));
}

#[test]
fn f7_newer_format_is_no_map_older_is_loss() {
    let key = ZaSearchKey::new([7; 32]);
    for (version, error) in [
        (3, ManifestError::NewerFormat(3)),
        (0, ManifestError::OlderFormat(0)),
    ] {
        let mut bytes = ManifestValue::Index(manifest()).encode(&key);
        bytes[0] = version;
        assert_eq!(ManifestValue::decode(&bytes, &key), Err(error));
        assert_eq!(ManifestValue::decode_unverified(&bytes), Err(error));
        assert_eq!(ManifestValue::decode_inventory(&bytes), Err(error));
    }
}

#[test]
fn r8_manifest_stays_small_at_segments_entries() {
    let mut m = manifest();
    m.thread_blobs.resize(16, ThreadBlobEntry::default());
    m.content.as_mut().unwrap().length = 10_000;
    let key = ZaSearchKey::new([7; 32]);
    let value = ManifestValue::Index(m);
    let bytes = value.encode(&key);
    assert!(bytes.len() < 2048);
    assert_eq!(ManifestValue::decode(&bytes, &key), Ok(value));

    let mut m = manifest();
    m.thread_blobs.resize(255, ThreadBlobEntry::default());
    let value = ManifestValue::Index(m);
    let bytes = value.encode(&key);
    assert_eq!(bytes[39], 255); // the thread count is one byte in v1
    assert_eq!(ManifestValue::decode(&bytes, &key), Ok(value));
}

#[test]
fn g12_destroying_marker_and_inventory_decode_without_a_key() {
    let m = manifest();
    let inv = m.inventory();
    let key = ZaSearchKey::new([7; 32]);
    let value = ManifestValue::Destroying(inv.clone());
    let bytes = ManifestValue::encode_destroying(&inv);
    assert_eq!(bytes, value.encode(&key));
    assert_eq!(bytes.len(), 2 + 1 + 52 * 3 + 1 + 60);
    assert_eq!(ManifestValue::decode_inventory(&bytes), Ok(inv.clone()));
    assert_eq!(ManifestValue::decode(&bytes, &key), Ok(value));

    let value = ManifestValue::Index(m);
    let mut bytes = value.encode(&key);
    *bytes.last_mut().unwrap() ^= 1;
    assert_eq!(ManifestValue::decode_inventory(&bytes), Ok(inv));
    assert_eq!(ManifestValue::decode_unverified(&bytes), Ok(value));
    assert_eq!(ManifestValue::decode(&bytes, &key), Err(ManifestError::Tag));
}

#[test]
fn r18_manifest_hash_changes_on_any_byte() {
    let key = ZaSearchKey::new([7; 32]);
    let bytes = ManifestValue::Index(manifest()).encode(&key);
    let mut changed = bytes.clone();
    changed[18] ^= 1; // byte in indexed_to
    assert_ne!(manifest_hash(&bytes), manifest_hash(&changed));
    assert_eq!(
        manifest_assertion(Some(&bytes)),
        AssertValue::Hash(xxh3_64(&bytes))
    );
    assert_eq!(manifest_assertion(None), AssertValue::None);
}

#[test]
fn malformed_manifest_is_refused_even_without_verifying_the_tag() {
    let key = ZaSearchKey::new([7; 32]);
    let bytes = ManifestValue::Index(Manifest::default()).encode(&key);
    for end in 0..bytes.len() {
        assert_eq!(
            ManifestValue::decode_unverified(&bytes[..end]),
            Err(ManifestError::Parse)
        );
    }

    let mut non_boolean = bytes;
    non_boolean[30] = 2; // indexed_to.complete
    let (body, tag) = non_boolean.split_last_chunk_mut::<32>().unwrap();
    tag.copy_from_slice(blake3::keyed_hash(key.as_bytes(), body).as_bytes());
    assert_eq!(
        ManifestValue::decode(&non_boolean, &key),
        Err(ManifestError::Parse)
    );
}

#[test]
fn a_principal_manifest_fill_uses_its_accounts_email_change_id() {
    let key = ZaSearchKey::new([9; 32]);
    let account_id = 5;
    let mut manifest = manifest();
    let mut write = ManifestWrite::for_account(
        ManifestValue::Index(manifest.clone()),
        key.clone(),
        ManifestFill {
            newest_row: true,
            epoch: true,
        },
        account_id,
    );
    let mut ids = AssignedIds::default();
    ids.push_change_id(
        ChangeCounter {
            account_id: 4,
            group: SyncCollection::Email.change_group(),
        },
        111,
    );
    ids.push_change_id(
        ChangeCounter {
            account_id,
            group: SyncCollection::Calendar.change_group(),
        },
        222,
    );
    ids.push_change_id(
        ChangeCounter {
            account_id,
            group: Collection::Principal.change_group(),
        },
        333,
    );
    ids.set_current_change_id(account_id, Collection::Principal.change_group());
    assert!(
        write.serialize_with_ids(&ids).is_err(),
        "a different counter cannot fill the Email row"
    );
    ids.push_change_id(
        ChangeCounter {
            account_id,
            group: SyncCollection::Email.change_group(),
        },
        0,
    );
    assert!(
        write.serialize_with_ids(&ids).is_err(),
        "zero is not an allocated boundary"
    );
    ids.push_change_id(
        ChangeCounter {
            account_id,
            group: SyncCollection::Email.change_group(),
        },
        444,
    );
    ids.push_change_id(
        ChangeCounter {
            account_id: 6,
            group: SyncCollection::Email.change_group(),
        },
        555,
    );

    let (bytes, _) = write.serialize_with_ids(&ids).unwrap();
    manifest.newest_row.change_id = 444;
    manifest.epoch = 444;
    assert_eq!(
        ManifestValue::decode(&bytes, &key),
        Ok(ManifestValue::Index(manifest))
    );
}

/// The manifest bytes of the released fork (fork-v0.4.0-beta.1, `adb417777`),
/// a full manifest and its destroying marker: HEAD writes the same layout
/// under manifest version 2 (the index re-tagged over the new version byte),
/// reads the released index only as a stale version 1 index and the released
/// marker as a marker (the 1.2.3 upgrade's persisted-encoding check).
#[test]
fn released_manifest_bytes_decode() {
    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }
    let key = ZaSearchKey::new([7; 32]);
    let index = ManifestValue::Index(manifest());
    let destroying = ManifestValue::Destroying(manifest().inventory());
    for (value, released) in [
        (&index, RELEASED_INDEX),
        (&destroying, RELEASED_DESTROYING),
        (&ManifestValue::Index(Manifest::default()), RELEASED_EMPTY),
    ] {
        let released = unhex_released(released);
        let written = value.encode(&key);
        assert_eq!(written.len(), released.len(), "{value:?}");
        assert_eq!(written[0], 2);
        let body = match value {
            ManifestValue::Index(_) => written.len() - blake3::OUT_LEN,
            ManifestValue::Destroying(_) => written.len(),
        };
        assert_eq!(hex(&written[1..body]), hex(&released[1..body]), "{value:?}");
        assert_eq!(hex(&value.encode_v1(&key)), hex(&released), "{value:?}");
        match value {
            ManifestValue::Index(manifest) => {
                assert_eq!(
                    ManifestValue::decode(&released, &key),
                    Err(ManifestError::StaleVersion(1))
                );
                assert_eq!(
                    ManifestValue::decode_stale(&released, &key).as_ref(),
                    Ok(manifest)
                );
            }
            ManifestValue::Destroying(_) => {
                assert_eq!(ManifestValue::decode(&released, &key).as_ref(), Ok(value));
            }
        }
    }
}

const RELEASED_INDEX: &str = "01010300000003000000960000000000000095000000000000000b000000001e0000000000000003010101010101010101010101010101010b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b61ea0000020202020202020202020202020202020c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c62ea0000030303030303030303030303030303030d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d63ea0000012a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c11000000b0710b00000000008f000000000000000c0000000101010b00000001130000001f000000017a000000000000000d00000001510000000226797c9ccf413bff1a93ef05cd3e0b7f68863c48a92e642e019dd21e3f0ebad9";
const RELEASED_DESTROYING: &str = "010203010101010101010101010101010101010b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b61ea0000020202020202020202020202020202020c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c62ea0000030303030303030303030303030303030d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d63ea0000012a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c11000000b0710b0000000000";
const RELEASED_EMPTY: &str = "01010000000000000000000000000000000000000000000000000000000001000000000000000000000000000000000000000000000100000000001c8e9ab259b64da261b880e34c0be8ae6ed81bdd6ede795b6e1324ab4f909ca8";

fn unhex_released(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

/// Search across the 1.2.3 upgrade: the released fork's v1 manifests (an
/// index with thread and content inventory, and its destroying marker) stay
/// readable, an authenticated v1 index is never returned as current, a newer
/// format stays unavailable, writes carry the new manifest version, and the
/// v1 blob-header reader does not follow the manifest version.
#[test]
fn upgrade_manifest_v1_decode() {
    let key = ZaSearchKey::new([7; 32]);
    let index = ManifestValue::Index(manifest());
    let destroying = ManifestValue::Destroying(manifest().inventory());
    let released_index = unhex_released(RELEASED_INDEX);
    let released_destroying = unhex_released(RELEASED_DESTROYING);
    let released_empty = unhex_released(RELEASED_EMPTY);

    // The fixture helper reproduces the released wire byte for byte.
    assert_eq!(index.encode_v1(&key), released_index);
    assert_eq!(destroying.encode_v1(&key), released_destroying);
    assert_eq!(
        ManifestValue::Index(Manifest::default()).encode_v1(&key),
        released_empty
    );

    // Keyless inventory reads decode v1 in full, for reset and destruction.
    assert_eq!(
        ManifestValue::decode_unverified(&released_index),
        Ok(index.clone())
    );
    assert_eq!(
        ManifestValue::decode_inventory(&released_index),
        Ok(manifest().inventory())
    );
    assert_eq!(
        ManifestValue::decode_unverified(&released_destroying),
        Ok(destroying.clone())
    );
    // A v1 destroying marker stays authoritative on a keyed read.
    assert_eq!(
        ManifestValue::decode(&released_destroying, &key),
        Ok(destroying.clone())
    );

    // A keyed read never returns a v1 index as a current map: it is a stale
    // version, whose original bytes authenticate for the full rebuild.
    for (released, manifest) in [
        (&released_index, manifest()),
        (&released_empty, Manifest::default()),
    ] {
        assert_eq!(
            ManifestValue::decode(released, &key),
            Err(ManifestError::StaleVersion(1)),
            "a released v1 index decoded as current"
        );
        assert_eq!(ManifestValue::decode_stale(released, &key), Ok(manifest));
    }
    // Only an authenticated v1 index is stale input.
    assert_eq!(
        ManifestValue::decode_stale(&released_destroying, &key),
        Err(ManifestError::Parse)
    );
    assert_eq!(
        ManifestValue::decode_stale(&index.encode(&key), &key),
        Err(ManifestError::Parse)
    );

    // Writes carry the new manifest version, and the version byte is
    // authenticated: relabelling either version without the key fails.
    let written = index.encode(&key);
    assert_eq!(written[0], 2, "the index is written as manifest version 2");
    assert_eq!(ManifestValue::decode(&written, &key), Ok(index.clone()));
    assert_eq!(
        ManifestValue::encode_destroying(&manifest().inventory())[0],
        2
    );
    let mut relabelled = released_index.clone();
    relabelled[0] = 2;
    assert_eq!(
        ManifestValue::decode(&relabelled, &key),
        Err(ManifestError::Tag)
    );
    let mut relabelled = written.clone();
    relabelled[0] = 1;
    assert_eq!(
        ManifestValue::decode(&relabelled, &key),
        Err(ManifestError::Tag)
    );

    // Tampered v1 bytes and a wrong key fail authentication.
    let mut tampered = released_index.clone();
    tampered[18] ^= 1;
    assert_eq!(
        ManifestValue::decode(&tampered, &key),
        Err(ManifestError::Tag)
    );
    assert_eq!(
        ManifestValue::decode(&released_index, &ZaSearchKey::new([9; 32])),
        Err(ManifestError::Tag)
    );
    assert_eq!(
        ManifestValue::decode_stale(&tampered, &key),
        Err(ManifestError::Tag)
    );

    // A newer, unknown format stays unavailable to this reader.
    let mut newer = written.clone();
    newer[0] = 3;
    assert_eq!(
        ManifestValue::decode(&newer, &key),
        Err(ManifestError::NewerFormat(3))
    );
    assert_eq!(
        ManifestValue::decode_unverified(&newer),
        Err(ManifestError::NewerFormat(3))
    );
    assert_eq!(
        ManifestValue::decode_stale(&newer, &key),
        Err(ManifestError::NewerFormat(3))
    );
    let mut older = written.clone();
    older[0] = 0;
    assert_eq!(
        ManifestValue::decode(&older, &key),
        Err(ManifestError::OlderFormat(0))
    );
    // The serialized write carries the new version too.
    let mut ids = AssignedIds::default();
    ids.push_change_id(
        ChangeCounter {
            account_id: 6,
            group: SyncCollection::Email.change_group(),
        },
        9,
    );
    let (serialized, _) =
        ManifestWrite::for_account(index.clone(), key.clone(), ManifestFill::default(), 6)
            .serialize_with_ids(&ids)
            .unwrap();
    assert_eq!(serialized[0], 2);

    // Blob headers stay at version 1, independently of the manifest.
    let header = super::BlobHeader {
        kind: super::BlobKind::Content,
        tier: 2,
        segment: SegmentId([5; 16]),
        predecessor: Some((BlobHash([6; 32]), SegmentId([8; 16]))),
    };
    let encoded = header.encode();
    assert_eq!(encoded[0], super::SEARCH_FORMAT_V1);
    assert_eq!(super::BlobHeader::decode(&encoded).unwrap().0, header);
    let mut second = encoded;
    second[0] = 2;
    assert_eq!(
        super::BlobHeader::decode(&second),
        Err(super::FormatError::Version(2))
    );
}
