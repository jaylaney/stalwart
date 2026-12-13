/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use crate::session::{SessionKeys, VerifiedCredential};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

/// Sliding idle timeout of a resident entry (spec 5: 15 minutes).
pub const DEFAULT_IDLE_SECS: u64 = 900;
/// Hard cap from insertion, however often the entry is used (spec 5: 60 minutes).
pub const DEFAULT_MAX_AGE_SECS: u64 = 3600;
/// Entry bound; the least recently used entry is evicted beyond it.
pub const DEFAULT_MAX_ENTRIES: usize = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyCacheConfig {
    pub idle: Duration,
    pub max_age: Duration,
    pub max_entries: usize,
}

impl Default for KeyCacheConfig {
    fn default() -> Self {
        KeyCacheConfig {
            idle: Duration::from_secs(DEFAULT_IDLE_SECS),
            max_age: Duration::from_secs(DEFAULT_MAX_AGE_SECS),
            max_entries: DEFAULT_MAX_ENTRIES,
        }
    }
}

impl KeyCacheConfig {
    /// `ZA_KEY_IDLE_SECS` (900), `ZA_KEY_MAX_AGE_SECS` (3600), `ZA_KEY_MAX_ENTRIES` (10000).
    /// An unset or malformed value uses the default.
    pub fn from_env() -> Self {
        fn var<T: std::str::FromStr>(name: &str, default: T) -> T {
            std::env::var(name)
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(default)
        }
        KeyCacheConfig {
            idle: Duration::from_secs(var("ZA_KEY_IDLE_SECS", DEFAULT_IDLE_SECS)),
            max_age: Duration::from_secs(var("ZA_KEY_MAX_AGE_SECS", DEFAULT_MAX_AGE_SECS)),
            max_entries: var("ZA_KEY_MAX_ENTRIES", DEFAULT_MAX_ENTRIES).max(1),
        }
    }
}

/// One keyed HTTP publication into the two bounded caches (upgrade design,
/// "Credentials and open sessions"): its process-local fill ID, the
/// per-account epoch sample (`KeyCache::epoch_sample`) and upstream's grant
/// revocation epoch read before its verification, and the credential that
/// verified the login. Nonsecret: identifiers, counters and
/// `VerifiedCredential`. The HTTP half (upstream's entry) is staged under a
/// lookup key derived from the token's fingerprint, the fill ID and the
/// epochs, so only this entry finds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZaFill {
    pub id: u64,
    pub epoch: u64,
    pub grant_epoch: u64,
    pub credential: VerifiedCredential,
}

/// A fill whose resident entry a cache operation removed or replaced (task 5
/// review R5): its HTTP half is reachable from no resident entry any more,
/// so the caller withdraws it (`Caches::za_withdraw_displaced`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Displaced {
    pub fp: [u8; 32],
    pub fill: ZaFill,
}

/// What a publication removed: the earlier fill it replaced under the same
/// fingerprint and the least recently used entry it evicted to stay within
/// the bound.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Displacement {
    pub replaced: Option<Displaced>,
    pub evicted: Option<Displaced>,
}

impl Displacement {
    pub fn iter(&self) -> impl Iterator<Item = Displaced> {
        self.replaced.into_iter().chain(self.evicted)
    }
}

/// A lookup of a resident entry: the live entry, or the fill of an expired
/// entry the lookup removed (whose HTTP half the caller withdraws).
#[derive(Clone, Default)]
pub struct ResidentLookup {
    pub resident: Option<Resident>,
    pub expired: Option<Displaced>,
}

/// The number of per-account epoch shards (task 5 review R2).
pub const ACCOUNT_EPOCH_SHARDS: usize = 1024;

/// Per-account revocation epochs for keyed HTTP fills and hits (task 5
/// review R2), so an invalidation of one account refuses only the fills and
/// hits of the accounts that share its shard. `seq` counts every bump; a
/// bump stores its sequence number in its account's shard, or in `all` when
/// it concerns every account. A sample is the sequence read before a fill's
/// verification or a hit's lookups; the account's epoch is unchanged since
/// then while neither its shard nor `all` holds a later number. A bump whose
/// sequence number a sample already counts began before the sample, and so
/// did the commit that caused it, so the work after the sample sees it.
struct AccountEpochs {
    seq: AtomicU64,
    all: AtomicU64,
    shards: Box<[AtomicU64]>,
}

impl AccountEpochs {
    fn new() -> Self {
        AccountEpochs {
            seq: AtomicU64::new(0),
            all: AtomicU64::new(0),
            shards: (0..ACCOUNT_EPOCH_SHARDS)
                .map(|_| AtomicU64::new(0))
                .collect(),
        }
    }

    fn shard(&self, account_id: u32) -> &AtomicU64 {
        &self.shards[account_id as usize % ACCOUNT_EPOCH_SHARDS]
    }

    fn next(&self) -> u64 {
        self.seq.fetch_add(1, Ordering::SeqCst) + 1
    }
}

/// A resident entry as a lookup sees it.
#[derive(Clone)]
pub struct Resident {
    pub keys: Arc<SessionKeys>,
    /// `None` for keys inserted outside a keyed fill (`insert`), which no
    /// HTTP half pairs with.
    pub fill: Option<ZaFill>,
}

/// The outcome of `KeyCache::publish`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Publication {
    /// The entry is resident under the fingerprint; the fills it replaced
    /// or evicted, whose HTTP halves the caller withdraws.
    Published(Displacement),
    /// A fill with a later ID is already resident; nothing changed.
    Superseded,
    /// The admission check, run under the lock, refused; nothing changed.
    Refused,
}

struct Entry {
    keys: Arc<SessionKeys>,
    fill: Option<ZaFill>,
    inserted: Instant,
    last_used: Instant,
}

impl Entry {
    fn is_expired(&self, now: Instant, config: &KeyCacheConfig) -> bool {
        now.duration_since(self.last_used) >= config.idle
            || now.duration_since(self.inserted) >= config.max_age
    }
}

/// Process-local cache of resident master keys, keyed by the keyed fingerprint
/// of the Authorization header (spec 5). Never shared across nodes.
pub struct KeyCache {
    config: KeyCacheConfig,
    inner: Mutex<HashMap<[u8; 32], Entry>>,
    fill_ids: AtomicU64,
    epochs: AccountEpochs,
}

impl KeyCache {
    pub fn new(config: KeyCacheConfig) -> Self {
        KeyCache {
            config,
            inner: Mutex::new(HashMap::new()),
            fill_ids: AtomicU64::new(0),
            epochs: AccountEpochs::new(),
        }
    }

    /// The per-account epoch sample a keyed fill or hit reads before its
    /// verification or lookups (task 5 review R2).
    pub fn epoch_sample(&self) -> u64 {
        self.epochs.seq.load(Ordering::SeqCst)
    }

    /// Advances `account_id`'s epoch: an invalidation of the account calls
    /// it before it removes the account's cached authentication.
    pub fn bump_account_epoch(&self, account_id: u32) {
        let seq = self.epochs.next();
        self.epochs
            .shard(account_id)
            .fetch_max(seq, Ordering::SeqCst);
    }

    /// Advances every account's epoch (a full clear, a default role change).
    pub fn bump_all_epochs(&self) {
        let seq = self.epochs.next();
        self.epochs.all.fetch_max(seq, Ordering::SeqCst);
    }

    /// Whether no bump of `account_id`'s epoch (its shard's or every
    /// account's) began after `sample` was read.
    pub fn account_epoch_unchanged(&self, account_id: u32, sample: u64) -> bool {
        self.epochs.all.load(Ordering::SeqCst) <= sample
            && self.epochs.shard(account_id).load(Ordering::SeqCst) <= sample
    }

    /// A process-local fill ID, strictly greater than every earlier one
    /// (never 0): a fill reserved later wins over an earlier one.
    pub fn reserve_fill_id(&self) -> u64 {
        self.fill_ids.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// As `get`, with the entry's fill; an expired entry is removed and its
    /// fill returned, so the caller withdraws its HTTP half.
    pub fn resident(&self, fp: &[u8; 32], now: Instant) -> ResidentLookup {
        let mut map = self.inner.lock().unwrap();
        let expired = map.get(fp).is_some_and(|e| e.is_expired(now, &self.config));
        if expired {
            return ResidentLookup {
                resident: None,
                expired: map
                    .remove(fp)
                    .and_then(|entry| entry.fill)
                    .map(|fill| Displaced { fp: *fp, fill }),
            };
        }
        ResidentLookup {
            resident: map.get_mut(fp).map(|entry| {
                entry.last_used = now;
                Resident {
                    keys: entry.keys.clone(),
                    fill: entry.fill,
                }
            }),
            expired: None,
        }
    }

    /// Makes `keys` resident under `fp` for `fill`, holding the lock across
    /// `admit` and the insert: nothing is published unless `admit` returns
    /// true under the lock, and an entry of a later fill is never replaced.
    /// An invalidation that removes the account's keys after changing what
    /// `admit` reads therefore removes this entry too, or `admit` refuses.
    /// The fills an accepted publication replaced or evicted are returned.
    pub fn publish(
        &self,
        fp: [u8; 32],
        keys: Arc<SessionKeys>,
        fill: ZaFill,
        now: Instant,
        admit: impl FnOnce() -> bool,
    ) -> Publication {
        let mut map = self.inner.lock().unwrap();
        if map.get(&fp).is_some_and(|e| {
            !e.is_expired(now, &self.config) && e.fill.is_some_and(|f| f.id > fill.id)
        }) {
            return Publication::Superseded;
        }
        if !admit() {
            return Publication::Refused;
        }
        let mut displacement = Displacement::default();
        if !map.contains_key(&fp)
            && map.len() >= self.config.max_entries
            && let Some(victim) = map.iter().min_by_key(|(_, e)| e.last_used).map(|(k, _)| *k)
        {
            // Least recently used eviction (spec 5).
            displacement.evicted = map
                .remove(&victim)
                .and_then(|entry| entry.fill)
                .map(|fill| Displaced { fp: victim, fill });
        }
        displacement.replaced = map
            .insert(
                fp,
                Entry {
                    keys,
                    fill: Some(fill),
                    inserted: now,
                    last_used: now,
                },
            )
            .and_then(|entry| entry.fill)
            .map(|fill| Displaced { fp, fill });
        Publication::Published(displacement)
    }

    /// Removes the entry under `fp` only while it is `fill_id`'s: a failed
    /// fill withdraws its own half, never a later fill's.
    pub fn withdraw(&self, fp: &[u8; 32], fill_id: u64) -> bool {
        let mut map = self.inner.lock().unwrap();
        if map
            .get(fp)
            .is_some_and(|e| e.fill.is_some_and(|f| f.id == fill_id))
        {
            map.remove(fp);
            true
        } else {
            false
        }
    }

    /// Whether `fill_id`'s entry is still resident under `fp` (expired or
    /// not; a lookup refuses an expired one). Does not refresh it.
    pub fn holds_fill(&self, fp: &[u8; 32], fill_id: u64) -> bool {
        self.inner
            .lock()
            .unwrap()
            .get(fp)
            .is_some_and(|e| e.fill.is_some_and(|f| f.id == fill_id))
    }

    /// Deadline-driven expiry: an expired entry is refused and removed here.
    /// `None` means no entry is left under `fp`, so the caller drops the
    /// authentication it cached under the same fingerprint (spec 5: a
    /// fingerprint lives no longer than its keys).
    pub fn get(&self, fp: &[u8; 32], now: Instant) -> Option<Arc<SessionKeys>> {
        let mut map = self.inner.lock().unwrap();
        let expired = map.get(fp).is_some_and(|e| e.is_expired(now, &self.config));
        if expired {
            map.remove(fp);
            return None;
        }
        let entry = map.get_mut(fp)?;
        entry.last_used = now;
        Some(entry.keys.clone())
    }

    /// Returns the fingerprint evicted to stay within the bound, if any; the
    /// caller drops what it cached under it.
    #[must_use = "the evicted fingerprint's cached authentication must be dropped"]
    pub fn insert(&self, fp: [u8; 32], keys: Arc<SessionKeys>, now: Instant) -> Option<[u8; 32]> {
        let mut map = self.inner.lock().unwrap();
        let mut evicted = None;
        if !map.contains_key(&fp) && map.len() >= self.config.max_entries {
            // Least recently used eviction (spec 5).
            if let Some(victim) = map.iter().min_by_key(|(_, e)| e.last_used).map(|(k, _)| *k) {
                map.remove(&victim);
                evicted = Some(victim);
            }
        }
        map.insert(
            fp,
            Entry {
                keys,
                fill: None,
                inserted: now,
                last_used: now,
            },
        );
        evicted
    }

    pub fn remove(&self, fp: &[u8; 32]) {
        self.inner.lock().unwrap().remove(fp);
    }

    /// Removes every entry of `account_id`; returns the fills among them,
    /// whose HTTP halves the caller withdraws (task 5 fix wave 2, F4).
    #[must_use = "the removed fills' HTTP halves must be withdrawn"]
    pub fn remove_account(&self, account_id: u32) -> Vec<Displaced> {
        let mut displaced = Vec::new();
        self.inner.lock().unwrap().retain(|fp, e| {
            let removed = e.keys.account_id == account_id;
            if removed && let Some(fill) = e.fill {
                displaced.push(Displaced { fp: *fp, fill });
            }
            !removed
        });
        displaced
    }

    /// Whether any entry holds keys of `account_id`, expired or not. Tests
    /// only (`test_mode`).
    #[cfg(feature = "test_mode")]
    pub fn contains_account(&self, account_id: u32) -> bool {
        self.inner
            .lock()
            .unwrap()
            .values()
            .any(|e| e.keys.account_id == account_id)
    }

    /// Sweep-driven removal of expired entries; returns the fills among
    /// them, whose HTTP halves the caller withdraws (task 5 fix wave 2, F4:
    /// a half is found only through its fill, so a fingerprint alone cannot
    /// name it). Keys inserted outside a fill have no half and are not
    /// returned.
    #[must_use = "the removed fills' HTTP halves must be withdrawn"]
    pub fn sweep(&self, now: Instant) -> Vec<Displaced> {
        let mut map = self.inner.lock().unwrap();
        let mut displaced = Vec::new();
        map.retain(|fp, e| {
            let expired = e.is_expired(now, &self.config);
            if expired && let Some(fill) = e.fill {
                displaced.push(Displaced { fp: *fp, fill });
            }
            !expired
        });
        displaced
    }

    /// The effective configuration (logged once at startup, no secrets).
    pub fn config(&self) -> KeyCacheConfig {
        self.config
    }

    pub fn len(&self) -> usize {
        self.inner.lock().unwrap().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn clear(&self) {
        self.inner.lock().unwrap().clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::Secret;
    use std::time::Duration;

    fn cfg() -> KeyCacheConfig {
        KeyCacheConfig {
            idle: Duration::from_secs(900),
            max_age: Duration::from_secs(3600),
            max_entries: 3,
        }
    }

    fn keys(account_id: u32, generation: u64) -> Arc<SessionKeys> {
        Arc::new(SessionKeys::new(account_id, generation, Secret::random()))
    }

    /// The effective configuration is the one the cache was built with.
    #[test]
    fn config_is_the_one_given() {
        let config = KeyCache::new(cfg()).config();
        assert_eq!(
            (config.idle, config.max_age, config.max_entries),
            (cfg().idle, cfg().max_age, cfg().max_entries)
        );
    }

    #[test]
    fn idle_entry_is_refused_after_timeout_and_removed_by_sweep() {
        let cache = KeyCache::new(cfg());
        let t0 = Instant::now();
        assert_eq!(cache.insert([1; 32], keys(1, 1), t0), None);
        assert!(cache.get(&[1; 32], t0 + Duration::from_secs(899)).is_some());
        // The lookup above refreshed last_used; now go idle.
        let t_idle = t0 + Duration::from_secs(899) + Duration::from_secs(901);
        assert!(
            cache.get(&[1; 32], t_idle).is_none(),
            "expired entries are refused at lookup"
        );
        assert_eq!(cache.len(), 0, "a refused entry is removed immediately");
        assert_eq!(cache.insert([2; 32], keys(2, 1), t0), None);
        assert_eq!(
            cache.sweep(t0 + Duration::from_secs(901)),
            Vec::new(),
            "sweep removes idle entries never looked up; keys inserted \
             outside a fill displace no half"
        );
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn hard_cap_evicts_a_continuously_used_entry() {
        let cache = KeyCache::new(cfg());
        let t0 = Instant::now();
        assert_eq!(cache.insert([1; 32], keys(1, 1), t0), None);
        for minute in 1..60 {
            assert!(
                cache
                    .get(&[1; 32], t0 + Duration::from_secs(minute * 60))
                    .is_some()
            );
        }
        assert!(
            cache
                .get(&[1; 32], t0 + Duration::from_secs(3601))
                .is_none()
        );
    }

    #[test]
    fn lru_eviction_under_pressure_and_account_removal() {
        let cache = KeyCache::new(cfg());
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        assert_eq!(cache.insert([1; 32], keys(1, 1), t0), None);
        assert_eq!(cache.insert([2; 32], keys(2, 1), at(1)), None);
        assert_eq!(cache.insert([3; 32], keys(3, 1), at(2)), None);
        assert!(cache.get(&[1; 32], at(3)).is_some()); // 1 is now most recent
        assert_eq!(
            cache.insert([4; 32], keys(4, 1), at(4)),
            Some([2; 32]),
            "the evicted fingerprint is returned"
        );
        assert_eq!(cache.len(), 3);
        assert!(
            cache.get(&[2; 32], at(5)).is_none(),
            "2 was least recently used"
        );
        // Touch 1 and 3 so that 4 (last used at t4) is the next LRU victim.
        assert!(cache.get(&[1; 32], at(6)).is_some());
        assert!(cache.get(&[3; 32], at(6)).is_some());
        assert_eq!(cache.insert([5; 32], keys(1, 2), at(7)), Some([4; 32]));
        assert_eq!(
            cache.insert([5; 32], keys(1, 2), at(7)),
            None,
            "replacing an entry evicts nothing"
        );
        assert!(
            cache.get(&[4; 32], at(8)).is_none(),
            "4 was least recently used"
        );
        assert_eq!(cache.remove_account(1), Vec::new(), "no fill, no half");
        assert!(cache.get(&[1; 32], at(9)).is_none());
        assert!(cache.get(&[5; 32], at(9)).is_none());
        assert!(cache.get(&[3; 32], at(9)).is_some());
    }

    #[test]
    fn eviction_drops_the_last_reference_so_keys_are_zeroed() {
        let cache = KeyCache::new(cfg());
        let t0 = Instant::now();
        let k = keys(1, 1);
        assert_eq!(cache.insert([1; 32], k.clone(), t0), None);
        assert_eq!(Arc::strong_count(&k), 2);
        cache.remove(&[1; 32]);
        assert_eq!(
            Arc::strong_count(&k),
            1,
            "the cache held exactly one reference"
        );
    }

    fn fill(id: u64) -> ZaFill {
        ZaFill {
            id,
            epoch: 0,
            grant_epoch: 0,
            credential: VerifiedCredential::Primary { binding: 1 },
        }
    }

    fn published() -> Publication {
        Publication::Published(Displacement::default())
    }

    /// A later fill wins, a failed fill withdraws only its own entry, and a
    /// refused admission publishes nothing.
    #[test]
    fn a_later_fill_wins_and_withdrawal_is_by_id() {
        let cache = KeyCache::new(cfg());
        let t0 = Instant::now();
        let (a, b) = (cache.reserve_fill_id(), cache.reserve_fill_id());
        assert!(b > a && a > 0, "fill IDs increase and are never 0");
        assert_eq!(
            cache.publish([1; 32], keys(1, 1), fill(b), t0, || true),
            published()
        );
        assert_eq!(
            cache.publish([1; 32], keys(1, 1), fill(a), t0, || panic!("admitted")),
            Publication::Superseded,
            "an earlier fill never replaces a later one"
        );
        let resident = |fp: u8| cache.resident(&[fp; 32], t0).resident;
        assert_eq!(resident(1).unwrap().fill.unwrap().id, b);
        assert!(!cache.withdraw(&[1; 32], a), "withdrawal is by fill ID");
        assert!(cache.holds_fill(&[1; 32], b));
        assert!(cache.withdraw(&[1; 32], b));
        assert!(resident(1).is_none());

        assert_eq!(
            cache.publish([2; 32], keys(2, 1), fill(a), t0, || false),
            Publication::Refused
        );
        assert!(resident(2).is_none());

        // Keys inserted outside a fill have none, and a fill replaces them
        // (no HTTP half to withdraw).
        assert_eq!(cache.insert([3; 32], keys(3, 1), t0), None);
        assert!(resident(3).unwrap().fill.is_none());
        assert_eq!(
            cache.publish([3; 32], keys(3, 1), fill(a), t0, || true),
            published()
        );
        assert_eq!(resident(3).unwrap().fill, Some(fill(a)));

        // Publication keeps the bound (three entries here).
        for fp in [4, 5] {
            assert!(matches!(
                cache.publish([fp; 32], keys(u32::from(fp), 1), fill(b), t0, || true),
                Publication::Published(_)
            ));
        }
        assert_eq!(cache.len(), 3);
    }

    /// Task 5 review R5: a publication returns the earlier fill it replaced
    /// and the fill it evicted, and a lookup the fill of the expired entry
    /// it removed, so their HTTP halves can be withdrawn.
    #[test]
    fn displaced_fills_are_returned() {
        let cache = KeyCache::new(cfg());
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let (a, b, c, d) = (
            cache.reserve_fill_id(),
            cache.reserve_fill_id(),
            cache.reserve_fill_id(),
            cache.reserve_fill_id(),
        );
        assert_eq!(
            cache.publish([1; 32], keys(1, 1), fill(a), t0, || true),
            published()
        );
        assert_eq!(
            cache.publish([1; 32], keys(1, 1), fill(b), at(1), || true),
            Publication::Published(Displacement {
                replaced: Some(Displaced {
                    fp: [1; 32],
                    fill: fill(a)
                }),
                evicted: None,
            }),
            "the replaced fill is returned"
        );
        assert_eq!(cache.insert([2; 32], keys(2, 1), at(2)), None);
        assert_eq!(
            cache.publish([3; 32], keys(3, 1), fill(c), at(3), || true),
            published()
        );
        // The bound is three: [1; 32] (fill b) is the least recently used.
        assert_eq!(
            cache.publish([4; 32], keys(4, 1), fill(d), at(4), || true),
            Publication::Published(Displacement {
                replaced: None,
                evicted: Some(Displaced {
                    fp: [1; 32],
                    fill: fill(b)
                }),
            }),
            "the evicted fill is returned"
        );
        // An LRU victim inserted outside a fill has no half.
        let e = cache.reserve_fill_id();
        assert_eq!(
            cache.publish([5; 32], keys(5, 1), fill(e), at(5), || true),
            published(),
            "keys without a fill displace no half"
        );
        // An expired entry removed by a lookup.
        let lookup = cache.resident(&[3; 32], at(3) + cfg().idle);
        assert!(lookup.resident.is_none());
        assert_eq!(
            lookup.expired,
            Some(Displaced {
                fp: [3; 32],
                fill: fill(c)
            })
        );
        assert!(cache.resident(&[3; 32], at(3)).expired.is_none());

        // Task 5 fix wave 2, F4: a sweep and an account's removal return
        // the fills they removed, and only those.
        let cache = KeyCache::new(cfg());
        let (f, g, h) = (
            cache.reserve_fill_id(),
            cache.reserve_fill_id(),
            cache.reserve_fill_id(),
        );
        assert_eq!(
            cache.publish([1; 32], keys(1, 1), fill(f), t0, || true),
            published()
        );
        assert_eq!(cache.insert([2; 32], keys(1, 1), t0), None);
        assert_eq!(
            cache.publish([3; 32], keys(3, 1), fill(g), at(600), || true),
            published()
        );
        assert_eq!(
            cache.sweep(t0 + cfg().idle),
            vec![Displaced {
                fp: [1; 32],
                fill: fill(f)
            }],
            "the swept fill is returned; the entry outside a fill is removed silently"
        );
        assert_eq!(cache.len(), 1);
        assert_eq!(
            cache.publish([4; 32], keys(3, 1), fill(h), at(600), || true),
            published()
        );
        let mut removed = cache.remove_account(3);
        removed.sort_by_key(|displaced| displaced.fp);
        assert_eq!(
            removed,
            vec![
                Displaced {
                    fp: [3; 32],
                    fill: fill(g)
                },
                Displaced {
                    fp: [4; 32],
                    fill: fill(h)
                }
            ],
            "an account's removal returns each of its fills"
        );
        assert!(cache.is_empty());
    }

    /// Task 5 review R2: an account's epoch moves with its own shard's bump
    /// and with a bump of every account, not with another shard's.
    #[test]
    fn account_epochs_are_per_shard() {
        let cache = KeyCache::new(cfg());
        let sample = cache.epoch_sample();
        assert!(cache.account_epoch_unchanged(7, sample));
        cache.bump_account_epoch(8);
        assert!(cache.account_epoch_unchanged(7, sample), "another account");
        assert!(!cache.account_epoch_unchanged(8, sample));
        assert!(
            !cache.account_epoch_unchanged(8 + ACCOUNT_EPOCH_SHARDS as u32, sample),
            "an account of the same shard"
        );
        let sample = cache.epoch_sample();
        assert!(
            cache.account_epoch_unchanged(8, sample),
            "a bump counted by the sample"
        );
        cache.bump_all_epochs();
        assert!(!cache.account_epoch_unchanged(7, sample));
        assert!(!cache.account_epoch_unchanged(8, sample));
        assert!(cache.account_epoch_unchanged(7, cache.epoch_sample()));
    }

    #[test]
    fn config_from_env_uses_defaults() {
        let c = KeyCacheConfig::from_env();
        assert_eq!(c.idle, Duration::from_secs(900));
        assert_eq!(c.max_age, Duration::from_secs(3600));
        assert_eq!(c.max_entries, 10_000);
    }
}
