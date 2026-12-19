/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! Field 153 (`PrincipalField::ZeroAccessTokens`), the keyed token record, read offline.
//!
//! The key is a `ValueClass::Property` in column family `p`, as for field 152: `account u32 BE
//! | collection u8 (Principal = 7) | field u8 (153) | document u32 BE (0)`. Both `0.4.0-beta.1`
//! and the candidate write the value the same way (`token_write_store` in
//! `crates/common/src/za/tokens.rs`): one byte `TOKEN_RECORD_VERSION` (1), then the record as an
//! uncompressed hashed archive (`Archiver::with_compression(record, Compression::None)`): the
//! rkyv bytes of `vault::tokens::ZaTokenRecord`, a big-endian `u32` of their xxh3 hash, and the
//! marker `0xa0` (`MAGIC_MARKER | HASHED`, `crates/store/src/write/serialize.rs`). The record's
//! grant ids are the OAuth grants' registry ids. Only the grant ids are reported; wraps and
//! generations are not read beyond the archive's validation.

use crate::COLLECTION_PRINCIPAL;
use vault::tokens::{TOKEN_RECORD_VERSION, ZaTokenRecord};

pub const FIELD_ZERO_ACCESS_TOKENS: u8 = 153;
pub const TOKENS_FORMAT: &str = "upgrade-store-tokens 1";
const ARCHIVE_PLAIN_HASHED: u8 = 0x80 | 0x20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenGrants {
    pub account_id: u32,
    pub grants: Vec<u64>,
}

/// The account of a field 153 key in column family `p`, if `key` is one.
pub fn token_record_account(key: &[u8]) -> Option<u32> {
    (key.len() == 10
        && key[4] == COLLECTION_PRINCIPAL
        && key[5] == FIELD_ZERO_ACCESS_TOKENS
        && key[6..10] == [0, 0, 0, 0])
    .then(|| u32::from_be_bytes([key[0], key[1], key[2], key[3]]))
}

/// The sorted grant ids of a stored token record.
pub fn token_record_grants(value: &[u8]) -> Result<Vec<u64>, String> {
    let (&version, archive) = value.split_first().ok_or("empty token record")?;
    if version != TOKEN_RECORD_VERSION {
        return Err(format!("token record version {version}"));
    }
    let (&marker, contents) = archive.split_last().ok_or("empty token archive")?;
    if marker != ARCHIVE_PLAIN_HASHED {
        return Err(format!("token archive marker {marker:#04x}"));
    }
    let (body, hash) = contents
        .split_at_checked(contents.len().checked_sub(4).ok_or("short token archive")?)
        .ok_or("short token archive")?;
    if (xxhash_rust::xxh3::xxh3_64(body) as u32)
        .to_be_bytes()
        .as_slice()
        != hash
    {
        return Err("token archive hash mismatch".into());
    }
    let record = rkyv::from_bytes::<ZaTokenRecord, rkyv::rancor::Error>(body)
        .map_err(|_| "token archive does not validate")?;
    if record.version != TOKEN_RECORD_VERSION {
        return Err(format!("token record body version {}", record.version));
    }
    let mut grants: Vec<u64> = record.grants.iter().map(|grant| grant.grant_id).collect();
    grants.sort_unstable();
    if grants.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err("token record repeats a grant".into());
    }
    Ok(grants)
}

/// The report: a format line, one line per account, and a trailer with the count.
pub fn render_tokens(records: &[TokenGrants]) -> String {
    let mut out = format!("{TOKENS_FORMAT}\n");
    for record in records {
        let grants: Vec<String> = record.grants.iter().map(u64::to_string).collect();
        out.push_str(&format!(
            "field153 account={} grants={}\n",
            record.account_id,
            grants.join(",")
        ));
    }
    out.push_str(&format!("end field153={}\n", records.len()));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use vault::tokens::ZaTokenGrant;

    fn stored(grants: &[u64]) -> Vec<u8> {
        let record = ZaTokenRecord {
            version: TOKEN_RECORD_VERSION,
            binding: 9,
            grants: grants
                .iter()
                .map(|&grant_id| ZaTokenGrant {
                    grant_id,
                    refresh: Vec::new(),
                    access: Vec::new(),
                })
                .collect(),
        };
        let body = rkyv::to_bytes::<rkyv::rancor::Error>(&record)
            .unwrap()
            .to_vec();
        let mut value = vec![TOKEN_RECORD_VERSION];
        value.extend_from_slice(&body);
        value.extend_from_slice(&(xxhash_rust::xxh3::xxh3_64(&body) as u32).to_be_bytes());
        value.push(ARCHIVE_PLAIN_HASHED);
        value
    }

    #[test]
    fn a_token_record_lists_its_grants() {
        assert_eq!(token_record_grants(&stored(&[31, 7])).unwrap(), vec![7, 31]);
        assert_eq!(
            token_record_grants(&stored(&[])).unwrap(),
            Vec::<u64>::new()
        );
        let key = [0, 0, 0, 5, 7, 153, 0, 0, 0, 0];
        assert_eq!(token_record_account(&key), Some(5));
        for other in [
            [0, 0, 0, 5, 7, 152, 0, 0, 0, 0],
            [0, 0, 0, 5, 1, 153, 0, 0, 0, 0],
            [0, 0, 0, 5, 7, 153, 0, 0, 0, 1],
        ] {
            assert_eq!(token_record_account(&other), None);
        }
    }

    #[test]
    fn a_damaged_token_record_is_refused() {
        let good = stored(&[3]);
        let mut version = good.clone();
        version[0] = 2;
        let mut marker = good.clone();
        *marker.last_mut().unwrap() = 0x80;
        let mut hash = good.clone();
        let at = hash.len() - 2;
        hash[at] ^= 1;
        let repeated = stored(&[3, 3]);
        for value in [Vec::new(), vec![1], version, marker, hash, repeated] {
            assert!(token_record_grants(&value).is_err());
        }
        let text = render_tokens(&[TokenGrants {
            account_id: 4,
            grants: vec![1, 2],
        }]);
        assert_eq!(
            text,
            format!("{TOKENS_FORMAT}\nfield153 account=4 grants=1,2\nend field153=1\n")
        );
    }
}
