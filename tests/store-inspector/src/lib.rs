/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! Key layouts the two-binary upgrade harness reads from a stopped RocksDB store.
//!
//! Both `0.4.0-beta.1` (upstream 1.0.3) and the 1.2.3 candidate serialize these keys the
//! same way (`ValueClass::serialize_into` in `crates/store/src/write/key.rs`), without a
//! subspace byte: RocksDB keeps each subspace in its own column family, named by
//! `Subspace::name` (`crates/store/src/lib.rs`).
//!
//! - Field 152 (`PrincipalField::ZeroAccessSearch`), a `ValueClass::Property` in column family
//!   `p`: `account u32 BE | collection u8 (Principal = 7) | field u8 (152) | document u32 BE
//!   (0)`. The value is the manifest's raw bytes; its first byte is the manifest version.
//! - A Principal/document-0 blob link (`BlobOp::Link` to `BlobLink::Document`) in column family
//!   `k`: `hash (32 bytes) | account u32 BE | collection u8 (7) | document u32 BE (0)`. Links to
//!   an id (`hash | u64`, 40 bytes), temporary links (`hash | account | until u64`, 44 bytes)
//!   and commits (`hash`, 32 bytes) have other lengths.
//!
//! `leak` holds the leak scan's decoder and report, `raw` the raw pass over the store's files,
//! `terms` the search index's term keys by account, and `tokens` field 153's reader.

pub mod leak;
pub mod raw;
pub mod terms;
pub mod tokens;

pub const PROPERTY_CF: &str = "p";
pub const BLOB_LINK_CF: &str = "k";
pub const COLLECTION_PRINCIPAL: u8 = 7;
pub const FIELD_ZERO_ACCESS_SEARCH: u8 = 152;
pub const BLOB_HASH_LEN: usize = 32;
/// The first line of every report; the harness refuses any other format.
pub const FORMAT: &str = "upgrade-store-inspector 1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub account_id: u32,
    pub len: usize,
    pub first: Option<u8>,
    /// The manifest's kind byte and content head, when its inventory decodes.
    pub head: Option<Head>,
}

/// A manifest's kind (`1` index, `2` destroying marker) and its content head's blob hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Head {
    pub kind: u8,
    pub content: Option<[u8; BLOB_HASH_LEN]>,
}

/// Bytes of an index manifest before its inventory (`Manifest::encode_fields` in
/// `crates/store/src/za_search/manifest.rs`, the same in versions 1 and 2): the version and
/// kind bytes, `revision` u32, the newest row's revision u32 and change id u64, the
/// `indexed_to` checkpoint (u64, u32, u8) and `epoch` u64.
const INDEX_PREFIX: usize = 2 + 4 + 4 + 8 + 13 + 8;
/// A thread blob entry of the inventory: segment (16), hash (32), size u32.
const THREAD_ENTRY: usize = 16 + 32 + 4;

/// The kind and content head of a version 1 or 2 manifest (`encode_inventory`: a thread blob
/// count, the entries, then an optional content head whose first 32 bytes are its hash).
pub fn head(value: &[u8]) -> Option<Head> {
    let kind = *value.get(1)?;
    let start = match (value.first()?, kind) {
        (1 | 2, 1) => INDEX_PREFIX,
        (1 | 2, 2) => 2,
        _ => return None,
    };
    let count = usize::from(*value.get(start)?);
    let flag = start + 1 + count * THREAD_ENTRY;
    let content = match value.get(flag)? {
        0 => None,
        1 => Some(
            value
                .get(flag + 1..flag + 1 + BLOB_HASH_LEN)?
                .try_into()
                .ok()?,
        ),
        _ => return None,
    };
    Some(Head { kind, content })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrincipalLink {
    pub account_id: u32,
    pub hash: [u8; BLOB_HASH_LEN],
}

/// Field 152 of an account, if `key` in column family `p` is one.
pub fn manifest(key: &[u8], value: &[u8]) -> Option<Manifest> {
    if key.len() == 10
        && key[4] == COLLECTION_PRINCIPAL
        && key[5] == FIELD_ZERO_ACCESS_SEARCH
        && key[6..10] == [0, 0, 0, 0]
    {
        Some(Manifest {
            account_id: u32::from_be_bytes(key[0..4].try_into().ok()?),
            len: value.len(),
            first: value.first().copied(),
            head: head(value),
        })
    } else {
        None
    }
}

/// A Principal/document-0 blob link, if `key` in column family `k` is one.
pub fn principal_link(key: &[u8]) -> Option<PrincipalLink> {
    let suffix = &key.get(BLOB_HASH_LEN..)?;
    if key.len() == BLOB_HASH_LEN + 9
        && suffix[4] == COLLECTION_PRINCIPAL
        && suffix[5..9] == [0, 0, 0, 0]
    {
        Some(PrincipalLink {
            account_id: u32::from_be_bytes(suffix[0..4].try_into().ok()?),
            hash: key[..BLOB_HASH_LEN].try_into().ok()?,
        })
    } else {
        None
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The report: a format line, one line per finding, and a trailer with the counts.
pub fn render(manifests: &[Manifest], links: &[PrincipalLink]) -> String {
    let mut out = String::new();
    out.push_str(FORMAT);
    out.push('\n');
    for manifest in manifests {
        out.push_str(&format!(
            "field152 account={} len={} first={}\n",
            manifest.account_id,
            manifest.len,
            manifest
                .first
                .map_or_else(|| "none".to_string(), |first| hex(&[first]))
        ));
        if let Some(head) = &manifest.head {
            out.push_str(&format!(
                "head account={} kind={} content={}\n",
                manifest.account_id,
                hex(&[head.kind]),
                head.content
                    .as_ref()
                    .map_or_else(|| "none".to_string(), |hash| hex(hash))
            ));
        }
    }
    for link in links {
        out.push_str(&format!(
            "link account={} hash={}\n",
            link.account_id,
            hex(&link.hash)
        ));
    }
    out.push_str(&format!(
        "end field152={} links={}\n",
        manifests.len(),
        links.len()
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn property_key(account: u32, collection: u8, field: u8, document: u32) -> Vec<u8> {
        [
            account.to_be_bytes().as_slice(),
            &[collection, field],
            &document.to_be_bytes(),
        ]
        .concat()
    }

    #[test]
    fn field_152_is_recognised_only_at_principal_document_zero() {
        let found = manifest(&property_key(9, 7, 152, 0), &[2, 0xaa]).unwrap();
        assert_eq!(
            found,
            Manifest {
                account_id: 9,
                len: 2,
                first: Some(2),
                head: None
            }
        );
        assert!(manifest(&property_key(9, 7, 151, 0), &[1]).is_none());
        assert!(manifest(&property_key(9, 1, 152, 0), &[1]).is_none());
        assert!(manifest(&property_key(9, 7, 152, 1), &[1]).is_none());
        assert!(manifest(&property_key(9, 7, 152, 0)[..9], &[1]).is_none());
        assert_eq!(
            manifest(&property_key(1, 7, 152, 0), &[]).unwrap().first,
            None
        );
    }

    #[test]
    fn the_head_of_an_index_and_a_destroying_marker_decodes() {
        let entry = [[3u8; 16].as_slice(), &[4; 32], &9u32.to_le_bytes()].concat();
        let content = [
            [5u8; 32].as_slice(),
            &[6; 16],
            &1u32.to_le_bytes(),
            &2u64.to_le_bytes(),
        ]
        .concat();
        let inventory = [[1u8].as_slice(), &entry, &[1], &content].concat();
        for version in [1u8, 2] {
            let index = [
                [version, 1].as_slice(),
                &[0; INDEX_PREFIX - 2],
                &inventory,
                &[0; 40],
            ]
            .concat();
            assert_eq!(
                head(&index),
                Some(Head {
                    kind: 1,
                    content: Some([5; 32])
                })
            );
            let marker = [[version, 2].as_slice(), &inventory].concat();
            assert_eq!(head(&marker).unwrap().content, Some([5; 32]));
            assert_eq!(head(&marker).unwrap().kind, 2);
            let empty = [[version, 2].as_slice(), &[0, 0]].concat();
            assert_eq!(
                head(&empty),
                Some(Head {
                    kind: 2,
                    content: None
                })
            );
        }
        assert_eq!(head(&[3, 1]), None);
        assert_eq!(head(&[1, 2, 1]), None);
        let text = render(
            &[manifest(
                &property_key(4, 7, 152, 0),
                &[1, 2, 0, 1, 7]
                    .iter()
                    .copied()
                    .chain([7u8; 31])
                    .collect::<Vec<_>>(),
            )
            .unwrap()],
            &[],
        );
        assert_eq!(
            text.lines().nth(2).unwrap(),
            format!("head account=4 kind=02 content={}", "07".repeat(32))
        );
    }

    #[test]
    fn principal_links_are_told_from_other_link_shapes() {
        let hash = [0x5a; BLOB_HASH_LEN];
        let document = [
            hash.as_slice(),
            &3u32.to_be_bytes(),
            &[7],
            &0u32.to_be_bytes(),
        ]
        .concat();
        assert_eq!(
            principal_link(&document),
            Some(PrincipalLink {
                account_id: 3,
                hash
            })
        );
        let other_collection = [
            hash.as_slice(),
            &3u32.to_be_bytes(),
            &[1],
            &0u32.to_be_bytes(),
        ]
        .concat();
        let other_document = [
            hash.as_slice(),
            &3u32.to_be_bytes(),
            &[7],
            &4u32.to_be_bytes(),
        ]
        .concat();
        let id_link = [hash.as_slice(), &7u64.to_be_bytes()].concat();
        let temporary = [hash.as_slice(), &3u32.to_be_bytes(), &9u64.to_be_bytes()].concat();
        for key in [
            other_collection,
            other_document,
            id_link,
            temporary,
            hash.to_vec(),
        ] {
            assert!(principal_link(&key).is_none());
        }
    }

    #[test]
    fn the_report_ends_with_its_counts() {
        let text = render(
            &[Manifest {
                account_id: 4,
                len: 10,
                first: Some(1),
                head: None,
            }],
            &[PrincipalLink {
                account_id: 4,
                hash: [1; BLOB_HASH_LEN],
            }],
        );
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], FORMAT);
        assert_eq!(lines[1], "field152 account=4 len=10 first=01");
        assert_eq!(lines[2], format!("link account=4 hash={}", "01".repeat(32)));
        assert_eq!(lines[3], "end field152=1 links=1");
    }
}
