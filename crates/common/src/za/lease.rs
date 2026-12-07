/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! Invitations spec 6.3: the per-(account, UID) creation lease with fenced
//! commits. A key account's session that creates an event for a UID (a PUT
//! create here; the drain's import in plan 10) holds the lease from its
//! absence check through the insert, and the insert batch asserts that the
//! lease still holds this holder's exact value. An expired holder whose
//! lease was taken over therefore cannot commit; the duration only decides
//! how long a crashed holder blocks others.
//!
//! The key lives in the data store, written through `Server::store()` and
//! never through the in-memory store: the fenced commit needs the lease and
//! the event in one transaction. At 1.0 (ruling 24) it is a
//! `ValueClass::Any` key in `Subspace::System` whose first byte is
//! `store::ZA_UID_LEASE_PREFIX`. That subspace otherwise holds only the
//! schema version (key `0x00`), the cluster's node-id leases
//! (`0x01 || node id`) and the enterprise build's blob-mirror repair
//! records (`0x02`), and no upstream purge, account destruction,
//! change-log truncation or search-queue clear reaches it, so
//! `sweep_expired_uid_leases` (spec 6.3 step 4), run by the maintenance
//! task's purge step, is the only cleanup of lease keys; it clears each
//! expired lease with an assertion on the value it read. Protected DAV path
//! leases share the key and value shape with a separate digest domain.

use crate::auth::vault::RawValue;
use sha2::{Digest, Sha256};
use std::{sync::LazyLock, time::Duration};
use store::{
    IterateParams, Store, Subspace, U64_LEN, ValueKey, ZA_UID_LEASE_PREFIX, rand,
    write::{AnyClass, BatchBuilder, ValueClass, assert::AssertValue, now},
};
use trc::AddContext;
use xxhash_rust::xxh3::xxh3_64;

/// Lease duration when `ZA_UID_LEASE_SECS` is unset (spec 6.3).
pub const DEFAULT_LEASE_SECS: u64 = 30;
/// Upper bound of `ZA_UID_LEASE_SECS`; a larger value is clamped to it.
pub const MAX_LEASE_SECS: u64 = 3600;
/// Further attempts at a held lease, `LEASE_RETRY_WAIT` apart.
pub const LEASE_RETRIES: u32 = 20;
pub const LEASE_RETRY_WAIT: Duration = Duration::from_millis(50);
/// Length of the random fence token in a lease value.
pub const FENCE_LEN: usize = 16;
/// Prefix, account id (4 bytes), SHA-256 of the UID (32 bytes).
pub const LEASE_KEY_LEN: usize = 1 + 4 + 32;

static LEASE_SECS: LazyLock<u64> =
    LazyLock::new(|| lease_secs_from(std::env::var("ZA_UID_LEASE_SECS").ok().as_deref()));

/// `ZA_UID_LEASE_SECS`, in seconds, within `1..=MAX_LEASE_SECS`: unset,
/// malformed or zero uses the default; a value above `MAX_LEASE_SECS` is
/// clamped to it.
fn lease_secs_from(value: Option<&str>) -> u64 {
    value
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .map_or(DEFAULT_LEASE_SECS, |secs| secs.min(MAX_LEASE_SECS))
}

/// How long a new lease lasts: `ZA_UID_LEASE_SECS`, read once per process,
/// or in test builds the override a test set.
pub fn lease_secs() -> u64 {
    #[cfg(feature = "test_mode")]
    if let Some(secs) = crate::za::test_hooks::lease_secs_override() {
        return secs;
    }
    *LEASE_SECS
}

/// `ZA_UID_LEASE_PREFIX || account_id (u32 BE) || SHA-256(uid)`: fixed
/// length whatever the UID.
pub fn lease_key(account_id: u32, uid: &str) -> Vec<u8> {
    digest_key(account_id, Sha256::digest(uid.as_bytes()).as_slice())
}

fn dav_path_key(account_id: u32, calendar_id: u32, name: &str) -> Vec<u8> {
    let mut digest = Sha256::new();
    // A UID is UTF-8 and cannot begin with this domain byte.
    digest.update([0xff]);
    digest.update(calendar_id.to_be_bytes());
    digest.update(name.as_bytes());
    digest_key(account_id, digest.finalize().as_slice())
}

fn digest_key(account_id: u32, digest: &[u8]) -> Vec<u8> {
    let mut key = Vec::with_capacity(LEASE_KEY_LEN);
    key.push(ZA_UID_LEASE_PREFIX);
    key.extend_from_slice(&account_id.to_be_bytes());
    key.extend_from_slice(digest);
    key
}

/// The key range that holds every lease (`sweep_expired_uid_leases`
/// iterates it).
pub fn lease_key_range() -> (ValueKey<ValueClass>, ValueKey<ValueClass>) {
    (
        ValueKey::from(lease_class(vec![ZA_UID_LEASE_PREFIX])),
        ValueKey::from(lease_class(vec![ZA_UID_LEASE_PREFIX + 1])),
    )
}

/// The leading expiry of a lease value; `None` for a value too short to
/// hold one.
pub fn lease_value_expiry(value: &[u8]) -> Option<u64> {
    value
        .get(..U64_LEN)
        .and_then(|bytes| <[u8; U64_LEN]>::try_from(bytes).ok())
        .map(u64::from_be_bytes)
}

/// Spec 6.3 step 4, first half: every lease key whose expiry is at or below
/// `now`, with the hash of the value read. A value too short to hold an
/// expiry counts as expired, as `acquire` treats it.
pub async fn collect_expired_uid_leases(
    store: &Store,
    now: u64,
) -> trc::Result<Vec<(Vec<u8>, u64)>> {
    let (from, to) = lease_key_range();
    let mut expired = Vec::new();
    store
        .iterate(IterateParams::new(from, to), |key, value| {
            if lease_value_expiry(value).is_none_or(|expiry| expiry <= now) {
                expired.push((key.to_vec(), xxh3_64(value)));
            }
            Ok(true)
        })
        .await
        .caused_by(trc::location!())?;
    Ok(expired)
}

/// Spec 6.3 step 4, second half: clears each collected key, asserting the
/// value the sweep read, so a lease re-taken in between survives (its
/// clear loses the assertion and is skipped). One write per key: a lost
/// assertion must not undo the others. Returns how many were cleared.
pub async fn clear_uid_leases(store: &Store, expired: Vec<(Vec<u8>, u64)>) -> trc::Result<usize> {
    let mut cleared = 0;
    for (key, hash) in expired {
        let mut batch = BatchBuilder::new();
        batch.assert_value(lease_class(key.clone()), AssertValue::Hash(hash));
        batch.clear(lease_class(key));
        match store.write_batch(&mut batch).await {
            Ok(_) => cleared += 1,
            Err(err) if err.is_assertion_failure() => {}
            Err(err) => return Err(err.caused_by(trc::location!())),
        }
    }
    Ok(cleared)
}

/// Spec 6.3 step 4: the sweep the maintenance task runs on the data store,
/// whatever the lookup backend.
pub async fn sweep_expired_uid_leases(store: &Store) -> trc::Result<usize> {
    let expired = collect_expired_uid_leases(store, now()).await?;
    clear_uid_leases(store, expired).await
}

/// The subspace that holds every lease (ruling 24).
pub const LEASE_SUBSPACE: Subspace = Subspace::System;

/// Every first byte upstream assigns: the in-memory store's `KV_*` prefixes
/// and the `SystemKind` keys that share `Subspace::System` with the leases.
/// A merge that adds a `KV_*` constant or a `SystemKind` variant adds it here.
const UPSTREAM_KEY_PREFIXES: &[u8] = &[
    crate::KV_ACME,
    crate::KV_OAUTH,
    crate::KV_RATE_LIMIT_RCPT,
    crate::KV_RATE_LIMIT_SCAN,
    crate::KV_RATE_LIMIT_LOITER,
    crate::KV_RATE_LIMIT_AUTH,
    crate::KV_RATE_LIMIT_SMTP,
    crate::KV_RATE_LIMIT_CONTACT,
    crate::KV_RATE_LIMIT_HTTP_AUTHENTICATED,
    crate::KV_RATE_LIMIT_HTTP_ANONYMOUS,
    crate::KV_RATE_LIMIT_IMAP,
    crate::KV_QUOTA_BLOB,
    crate::KV_RATE_LIMIT_AVAILABILITY,
    crate::KV_GREYLIST,
    crate::KV_LOCK_QUEUE_MESSAGE,
    crate::KV_LOCK_TASK,
    crate::KV_LOCK_DAV,
    crate::KV_LOCK_SEARCH_INDEX,
    crate::KV_OAUTH_CIMD,
    crate::KV_RATE_LIMIT_CIMD,
    crate::KV_KEY_LOOKUP,
    crate::KV_LOCK_RESOURCE_BOOKING,
    crate::KV_LOCK_CREATE,
    // `KV_EXCHANGE_SESSION`, `KV_LOCK_EXCHANGE_SESSION`, `KV_EXCHANGE_SUBMIT`
    // and `KV_LOCK_EXCHANGE_SUBMIT` (23-26) exist only with `exchange`.
    23,
    24,
    25,
    26,
    store::write::key::SystemKind::SchemaVersion as u8,
    store::write::key::SystemKind::NodeId as u8,
    // `SystemKind::BlobMirrorRepair` exists only with `enterprise`.
    2,
];

const _: () = {
    let mut i = 0;
    while i < UPSTREAM_KEY_PREFIXES.len() {
        assert!(UPSTREAM_KEY_PREFIXES[i] < ZA_UID_LEASE_PREFIX);
        i += 1;
    }
    // Room for upstream's sequential ranges to grow.
    assert!(ZA_UID_LEASE_PREFIX >= 200);
};

#[cfg(feature = "exchange")]
const _: () = assert!(
    crate::KV_EXCHANGE_SESSION < ZA_UID_LEASE_PREFIX
        && crate::KV_LOCK_EXCHANGE_SESSION < ZA_UID_LEASE_PREFIX
        && crate::KV_EXCHANGE_SUBMIT < ZA_UID_LEASE_PREFIX
        && crate::KV_LOCK_EXCHANGE_SUBMIT < ZA_UID_LEASE_PREFIX
);

fn lease_class(key: Vec<u8>) -> ValueClass {
    ValueClass::Any(AnyClass {
        subspace: LEASE_SUBSPACE,
        key,
    })
}

/// A held lease: its key and this holder's exact value
/// (`expiry (u64 BE, seconds) || fence (16 random bytes)`).
pub struct ZaUidLease {
    key: Vec<u8>,
    value: Vec<u8>,
}

impl ZaUidLease {
    /// Spec 6.3 step 1. Reads the key; while it holds an unexpired value,
    /// waits `LEASE_RETRY_WAIT` and tries again, `LEASE_RETRIES` times. Then
    /// writes `expiry || fence`, asserting the value read (absent, or the
    /// expired value's exact bytes); a write that loses its assertion to
    /// another holder counts as an attempt. `None` when every attempt found
    /// the lease held.
    pub async fn acquire(
        store: &Store,
        account_id: u32,
        uid: &str,
    ) -> trc::Result<Option<ZaUidLease>> {
        let key = lease_key(account_id, uid);
        for attempt in 0..=LEASE_RETRIES {
            if attempt > 0 {
                tokio::time::sleep(LEASE_RETRY_WAIT).await;
            }
            if let Some(lease) = Self::try_acquire(store, &key, lease_secs()).await? {
                return Ok(Some(lease));
            }
        }
        Ok(None)
    }

    /// One attempt to reserve a canonical event name within its calendar.
    /// The DAV caller controls the retry window and checks the resource
    /// index while holding the reservation.
    pub async fn try_acquire_dav_path(
        store: &Store,
        account_id: u32,
        calendar_id: u32,
        name: &str,
        duration: u64,
    ) -> trc::Result<Option<Self>> {
        Self::try_acquire(
            store,
            &dav_path_key(account_id, calendar_id, name),
            duration,
        )
        .await
    }

    async fn try_acquire(store: &Store, key: &[u8], duration: u64) -> trc::Result<Option<Self>> {
        let class = lease_class(key.to_vec());
        let current = store
            .get_value::<RawValue>(ValueKey::from(class.clone()))
            .await
            .caused_by(trc::location!())?;
        let now = now();
        if current
            .as_ref()
            .and_then(|raw| lease_value_expiry(&raw.0))
            .is_some_and(|expiry| expiry > now)
        {
            return Ok(None);
        }
        let mut value = Vec::with_capacity(U64_LEN + FENCE_LEN);
        value.extend_from_slice(&now.saturating_add(duration).to_be_bytes());
        value.extend_from_slice(&rand::random::<[u8; FENCE_LEN]>());
        let mut batch = BatchBuilder::new();
        batch.assert_value(
            class.clone(),
            match &current {
                Some(raw) => AssertValue::Hash(xxh3_64(&raw.0)),
                None => AssertValue::None,
            },
        );
        batch.set(class, value.clone());
        match store.write_batch(&mut batch).await {
            Ok(_) => Ok(Some(Self {
                key: key.to_vec(),
                value,
            })),
            Err(err) if err.is_assertion_failure() => Ok(None),
            Err(err) => Err(err.caused_by(trc::location!())),
        }
    }

    /// Establish current ownership through the primary store. On FoundationDB
    /// this also advances the snapshot used for the following resource lookup.
    pub async fn is_current(&self, store: &Store) -> trc::Result<bool> {
        store
            .get_value_fresh::<RawValue>(ValueKey::from(lease_class(self.key.clone())))
            .await
            .caused_by(trc::location!())
            .map(|current| current.is_some_and(|current| current.0 == self.value))
    }

    /// Spec 6.3 step 3: adds to `batch` the assertion that the key still
    /// holds this holder's exact value. Call it before the insert, so the
    /// assertion and the insert share the batch's first commit point.
    pub fn assert_in(&self, batch: &mut BatchBuilder) {
        batch.assert_value(
            lease_class(self.key.clone()),
            AssertValue::Hash(xxh3_64(&self.value)),
        );
    }

    /// Spec 6.3 step 4: clears the key if it still holds this holder's value,
    /// so a holder never removes a successor's lease. Returns whether the key
    /// is gone: cleared here, or already absent (`sweep_expired_uid_leases`
    /// removed the expired lease, which after a fenced commit is benign and
    /// not traced). A key holding another value, or a store error, is traced
    /// and returns `false`; the key then expires and
    /// `sweep_expired_uid_leases` removes it.
    pub async fn release(self, store: &Store) -> bool {
        let mut batch = BatchBuilder::new();
        batch.assert_value(
            lease_class(self.key.clone()),
            AssertValue::Hash(xxh3_64(&self.value)),
        );
        batch.clear(lease_class(self.key.clone()));
        let err = match store.write_batch(&mut batch).await {
            Ok(_) => return true,
            Err(err) => err,
        };
        if err.is_assertion_failure()
            && matches!(
                store
                    .get_value::<RawValue>(ValueKey::from(lease_class(self.key)))
                    .await,
                Ok(None)
            )
        {
            return true;
        }
        trc::error!(
            err.details("zero-access: UID creation lease not released")
                .caused_by(trc::location!())
        );
        false
    }
}

/// The ownership assertions carried through a fan-out batch. Other writers
/// carry only their UID lease.
#[derive(Clone, Copy)]
pub struct ZaWriteFence<'a> {
    uid: &'a ZaUidLease,
    path: Option<&'a ZaUidLease>,
}

impl<'a> ZaWriteFence<'a> {
    pub fn new(uid: &'a ZaUidLease, path: Option<&'a ZaUidLease>) -> Self {
        Self { uid, path }
    }

    pub fn assert_in(self, batch: &mut BatchBuilder) {
        self.uid.assert_in(batch);
        if let Some(path) = self.path {
            path.assert_in(batch);
        }
    }
}

impl<'a> From<&'a ZaUidLease> for ZaWriteFence<'a> {
    fn from(uid: &'a ZaUidLease) -> Self {
        Self::new(uid, None)
    }
}

/// A lease held across a request's early returns. `release` clears it after
/// the commit; `abandon` gives up a lease whose fence was lost (the key
/// holds another holder's value, so nothing is written); dropped otherwise,
/// it releases from a spawned task.
pub struct ZaUidLeaseGuard {
    store: Store,
    lease: Option<ZaUidLease>,
}

impl ZaUidLeaseGuard {
    pub fn new(store: Store, lease: ZaUidLease) -> Self {
        ZaUidLeaseGuard {
            store,
            lease: Some(lease),
        }
    }

    pub fn lease(&self) -> &ZaUidLease {
        self.lease
            .as_ref()
            .expect("a guard holds its lease until release or abandon")
    }

    pub async fn release(mut self) -> bool {
        match self.lease.take() {
            Some(lease) => lease.release(&self.store).await,
            None => true,
        }
    }

    pub fn abandon(mut self) {
        self.lease = None;
    }
}

impl Drop for ZaUidLeaseGuard {
    fn drop(&mut self) {
        if let Some(lease) = self.lease.take()
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            let store = self.store.clone();
            handle.spawn(async move {
                lease.release(&store).await;
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use store::backend::ephemeral::EphemeralStore;

    async fn stored(store: &Store, account_id: u32, uid: &str) -> Option<Vec<u8>> {
        store
            .get_value::<RawValue>(ValueKey::from(lease_class(lease_key(account_id, uid))))
            .await
            .unwrap()
            .map(|raw| raw.0)
    }

    async fn write_raw(store: &Store, account_id: u32, uid: &str, value: Vec<u8>) {
        let mut batch = BatchBuilder::new();
        batch.set(lease_class(lease_key(account_id, uid)), value);
        store.write_batch(&mut batch).await.unwrap();
    }

    fn expired_value(fence: u8) -> Vec<u8> {
        let mut value = (now() - 1).to_be_bytes().to_vec();
        value.extend_from_slice(&[fence; FENCE_LEN]);
        value
    }

    /// A batch fenced on `lease`, writing an unrelated key after the
    /// assertion, as the PUT create's insert does.
    async fn commit_fenced(store: &Store, lease: &ZaUidLease) -> trc::Result<()> {
        let mut batch = BatchBuilder::new();
        lease.assert_in(&mut batch);
        batch.set(
            lease_class(b"za-lease-test-payload".to_vec()),
            vec![0xFF; 8],
        );
        store.write_batch(&mut batch).await.map(|_| ())
    }

    #[test]
    fn lease_key_is_fixed_length_and_binds_account_and_uid() {
        let key = lease_key(7, "uid-a");
        assert_eq!(key.len(), LEASE_KEY_LEN);
        assert_eq!(key[0], ZA_UID_LEASE_PREFIX);
        assert_eq!(&key[1..5], &7u32.to_be_bytes());
        assert_eq!(&key[5..], Sha256::digest(b"uid-a").as_slice());
        assert_ne!(key, lease_key(7, "uid-b"));
        assert_ne!(key, lease_key(8, "uid-a"));
        assert_eq!(lease_key(7, &"u".repeat(2000)).len(), LEASE_KEY_LEN);
        let (from, to) = lease_key_range();
        assert!(from.class.serialize(0, 0, 0, 0) <= lease_class(key.clone()).serialize(0, 0, 0, 0));
        assert!(lease_class(key).serialize(0, 0, 0, 0) < to.class.serialize(0, 0, 0, 0));
    }

    #[test]
    fn lease_duration_knob_parsing() {
        assert_eq!(lease_secs_from(None), DEFAULT_LEASE_SECS);
        assert_eq!(lease_secs_from(Some("5")), 5);
        assert_eq!(lease_secs_from(Some(" 7 ")), 7);
        assert_eq!(lease_secs_from(Some("0")), DEFAULT_LEASE_SECS);
        assert_eq!(lease_secs_from(Some("soon")), DEFAULT_LEASE_SECS);
        assert_eq!(lease_secs_from(Some("3600")), MAX_LEASE_SECS);
        assert_eq!(lease_secs_from(Some("3601")), MAX_LEASE_SECS);
        assert_eq!(lease_secs_from(Some(&u64::MAX.to_string())), MAX_LEASE_SECS);
    }

    #[tokio::test]
    async fn a_purged_lease_counts_as_released() {
        let store = EphemeralStore::open();
        let lease = ZaUidLease::acquire(&store, 5, "purged")
            .await
            .unwrap()
            .unwrap();
        // Plan 10's sweep removed the expired key after the commit.
        let mut batch = BatchBuilder::new();
        batch.clear(lease_class(lease_key(5, "purged")));
        store.write_batch(&mut batch).await.unwrap();
        assert!(
            lease.release(&store).await,
            "an absent key is already released"
        );
        assert!(stored(&store, 5, "purged").await.is_none());
    }

    /// The generic purge must not clear lease keys without an assertion, or
    /// it would delete a replacement lease taken between its scan and its
    /// clear (PR #35 review). At 1.0 (ruling 24) the generic purge is
    /// `Store::purge_store`, which clears zero counters; the lease subspace
    /// holds none, and the control shows the purge ran.
    #[tokio::test]
    async fn the_generic_purge_leaves_lease_keys() {
        let store = EphemeralStore::open();
        write_raw(&store, 9, "stale", expired_value(1)).await;
        let live = ZaUidLease::acquire(&store, 9, "live")
            .await
            .unwrap()
            .unwrap();
        let control = ValueClass::Any(AnyClass {
            subspace: Subspace::Counter,
            key: b"za-purge-control".to_vec(),
        });
        let mut batch = BatchBuilder::new();
        batch.set(control.clone(), 0i64.to_le_bytes().to_vec());
        store.write_batch(&mut batch).await.unwrap();

        store.purge_store().await.unwrap();

        assert!(
            stored(&store, 9, "stale").await.is_some(),
            "the purge deleted an expired lease"
        );
        assert!(
            stored(&store, 9, "live").await.is_some(),
            "the purge deleted a live lease"
        );
        assert!(
            store
                .get_value::<RawValue>(ValueKey::from(control))
                .await
                .unwrap()
                .is_none(),
            "the purge kept a zero counter"
        );
        assert!(commit_fenced(&store, &live).await.is_ok());
        assert!(live.release(&store).await);
    }

    #[tokio::test]
    async fn acquire_writes_expiry_then_fence_and_refuses_a_held_lease() {
        let store = EphemeralStore::open();
        let before = now();
        let lease = ZaUidLease::acquire(&store, 1, "held")
            .await
            .unwrap()
            .expect("a free lease is taken");
        let value = stored(&store, 1, "held").await.expect("the key is written");
        assert_eq!(value.len(), U64_LEN + FENCE_LEN);
        let expiry = lease_value_expiry(&value).unwrap();
        assert!(expiry >= before + lease_secs() && expiry <= now() + lease_secs());
        assert!(
            ZaUidLease::acquire(&store, 1, "held")
                .await
                .unwrap()
                .is_none(),
            "a held lease is refused after the retries"
        );
        assert!(
            commit_fenced(&store, &lease).await.is_ok(),
            "the holder commits"
        );
        assert!(lease.release(&store).await, "the holder releases");
        assert!(stored(&store, 1, "held").await.is_none());
    }

    #[tokio::test]
    async fn an_expired_holder_is_fenced_out() {
        let store = EphemeralStore::open();
        // The old holder's lease expired; its value is still stored.
        write_raw(&store, 2, "taken", expired_value(7)).await;
        let old = ZaUidLease {
            key: lease_key(2, "taken"),
            value: expired_value(7),
        };
        let new = ZaUidLease::acquire(&store, 2, "taken")
            .await
            .unwrap()
            .expect("an expired lease is taken over");
        assert_ne!(stored(&store, 2, "taken").await.unwrap(), old.value);
        let err = commit_fenced(&store, &old).await.unwrap_err();
        assert!(err.is_assertion_failure(), "the old holder cannot commit");
        assert!(
            !old.release(&store).await,
            "nor remove its successor's lease"
        );
        assert!(commit_fenced(&store, &new).await.is_ok());
        assert!(new.release(&store).await);
        // A released lease fences out its own holder too.
        let gone = ZaUidLease::acquire(&store, 2, "taken")
            .await
            .unwrap()
            .unwrap();
        let copy = ZaUidLease {
            key: gone.key.clone(),
            value: gone.value.clone(),
        };
        assert!(gone.release(&store).await);
        assert!(
            commit_fenced(&store, &copy)
                .await
                .unwrap_err()
                .is_assertion_failure()
        );
    }

    #[tokio::test]
    async fn a_malformed_value_counts_as_expired_and_fences_differ() {
        let store = EphemeralStore::open();
        write_raw(&store, 3, "short", vec![1, 2, 3]).await;
        let a = ZaUidLease::acquire(&store, 3, "short").await.unwrap();
        assert!(a.is_some(), "a value with no expiry is replaced");
        let b = ZaUidLease::acquire(&store, 3, "other")
            .await
            .unwrap()
            .unwrap();
        assert_ne!(a.unwrap().value[U64_LEN..], b.value[U64_LEN..]);
    }

    #[tokio::test]
    async fn a_dropped_guard_releases_and_an_abandoned_one_does_not() {
        let store = EphemeralStore::open();
        let lease = ZaUidLease::acquire(&store, 4, "guard")
            .await
            .unwrap()
            .unwrap();
        drop(ZaUidLeaseGuard::new(store.clone(), lease));
        for _ in 0..50 {
            if stored(&store, 4, "guard").await.is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            stored(&store, 4, "guard").await.is_none(),
            "released on drop"
        );
        let lease = ZaUidLease::acquire(&store, 4, "guard")
            .await
            .unwrap()
            .unwrap();
        ZaUidLeaseGuard::new(store.clone(), lease).abandon();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            stored(&store, 4, "guard").await.is_some(),
            "an abandoned lease stays"
        );
    }

    #[tokio::test]
    async fn the_sweep_clears_expired_leases_and_keeps_live_ones() {
        let store = EphemeralStore::open();
        write_raw(&store, 11, "expired", expired_value(3)).await;
        write_raw(&store, 11, "malformed", vec![1, 2, 3]).await;
        let live = ZaUidLease::acquire(&store, 11, "live")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sweep_expired_uid_leases(&store).await.unwrap(), 2);
        assert!(stored(&store, 11, "expired").await.is_none());
        assert!(stored(&store, 11, "malformed").await.is_none());
        assert!(
            stored(&store, 11, "live").await.is_some(),
            "a live lease was swept"
        );
        assert!(commit_fenced(&store, &live).await.is_ok());
        assert!(live.release(&store).await);
        assert_eq!(sweep_expired_uid_leases(&store).await.unwrap(), 0);
    }

    /// A lease re-taken between the sweep's scan and its clear survives: the
    /// clear asserts the value the scan read.
    #[tokio::test]
    async fn the_sweep_keeps_a_lease_retaken_after_its_scan() {
        let store = EphemeralStore::open();
        write_raw(&store, 12, "retaken", expired_value(5)).await;
        let expired = collect_expired_uid_leases(&store, now()).await.unwrap();
        assert_eq!(expired.len(), 1);
        let holder = ZaUidLease::acquire(&store, 12, "retaken")
            .await
            .unwrap()
            .expect("the expired lease is taken over");
        assert_eq!(clear_uid_leases(&store, expired).await.unwrap(), 0);
        assert!(
            commit_fenced(&store, &holder).await.is_ok(),
            "the sweep removed the new holder's lease"
        );
        assert!(holder.release(&store).await);
    }
}
