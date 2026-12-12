/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! Upgrade design, "Credentials and open sessions" (Task 5, wave B): a key
//! account's HTTP login is cached as a pair that keeps the credential that
//! verified it.
//!
//! - The resident half (`Caches::za_keys`) sits under the keyed fingerprint
//!   of the normalized scheme and the exact presented token
//!   (`Caches::za_http_fingerprint`) and holds the keys and the fill
//!   (`vault::cache::ZaFill`): a process-local fill ID, the per-account
//!   epoch sample and, for a Bearer token, upstream's grant revocation epoch,
//!   read before verification, and the verified credential.
//! - The HTTP half is upstream's `HttpAuthCache` entry, unchanged, staged in
//!   `HttpAuthEntries` under a lookup key derived from the fingerprint, the
//!   fill ID and the epochs (`Caches::za_fill_lookup`). Only the resident
//!   fill finds it; the raw token keys no entry of a key account.
//!
//! A fill stages its HTTP half, then publishes the resident half under the
//! key cache's lock only while the epochs, the account and the half's
//! deadline still match and no later fill is resident, then rechecks the
//! epochs and withdraws only its own halves, by fill ID. A hit reads the
//! resident half, then its HTTP half, verifies the pair, renews the token
//! from the HTTP half as upstream does, checks the account's generation, and
//! rechecks the epochs and the pair before it attaches the keys and the
//! credential. Anything missing, stale or mismatched means a full login.
//!
//! The epochs (task 5 fix wave, review R2) are the account's own: the key
//! cache's per-account epoch (`KeyCache::bump_account_epoch`, advanced by
//! every invalidation arm that advances `Caches::account_epoch`, per account
//! or for all). Epochs are sharded by `account_id % 1024`
//! (`ACCOUNT_EPOCH_SHARDS`), so another account's invalidation crosses a fill
//! or hit only when the two accounts share a shard, which costs that fill or
//! hit a full login and nothing else; an invalidation of every account
//! crosses them all.
//! Only a Bearer fill, whose half holds a grant scope, is also fenced by
//! upstream's grant revocation epoch, staged through upstream's grant-fenced
//! insert; a Basic half has no grant and is staged plainly. A fill that
//! replaces or evicts another, and a lookup that removes an expired entry,
//! withdraw the displaced fill's HTTP half (review R5).

use common::{
    HttpAuthCache, Server,
    auth::{AccessToken, TokenScope},
    cache::http_auth::RevocationEpoch,
};
use std::{net::IpAddr, sync::Arc, time::Instant};
use store::write::now;
use vault::{
    cache::{Publication, ZaFill},
    session::{SessionKeys, VerifiedCredential},
};

/// The revocation epochs a fill or a hit samples before its lookups: the
/// key cache's per-account epoch sample and upstream's grant epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ZaEpochs {
    account: u64,
    grant: RevocationEpoch,
}

impl ZaEpochs {
    pub(crate) fn sample(server: &Server) -> Self {
        let cache = &server.inner.cache;
        let account = cache.za_keys.epoch_sample();
        ZaEpochs {
            account,
            grant: cache.grant_revocations.epoch(),
        }
    }

    /// Whether no invalidation of `account_id`'s epoch shard, nor of every
    /// account, began since the sample (an invalidation of an account that
    /// shares the shard counts too: a full login, task 5 fix wave 2, F5)
    /// and, for a Bearer credential, upstream's grant epoch has not moved.
    fn current(self, server: &Server, account_id: u32, credential: &VerifiedCredential) -> bool {
        let cache = &server.inner.cache;
        cache
            .za_keys
            .account_epoch_unchanged(account_id, self.account)
            && (!za_grant_fenced(credential) || cache.grant_revocations.epoch() == self.grant)
    }
}

/// Whether a fill of `credential` holds a grant scope, fenced by upstream's
/// grant revocation epoch.
fn za_grant_fenced(credential: &VerifiedCredential) -> bool {
    matches!(credential, VerifiedCredential::Bearer { .. })
}

/// Whether the HTTP half matches the credential the fill verified: an app
/// password's own credential ID, the primary password's main scope, a
/// Bearer token's grant before its signed expiry.
fn za_half_matches(credential: &VerifiedCredential, half: &HttpAuthCache) -> bool {
    match credential {
        VerifiedCredential::Primary { .. } => {
            half.credential_id.is_none_or(|id| id == u32::MAX) && half.token_scope.is_none()
        }
        VerifiedCredential::AppPassword { credential_id, .. } => {
            half.credential_id == Some(*credential_id) && half.token_scope.is_none()
        }
        VerifiedCredential::Bearer {
            grant_id,
            signed_expiry,
            ..
        } => {
            half.token_scope.and_then(TokenScope::grant_id) == Some(*grant_id)
                && *signed_expiry > now()
        }
    }
}

/// A keyed hit, after upstream's raw lookup found no ordinary entry. `None`
/// asks for a full login. `epoch` is the request's revocation epoch, which
/// the served token carries as upstream's hit sets it.
pub(crate) async fn za_keyed_hit(
    server: &Server,
    scheme: &str,
    token: &str,
    remote_ip: IpAddr,
    epoch: RevocationEpoch,
) -> trc::Result<Option<AccessToken>> {
    let cache = &server.inner.cache;
    let sampled = ZaEpochs::sample(server);
    let fp = cache.za_http_fingerprint(scheme, token);
    let Some(resident) = cache.za_resident(&fp) else {
        return Ok(None);
    };
    // Keys made resident outside a fill pair with no HTTP half.
    let Some(fill) = resident.fill else {
        return Ok(None);
    };
    let keys = resident.keys;

    #[cfg(feature = "test_mode")]
    crate::auth::authenticate::za_test::hit_pause_point(keys.account_id).await;

    let lookup = cache.za_fill_lookup(&fp, &fill);
    let withdraw = || {
        cache.za_keys.withdraw(&fp, fill.id);
        cache.http_auth.remove(&lookup);
    };
    let Some(half) = cache
        .http_auth
        .get(&lookup)
        .filter(|half| cache.http_auth.is_live(half))
    else {
        withdraw();
        return Ok(None);
    };
    if half.account_id != keys.account_id || !za_half_matches(&fill.credential, &half) {
        withdraw();
        return Ok(None);
    }

    // Upstream's renewal from the HTTP half: the credential's scope, the
    // allowed addresses and the expiry.
    let access_token = AccessToken::renew(
        server.access_token(half.account_id).await?,
        half.credential_id,
        half.token_scope,
        remote_ip,
    )?
    .with_revocation_epoch(epoch);
    if access_token.revision() != half.revision {
        withdraw();
        return Ok(None);
    }

    // Fail closed: an account that cannot be read is not served from the
    // cache. Its keys must be of its current authentication generation.
    let account = match server.account(half.account_id).await {
        Ok(account) => account,
        Err(err) => {
            withdraw();
            return Err(err);
        }
    };
    if !account.is_key_account()
        || keys.generation == 0
        || keys.generation != account.za_generation()
    {
        withdraw();
        return Ok(None);
    }

    #[cfg(feature = "test_mode")]
    crate::auth::authenticate::za_test::hit_checked_pause_point(keys.account_id).await;

    // The lookups above awaited: the pair must still be resident and no
    // invalidation may have crossed them.
    if !sampled.current(server, keys.account_id, &fill.credential)
        || !cache.za_keys.holds_fill(&fp, fill.id)
        || cache.http_auth.get(&lookup).is_none()
    {
        return Ok(None);
    }

    Ok(Some(
        access_token
            .with_za_credential(fill.credential)
            .with_session_keys(keys),
    ))
}

/// Publishes a verified keyed login as a pair. `sampled` was read before the
/// verification; `entry` is upstream's entry, its deadline already capped by
/// upstream's lifetime and, for a Bearer token, its signed expiry. Nothing
/// is cached when the epochs moved, the half is no longer live, or a later
/// fill is resident; the request is served with its keys either way.
pub(crate) async fn za_publish(
    server: &Server,
    scheme: &str,
    token: &str,
    entry: HttpAuthCache,
    keys: &Arc<SessionKeys>,
    credential: Option<VerifiedCredential>,
    sampled: ZaEpochs,
) {
    // Keys never travel without the credential that verified them.
    let Some(credential) = credential else {
        return;
    };
    let cache = &server.inner.cache;
    let account_id = keys.account_id;
    if entry.account_id != account_id {
        return;
    }
    let grant_fenced = za_grant_fenced(&credential);
    let fill = ZaFill {
        id: cache.za_keys.reserve_fill_id(),
        epoch: sampled.account,
        grant_epoch: if grant_fenced {
            sampled.grant.za_value()
        } else {
            0
        },
        credential,
    };
    let fp = cache.za_http_fingerprint(scheme, token);
    let lookup = cache.za_fill_lookup(&fp, &fill);

    // Stage the HTTP half: a Bearer half through upstream's insert, fenced
    // by the grant epoch; a half without a grant scope plainly.
    if grant_fenced {
        cache
            .grant_revocations
            .insert(&cache.http_auth, &lookup, entry, sampled.grant);
    } else {
        cache.http_auth.za_stage(&lookup, entry);
    }

    #[cfg(feature = "test_mode")]
    crate::auth::authenticate::za_test::fill_staged_pause_point(account_id).await;

    let publication = cache
        .za_keys
        .publish(fp, keys.clone(), fill, Instant::now(), || {
            sampled.current(server, account_id, &credential)
                && cache.http_auth.get(&lookup).is_some_and(|half| {
                    half.account_id == account_id && cache.http_auth.is_live(&half)
                })
        });
    match publication {
        Publication::Published(displaced) => cache.za_withdraw_displaced(displaced.iter()),
        Publication::Superseded | Publication::Refused => {
            // Withdraw this fill's staged half only.
            cache.http_auth.remove(&lookup);
            return;
        }
    }

    #[cfg(feature = "test_mode")]
    crate::auth::authenticate::za_test::fill_published_pause_point(account_id).await;

    // An invalidation that crossed the publication: withdraw this fill's
    // halves, never a later fill's.
    if !sampled.current(server, account_id, &credential) {
        cache.za_keys.withdraw(&fp, fill.id);
        cache.http_auth.remove(&lookup);
    }
}
