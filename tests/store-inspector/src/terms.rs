/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! The search index's term keys (column family `z`, `Subspace::SearchTerm`), by account.
//!
//! An account's term key (`crates/store/src/write/key.rs`, `SearchIndexClass::Term`;
//! `crates/store/src/search/codec.rs`, `account_term_block_key`) is
//! `index u8 | account u32 BE | group u8 | term | length u8 | field u8 | block u16 BE`, where the
//! index is `SearchIndex::to_u8` (Email 0, Calendar 1, Contacts 2, File 3; Tracing 4 is global
//! and keyed `index | field | term | length | block`), and the term is a `CheekyHash` key
//! (`crates/utils/src/cheeky_hash.rs`): a token of 16 bytes or fewer stored as it is, a longer
//! one as its 16-byte xxh3-128. The length byte is the token's length (capped at 255), so a
//! term is inline exactly when its length byte is at most 16 and equals the term's length.
//!
//! A marker `za-upgrade-<kind>-<16 hex>` is never a term whole (the word tokenizer splits it at
//! each dash), but its 16-hex token is one, stored inline. The report counts every account's
//! term keys per index and, for each marker whose last dash-separated part is 16 lowercase hex
//! digits, the term keys whose inline term is exactly that token.

use crate::leak::Marker;
use std::collections::BTreeMap;

pub const TERMS_FORMAT: &str = "upgrade-store-terms 1";
pub const TERM_CF: &str = "z";

const ACCOUNT_TERM_BASE_LEN: usize = 6;
/// The account term key's bytes after the term: length, field, block.
const TERM_TAIL_LEN: usize = 4;
const INLINE_MAX: usize = 16;
const TRACING_INDEX: u8 = 4;

pub fn index_name(index: u8) -> &'static str {
    match index {
        0 => "email",
        1 => "calendar",
        2 => "contacts",
        3 => "file",
        _ => "other",
    }
}

/// One account term key: its index, account and term (inline or hashed).
#[derive(Debug, PartialEq, Eq)]
pub struct AccountTerm<'x> {
    pub index: u8,
    pub account: u32,
    pub term: &'x [u8],
    pub inline: bool,
}

pub enum KeyShape<'x> {
    Account(AccountTerm<'x>),
    Global,
    Malformed,
}

pub fn parse(key: &[u8]) -> KeyShape<'_> {
    let Some(&index) = key.first() else {
        return KeyShape::Malformed;
    };
    if index == TRACING_INDEX {
        return KeyShape::Global;
    }
    if index > TRACING_INDEX || key.len() < ACCOUNT_TERM_BASE_LEN + 1 + TERM_TAIL_LEN {
        return KeyShape::Malformed;
    }
    let account = u32::from_be_bytes(key[1..5].try_into().unwrap());
    let term = &key[ACCOUNT_TERM_BASE_LEN..key.len() - TERM_TAIL_LEN];
    let length = key[key.len() - TERM_TAIL_LEN] as usize;
    let inline = if length <= INLINE_MAX {
        if term.len() != length {
            return KeyShape::Malformed;
        }
        true
    } else {
        if term.len() != INLINE_MAX {
            return KeyShape::Malformed;
        }
        false
    };
    KeyShape::Account(AccountTerm {
        index,
        account,
        term,
        inline,
    })
}

/// A marker's searchable token: its last dash-separated part when that is 16 lowercase hex
/// digits.
pub fn marker_token(marker: &[u8]) -> Option<&[u8]> {
    let token = marker.rsplit(|&b| b == b'-').next()?;
    (token.len() == INLINE_MAX
        && token
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b)))
    .then_some(token)
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AccountCounts {
    pub keys: u64,
    pub inline: u64,
    pub hashed: u64,
}

#[derive(Default)]
pub struct TermScan {
    pub accounts: BTreeMap<(u8, u32), AccountCounts>,
    pub tokens: BTreeMap<(String, u8, u32), u64>,
    pub global: u64,
    pub malformed: u64,
    pub keys: u64,
}

impl TermScan {
    pub fn add(&mut self, markers: &[Marker], key: &[u8]) {
        self.keys += 1;
        match parse(key) {
            KeyShape::Global => self.global += 1,
            KeyShape::Malformed => self.malformed += 1,
            KeyShape::Account(term) => {
                let counts = self.accounts.entry((term.index, term.account)).or_default();
                counts.keys += 1;
                if term.inline {
                    counts.inline += 1;
                    for marker in markers {
                        if marker_token(&marker.bytes) == Some(term.term) {
                            *self
                                .tokens
                                .entry((marker.label.clone(), term.index, term.account))
                                .or_default() += 1;
                        }
                    }
                } else {
                    counts.hashed += 1;
                }
            }
        }
    }

    /// The report: a format line, a line per marker without a searchable token, per index and
    /// account, per token found, and a trailer. Markers appear by label only.
    pub fn render(&self, markers: &[Marker]) -> String {
        let mut out = format!("{TERMS_FORMAT}\n");
        for marker in markers {
            if marker_token(&marker.bytes).is_none() {
                out.push_str(&format!("untokened label={}\n", marker.label));
            }
        }
        for ((index, account), counts) in &self.accounts {
            out.push_str(&format!(
                "account index={} account={account} keys={} inline={} hashed={}\n",
                index_name(*index),
                counts.keys,
                counts.inline,
                counts.hashed
            ));
        }
        for ((label, index, account), keys) in &self.tokens {
            out.push_str(&format!(
                "token label={label} index={} account={account} keys={keys}\n",
                index_name(*index)
            ));
        }
        out.push_str(&format!(
            "end keys={} accounts={} global={} malformed={}\n",
            self.keys,
            self.accounts.len(),
            self.global,
            self.malformed
        ));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::leak::parse_markers;

    /// An account term key as `account_term_block_key` writes it.
    fn key(index: u8, account: u32, group: u8, token: &[u8], field: u8, block: u16) -> Vec<u8> {
        let mut key = vec![index];
        key.extend_from_slice(&account.to_be_bytes());
        key.push(group);
        if token.len() <= INLINE_MAX {
            key.extend_from_slice(token);
        } else {
            key.extend_from_slice(&xxhash_rust::xxh3::xxh3_128(token).to_be_bytes());
        }
        key.push(token.len().min(255) as u8);
        key.push(field);
        key.extend_from_slice(&block.to_be_bytes());
        key
    }

    fn markers() -> Vec<Marker> {
        parse_markers(
            "control-mail za-upgrade-control-0123456789abcdef\n\
             private-mail za-upgrade-private-fedcba9876543210\n\
             needle-text za-upgrade-search-needle-term\n",
        )
        .unwrap()
    }

    #[test]
    fn tokens_are_the_last_sixteen_hex_digits() {
        assert_eq!(
            marker_token(b"za-upgrade-control-0123456789abcdef"),
            Some(&b"0123456789abcdef"[..])
        );
        assert_eq!(marker_token(b"za-upgrade-control-0123456789ABCDEF"), None);
        assert_eq!(marker_token(b"za-upgrade-control-0123456789abcde"), None);
        assert_eq!(marker_token(b"za-upgrade-search-needle-term"), None);
    }

    #[test]
    fn account_keys_are_counted_and_inline_tokens_matched() {
        let markers = markers();
        let mut scan = TermScan::default();
        scan.add(&markers, &key(0, 7, 0, b"0123456789abcdef", 3, 0));
        scan.add(&markers, &key(0, 7, 0, b"0123456789abcdef", 4, 1));
        scan.add(&markers, &key(0, 7, 0, b"upgrade", 3, 0));
        scan.add(&markers, &key(0, 7, 1, b"subject za-upgrade-control", 9, 0));
        scan.add(&markers, &key(1, 7, 0, b"0123456789abcdef", 2, 0));
        // A private token held by another account, and a hashed term whose hash prefix is
        // unrelated: only the inline equality counts.
        scan.add(&markers, &key(0, 9, 0, b"fedcba9876543210", 3, 0));
        scan.add(&markers, &key(0, 9, 0, b"fedcba9876543210-more", 3, 0));
        // A global Tracing key and a short key.
        scan.add(&markers, &[4, 1, b'x', 1, 0, 0]);
        scan.add(&markers, &[0, 0, 0]);
        let report = scan.render(&markers);
        assert!(
            !report.contains("0123456789abcdef"),
            "the report names a token"
        );
        assert_eq!(
            report.lines().collect::<Vec<_>>(),
            [
                TERMS_FORMAT,
                "untokened label=needle-text",
                "account index=email account=7 keys=4 inline=3 hashed=1",
                "account index=email account=9 keys=2 inline=1 hashed=1",
                "account index=calendar account=7 keys=1 inline=1 hashed=0",
                "token label=control-mail index=email account=7 keys=2",
                "token label=control-mail index=calendar account=7 keys=1",
                "token label=private-mail index=email account=9 keys=1",
                "end keys=9 accounts=3 global=1 malformed=1",
            ]
        );
    }

    #[test]
    fn a_length_byte_that_disagrees_with_the_term_is_malformed() {
        let mut bad = key(0, 7, 0, b"abc", 3, 0);
        bad[ACCOUNT_TERM_BASE_LEN + 3] = 5;
        assert!(matches!(parse(&bad), KeyShape::Malformed));
        let mut hashed = key(0, 7, 0, &[b'x'; 40], 3, 0);
        hashed.remove(ACCOUNT_TERM_BASE_LEN);
        assert!(matches!(parse(&hashed), KeyShape::Malformed));
        assert!(matches!(
            parse(&[9, 0, 0, 0, 1, 0, 1, 1, 0, 0, 0]),
            KeyShape::Malformed
        ));
    }
}
