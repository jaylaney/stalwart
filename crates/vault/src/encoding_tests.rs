/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! Persisted layouts of the records kept in principal fields 150 (vault),
//! 151 (pins) and 153 (tokens), pinned to the bytes of the released fork
//! (fork-v0.4.0-beta.1, `adb417777`). The type definitions, the rkyv version
//! (0.8.18) and its features (`little_endian`, `unaligned`) are unchanged
//! between that release and the v1.2.3 integration, so the literals below are
//! the released encoding. Each fixture decodes the literal and checks that
//! the current code encodes the same value to the same bytes: a layout change
//! fails here before it reaches a store holding released data.

use crate::{
    keys::Secret,
    pins::{
        PIN_RECORD_VERSION, PinSource, ZaInstances, ZaPin, ZaPinRecord, ZaWithheld,
        open_pin_record, seal_pin_record,
    },
    record::{AppWrap, VAULT_RECORD_VERSION, VaultRecord, VaultState, WrapState},
    tokens::{TOKEN_RECORD_VERSION, ZaAccessEntry, ZaRefreshEntry, ZaTokenGrant, ZaTokenRecord},
};

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(text: &str) -> Vec<u8> {
    let text: Vec<u8> = text
        .bytes()
        .filter(|ch| !ch.is_ascii_whitespace())
        .collect();
    text.chunks(2)
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect()
}

/// The archive of `value` and its decode of the released literal.
fn check<T>(value: &T, released: &str)
where
    T: PartialEq
        + rkyv::Archive
        + for<'a> rkyv::Serialize<
            rkyv::api::high::HighSerializer<
                rkyv::util::AlignedVec,
                rkyv::ser::allocator::ArenaHandle<'a>,
                rkyv::rancor::Error,
            >,
        >,
    T::Archived: for<'a> rkyv::bytecheck::CheckBytes<rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>>
        + rkyv::Deserialize<T, rkyv::api::high::HighDeserializer<rkyv::rancor::Error>>,
{
    let encoded = rkyv::to_bytes::<rkyv::rancor::Error>(value).unwrap();
    assert_eq!(hex(&encoded), released, "the current encoding");
    let mut aligned = rkyv::util::AlignedVec::<16>::new();
    aligned.extend_from_slice(&unhex(released));
    let decoded =
        rkyv::from_bytes::<T, rkyv::rancor::Error>(&aligned).expect("the released bytes decode");
    assert!(decoded == *value, "the released bytes decode to the value");
}

pub(crate) fn vault_record() -> VaultRecord {
    VaultRecord {
        version: VAULT_RECORD_VERSION,
        revision: 0x0102_0304_0506_0708,
        state: VaultState::Active,
        salt: vec![0x11; 16],
        argon2_m_cost_kib: 65536,
        argon2_t_cost: 3,
        argon2_p_cost: 1,
        verifier_hash: vec![0x22; 4],
        totp_url: Some("otpauth://totp/x?secret=ABC".into()),
        password_wrap: vec![0x33; 3],
        recovery_wrap: vec![0x44; 9],
        app_wraps: vec![
            AppWrap {
                credential_id: 9,
                wrap: vec![0x55; 2],
                state: WrapState::Pending,
                created: -1,
                publication_id: 42,
            },
            AppWrap {
                credential_id: 10,
                wrap: Vec::new(),
                state: WrapState::Published,
                created: 1_700_000_000,
                publication_id: u64::MAX,
            },
        ],
        public_key: vec![0x66; 1],
        private_key_wrap: vec![0x77; 2],
        setup_token_hash: vec![0x88; 1],
        setup_token_expires: 1_800_000_000,
    }
}

pub(crate) fn token_record() -> ZaTokenRecord {
    ZaTokenRecord {
        version: TOKEN_RECORD_VERSION,
        binding: 0x1122_3344_5566_7788,
        grants: vec![
            ZaTokenGrant {
                grant_id: 5,
                refresh: vec![
                    ZaRefreshEntry {
                        generation: 2,
                        wrap: vec![0xA1; 3],
                        next: Some(vec![0xA2; 2]),
                        expires: 1_900_000_000,
                    },
                    ZaRefreshEntry {
                        generation: 3,
                        wrap: vec![0xA3; 1],
                        next: None,
                        expires: 1_900_000_001,
                    },
                ],
                access: vec![ZaAccessEntry {
                    tag: [0xB1; 8],
                    wrap: vec![0xB2; 2],
                    expires: 1_800_000_000,
                }],
            },
            ZaTokenGrant {
                grant_id: u64::MAX,
                refresh: Vec::new(),
                access: Vec::new(),
            },
        ],
    }
}

pub(crate) fn pin_record() -> ZaPinRecord {
    ZaPinRecord {
        version: PIN_RECORD_VERSION,
        revision: 4,
        pins: vec![
            ZaPin {
                address: "a@b.c".into(),
                public_key: [0xC1; 32],
                pinned_at: 1_700_000_001,
                source: PinSource::FirstUse,
            },
            ZaPin {
                address: "longer.address@example.com".into(),
                public_key: [0xC2; 32],
                pinned_at: -2,
                source: PinSource::Confirmed,
            },
        ],
        withheld: vec![ZaWithheld {
            document_id: 77,
            uid: "uid-1".into(),
            address: "attendee@example.org".into(),
            since: 1_700_000_002,
            refusal_id: 0xDEAD_BEEF,
            instances: ZaInstances {
                master: true,
                keys: vec![(1_700_000_100, false), (-5, true)],
                all: false,
            },
        }],
        key_repaired_at: Some(1_700_000_003),
    }
}

const VAULT_RECORD_V1: &str = concat!(
    "11111111111111111111111111111111222222226f7470617574683a2f2f746f74702f783f7365637265743d41424333",
    "3333444444444444444444555509000000faffffff0200000000ffffffffffffffff2a000000000000000a000000dfff",
    "ffff000000000100f1536500000000ffffffffffffffff66777788010807060504030201017bffffff10000000000001",
    "00030000000100000077ffffff04000000019b00000072ffffff85ffffff0300000080ffffff0900000083ffffff0200",
    "0000b5ffffff01000000aeffffff02000000a8ffffff0100000000d2496b00000000",
);

const TOKEN_RECORD_V1: &str = concat!(
    "a1a1a1a2a2a30200000000000000f2ffffff0300000001ecffffff0200000000b33f71000000000300000000000000d6",
    "ffffff0100000000000000000000000001b33f7100000000b2b2b1b1b1b1b1b1b1b1f6ffffff0200000000d2496b0000",
    "000005000000000000009cffffff02000000d8ffffff01000000ffffffffffffffffe0ffffff00000000d8ffffff0000",
    "0000018877665544332211c7ffffff02000000",
);

const PIN_RECORD_V1: &str = concat!(
    "6c6f6e6765722e61646472657373406578616d706c652e636f6d6140622e63ffffffc1c1c1c1c1c1c1c1c1c1c1c1c1c1",
    "c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c101f1536500000000009a000000b5ffffffc2c2c2c2c2c2c2c2c2c2c2c2c2",
    "c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2feffffffffffffff01617474656e646565406578616d706c652e6f7267",
    "64f153650000000000fbffffffffffffff014d0000007569642d31ffffff94000000ceffffff02f1536500000000efbe",
    "adde0000000001c9ffffff020000000001040000000000000041ffffff02000000c1ffffff010000000103f153650000",
    "0000",
);

/// A record sealed by `seal_pin_record` under `PIN_MK` for account 7: the
/// nonce is random, so the released bytes are a value captured by running
/// the released code.
const SEALED_PIN_RECORD_V1: &str = concat!(
    "907fbbe8df78ff16605ac2cb2a4cb9878d5783dd14a194402af805e1d1dca596dc886b737cf0e7f63557f455eccbd5c5",
    "697c94b864d812233daa75aba3f081c76dd3946dbd6fc414b1a1a7b349d241b56b9d5e53cf1f83cafcdd4ad4ab939255",
    "022e2a2c8f561f0c9aeeca09c439d73bfeffb31eff9e319a752c7a224ec4fca487a52aac115ab75e627a936fb446b17a",
    "0ae9ca33cdff5c6549cd6acff4e9c40af2a03bf403cf73c4cc8e715ae36f5e6fc31be7a82daeedb3e596726a179b57fb",
    "3545e616bbc1cf1a9600b78be765f1ef3d37c16455f907126aa2309f71a2f647a166e90315b1bd05b189e2cd4d575dea",
    "991cd18133c7a54a7017b5cf6677cf7935f7b326f65661949836c29bf05ef694c4705c2511cf7856687267d11dba284e",
    "309c88c5959fb10d",
);

const PIN_MK: [u8; 32] = [0x5C; 32];

#[test]
fn released_vault_record_layout() {
    check(&vault_record(), VAULT_RECORD_V1);
}

#[test]
fn released_token_record_layout() {
    check(&token_record(), TOKEN_RECORD_V1);
}

#[test]
fn released_pin_record_layout() {
    check(&pin_record(), PIN_RECORD_V1);
}

#[test]
fn released_sealed_pin_record_opens() {
    let mk = Secret::from_bytes(PIN_MK);
    let sealed = unhex(SEALED_PIN_RECORD_V1);
    assert!(open_pin_record(&sealed, &mk, 7) == Some(pin_record()));
    // Bound to the account and the key.
    assert!(open_pin_record(&sealed, &mk, 8).is_none());
    assert!(open_pin_record(&sealed, &Secret::from_bytes([0x5D; 32]), 7).is_none());
    // A fresh seal of the same record opens to it as well.
    let fresh = seal_pin_record(&pin_record(), &mk, 7);
    assert_eq!(fresh.len(), sealed.len());
    assert!(open_pin_record(&fresh, &mk, 7) == Some(pin_record()));
}
