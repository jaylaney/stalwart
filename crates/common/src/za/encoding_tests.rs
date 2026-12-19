/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! Zero-access fork: what the released fork (fork-v0.4.0-beta.1, `adb417777`)
//! persisted or derived through `common`, pinned for the upstream merges that
//! follow it: the schema version the OSS product writes, the account flag bit
//! of a key account (in memory only, never stored) and the stored vault and
//! token records, as the store readers decode them from the released bytes.

use crate::{
    DATABASE_SCHEMA_OSS_FLAG, DATABASE_SCHEMA_VERSION, DATABASE_SCHEMA_VERSION_BASE,
    auth::{
        ACCOUNT_IS_EQUIPMENT, ACCOUNT_IS_KEY_ACCOUNT, ACCOUNT_IS_ROOM, ACCOUNT_IS_USER,
        ACCOUNT_TYPE_MASK, AccountCache, vault::vault_read_store,
    },
    za::tokens::token_read_store,
};
use store::{
    Serialize, SerializeInfallible, Store,
    backend::ephemeral::EphemeralStore,
    write::{Archiver, BatchBuilder, Compression, ValueClass},
};
use types::{collection::Collection, field::PrincipalField};
use vault::{
    record::{AppWrap, VAULT_RECORD_VERSION, VaultRecord, VaultState, WrapState},
    tokens::{TOKEN_RECORD_VERSION, ZaAccessEntry, ZaRefreshEntry, ZaTokenGrant, ZaTokenRecord},
};

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[test]
fn released_schema_version() {
    assert_eq!(DATABASE_SCHEMA_VERSION_BASE, 7);
    assert_eq!(DATABASE_SCHEMA_OSS_FLAG, 1 << 31);
    // The shipping product is built without `enterprise`; the unit tests run
    // with it, where the version is the base alone.
    #[cfg(not(feature = "enterprise"))]
    assert_eq!(DATABASE_SCHEMA_VERSION.serialize(), [0x80, 0, 0, 7]);
    #[cfg(feature = "enterprise")]
    assert_eq!(DATABASE_SCHEMA_VERSION.serialize(), [0, 0, 0, 7]);
    assert_eq!(
        (DATABASE_SCHEMA_VERSION_BASE | DATABASE_SCHEMA_OSS_FLAG).serialize(),
        [0x80, 0, 0, 7]
    );
}

/// Bit 9 marks a key account in the account cache. It is disjoint from
/// upstream's type bits, so it changes no type decision, and it is never
/// stored (the cache swap snapshot does not carry flags).
#[test]
fn key_account_flag_is_bit_9_and_disjoint() {
    assert_eq!(ACCOUNT_IS_KEY_ACCOUNT, 1 << 9);
    assert_eq!(ACCOUNT_TYPE_MASK & ACCOUNT_IS_KEY_ACCOUNT, 0);
    for flags in [ACCOUNT_IS_USER, ACCOUNT_IS_ROOM, ACCOUNT_IS_EQUIPMENT, 0] {
        let plain = AccountCache {
            flags,
            ..Default::default()
        };
        let key = AccountCache {
            flags: flags | ACCOUNT_IS_KEY_ACCOUNT,
            ..Default::default()
        };
        assert!(!plain.is_key_account());
        assert!(key.is_key_account());
        assert_eq!(plain.is_user_account(), key.is_user_account());
        assert_eq!(plain.is_group_account(), key.is_group_account());
        assert_eq!(plain.resource_kind(), key.resource_kind());
    }
}

fn vault_record() -> VaultRecord {
    VaultRecord {
        version: VAULT_RECORD_VERSION,
        revision: 12,
        state: VaultState::Active,
        salt: vec![0x11; 16],
        argon2_m_cost_kib: 65536,
        argon2_t_cost: 3,
        argon2_p_cost: 1,
        verifier_hash: vec![0x22; 32],
        totp_url: None,
        password_wrap: vec![0x33; 72],
        recovery_wrap: vec![0x44; 72],
        app_wraps: vec![AppWrap {
            credential_id: 4,
            wrap: vec![0x55; 72],
            state: WrapState::Published,
            created: 1_700_000_000,
            publication_id: 9,
        }],
        public_key: vec![0x66; 32],
        private_key_wrap: vec![0x77; 72],
        setup_token_hash: Vec::new(),
        setup_token_expires: 0,
    }
}

fn token_record() -> ZaTokenRecord {
    ZaTokenRecord {
        version: TOKEN_RECORD_VERSION,
        binding: 0x0123_4567_89ab_cdef,
        grants: vec![ZaTokenGrant {
            grant_id: 3,
            refresh: vec![ZaRefreshEntry {
                generation: 1,
                wrap: vec![0xA1; 72],
                next: None,
                expires: 1_900_000_000,
            }],
            access: vec![ZaAccessEntry {
                tag: [0xB1; 8],
                wrap: vec![0xB2; 72],
                expires: 1_800_000_000,
            }],
        }],
    }
}

async fn write_field(store: &Store, account_id: u32, field: PrincipalField, value: Vec<u8>) {
    let mut batch = BatchBuilder::new();
    batch
        .with_account_id(account_id)
        .with_collection(Collection::Principal)
        .with_document(0)
        .set(ValueClass::Property(field.into()), value);
    store.write_batch(&mut batch).await.unwrap();
}

/// The value bytes of field 150 and field 153 as the released fork wrote
/// them (the version byte, then the uncompressed archive with its trailer)
/// read back through the store readers to the same records.
#[tokio::test]
async fn released_vault_and_token_records_read_back() {
    // The writers' encoding of the same records is the released one.
    let encode = |version: u8, archive: Vec<u8>| {
        let mut bytes = vec![version];
        bytes.extend_from_slice(&archive);
        hex(&bytes)
    };
    let vault = Archiver::with_compression(vault_record(), Compression::None)
        .serialize()
        .unwrap();
    assert_eq!(encode(VAULT_RECORD_VERSION, vault), RELEASED_VAULT_VALUE);
    let token = Archiver::with_compression(token_record(), Compression::None)
        .serialize()
        .unwrap();
    assert_eq!(encode(TOKEN_RECORD_VERSION, token), RELEASED_TOKEN_VALUE);

    let store = EphemeralStore::open();
    write_field(
        &store,
        21,
        PrincipalField::ZeroAccessVault,
        unhex(RELEASED_VAULT_VALUE),
    )
    .await;
    let read = vault_read_store(&store, 21).await.unwrap().unwrap();
    assert!(read.record == vault_record(), "the released vault record");

    write_field(
        &store,
        21,
        PrincipalField::ZeroAccessTokens,
        unhex(RELEASED_TOKEN_VALUE),
    )
    .await;
    let read = token_read_store(&store, 21).await.unwrap();
    assert!(
        read.record == Some(token_record()),
        "the released token record"
    );
}

const RELEASED_VAULT_VALUE: &str = "0111111111111111111111111111111111222222222222222222222222222222222222222222222222222222222222222233333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333344444444444444444444444444444444444444444444444444444444444444444444444444444444444444444444444444444444444444444444444444444444444444444444444455555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555504000000b4ffffff480000000100f153650000000009000000000000006666666666666666666666666666666666666666666666666666666666666666777777777777777777777777777777777777777777777777777777777777777777777777777777777777777777777777777777777777777777777777777777777777777777777777010c000000000000000169feffff1000000000000100030000000100000065feffff2000000000000000000000000074feffff48000000b4feffff480000003cffffff0100000051ffffff2000000069ffffff48000000a9ffffff00000000000000000000000094ee419da0";
const RELEASED_TOKEN_VALUE: &str = "01a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a10100000000000000b0ffffff4800000000000000000000000000b33f7100000000b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b1b1b1b1b1b1b1b1b0ffffff4800000000d2496b00000000030000000000000077ffffff01000000d8ffffff0100000001efcdab8967452301dfffffff010000004003322da0";
