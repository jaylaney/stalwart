/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! Upgrade design, "Credentials and open sessions" (Task 5, wave B): the
//! HTTP authentication caches keep and verify credential provenance.
//!
//! A key account's HTTP login is cached as a pair: the resident keys, under
//! the keyed fingerprint of the normalized scheme and the exact presented
//! token, carry a process-local fill ID, the account and grant revocation
//! epochs sampled before verification and the verified credential; upstream's
//! `HttpAuthCache` entry (the HTTP half) is staged under a lookup key derived
//! from that fingerprint, the fill ID and the epochs. Only the resident fill
//! finds its half, a later fill wins, and a failed fill withdraws only its
//! own halves, by ID. The raw token never keys a key account's entry.

use super::{STRONG, user_permissions};
use crate::utils::{
    account::Account,
    oauth::za_keyed_grant,
    server::TestServer,
    tls::fixture_https_client_builder,
    za::{Conn, HookParked, Parked, SERVER_URL, assert_nothing_cached, za_app_password, za_post},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use common::{
    HttpAuthCache, auth::oauth::scope::OAuthScopes, ipc::CacheInvalidation, za::test_hooks,
};
use futures::FutureExt;
use http::auth::authenticate::za_test;
use registry::schema::enums::Permission;
use serde_json::{Value, json};
use std::{
    panic::AssertUnwindSafe,
    time::{Duration, Instant},
};
use vault::{
    cache::{Publication, ZaFill},
    session::VerifiedCredential,
};

const MASTER: &str = "admin@example.com";
const IMAP_PORT: u16 = 9992;

const FILL: &str = "upgrade-auth-fill-key@example.com";
const HIT: &str = "upgrade-auth-hit-key@example.com";
const SCHEME: &str = "upgrade-auth-scheme-key@example.com";
const VERIFIED: &str = "upgrade-auth-verified-key@example.com";
const INELIGIBLE: &str = "upgrade-auth-ineligible-key@example.com";
const REVOKED: &str = "upgrade-auth-revoked-key@example.com";

const NEW: &str = "upgrade auth cache passphrase 2 plover";

const MAIL_USING: [&str; 2] = ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"];

pub async fn test(test: &mut TestServer) {
    println!("Running the HTTP authentication cache provenance tests...");
    // Every group runs; the module fails at its end with each group's first
    // failed assertion. A group's parked requests are released when its
    // future unwinds (`Parked` and `HookParked` release on drop).
    let mut failures = Vec::new();
    macro_rules! group {
        ($name:literal, $case:expr) => {
            if let Err(panic) = AssertUnwindSafe($case).catch_unwind().await {
                let message = panic
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_default();
                println!("    FAILED {}: {message}", $name);
                failures.push(format!("{}: {message}", $name));
            }
        };
    }
    group!("fills", fills(test));
    group!("hits", hits(test));
    group!("schemes", schemes(test));
    group!("verified_value", verified_value(test));
    group!("ineligible_basic", ineligible_basic(test));
    group!("changed_credentials", changed_credentials(test));
    assert!(failures.is_empty(), "{failures:#?}");
}

fn permissions() -> Vec<Permission> {
    user_permissions()
}

async fn key_account(test: &mut TestServer, name: &'static str) -> Account {
    let account = test
        .account(MASTER)
        .create_key_user_account(name, STRONG, "Upgrade auth cache", &[], permissions())
        .await;
    test.insert_account(account.clone());
    account
}

fn basic(name: &str, secret: &str) -> String {
    format!("Basic {}", STANDARD.encode(format!("{name}:{secret}")))
}

/// The header's scheme and token, as the HTTP layer splits them.
fn split(header: &str) -> (&str, &str) {
    header.split_once(' ').unwrap()
}

fn client() -> reqwest::Client {
    fixture_https_client_builder()
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap()
}

/// The module's own client address (forwarded, as the suite allows), so its
/// deliberate failures count against no other module's.
const CLIENT_IP: &str = "10.0.70.1";

/// `GET /jmap/session` with `authorization`; its status.
async fn session(authorization: String) -> u16 {
    session_from(CLIENT_IP, authorization).await
}

/// `session` from `ip`: each expected refusal has an address of its own.
async fn session_from(ip: &'static str, authorization: String) -> u16 {
    client()
        .get(format!("{SERVER_URL}/jmap/session"))
        .header("Authorization", authorization)
        .header("X-Forwarded-For", ip)
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

/// `Mailbox/get` on `account_id`: the keyed method of search spec 6.2, so
/// it is answered `Mailbox/get` only for a request that holds the keys.
async fn mailbox_get(authorization: &str, account_id: &str) -> (u16, Value) {
    let response = client()
        .post(format!("{SERVER_URL}/jmap"))
        .header("Authorization", authorization)
        .header("X-Forwarded-For", CLIENT_IP)
        .header("Content-Type", "application/json")
        .body(
            json!({
                "using": MAIL_USING,
                "methodCalls": [["Mailbox/get", { "accountId": account_id, "ids": null }, "c0"]]
            })
            .to_string(),
        )
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    let reply: Value = response.json().await.unwrap_or_default();
    (status, reply["methodResponses"][0].clone())
}

fn fill_of(test: &TestServer, header: &str) -> Option<ZaFill> {
    let (scheme, token) = split(header);
    test.server.inner.cache.za_resident_fill(scheme, token)
}

fn half_of(test: &TestServer, header: &str) -> Option<HttpAuthCache> {
    let (scheme, token) = split(header);
    test.server.inner.cache.za_keyed_half(scheme, token)
}

fn lookup_of(test: &TestServer, header: &str) -> String {
    let (scheme, token) = split(header);
    test.server
        .inner
        .cache
        .za_keyed_lookup(scheme, token)
        .expect("a resident fill")
}

/// The HTTP halves the cache holds for `account_id`.
fn halves(test: &TestServer, account_id: u32) -> usize {
    let count = std::sync::atomic::AtomicUsize::new(0);
    test.server.inner.cache.http_auth.retain(|entry| {
        if entry.account_id == account_id {
            count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        true
    });
    count.into_inner()
}

/// Drops every cached authentication of `account_id`, without touching the
/// revocation epochs.
fn forget(test: &TestServer, account_id: u32) {
    let cache = &test.server.inner.cache;
    cache.za_remove_account_keys(account_id);
    cache
        .http_auth
        .retain(|entry| entry.account_id != account_id);
}

/// Advances the grant revocation epoch, revoking no live grant.
fn bump_grant_epoch(test: &TestServer) {
    let cache = &test.server.inner.cache;
    cache.grant_revocations.evict(&cache.http_auth, &[u64::MAX]);
}

/// An account whose epoch shard differs from `account_id`'s (its
/// invalidation is another account's: task 5 fix wave, review R2).
fn other_account(account_id: u32) -> u32 {
    account_id + 1
}

/// The fill of `header` is resident with its HTTP half.
fn assert_published(test: &TestServer, header: &str, account_id: u32, what: &str) {
    assert!(fill_of(test, header).is_some(), "{what}: no resident fill");
    let half = half_of(test, header).unwrap_or_else(|| panic!("{what}: no HTTP half"));
    assert_eq!(half.account_id, account_id, "{what}: the half's account");
}

/// The local invalidation a credential edit of the account sends.
fn invalidate_account(test: &TestServer, account_id: u32) {
    test.server
        .invalidate_local_caches(&[CacheInvalidation::AccessToken(account_id)]);
}

/// A warm login: the request is served and its fill is resident with its
/// HTTP half; returns the fill.
async fn warm(test: &TestServer, header: &str, account_id: u32, what: &str) -> ZaFill {
    assert_eq!(session(header.to_string()).await, 200, "{what}: served");
    let fill = fill_of(test, header).unwrap_or_else(|| panic!("{what}: no resident fill"));
    let half = half_of(test, header).unwrap_or_else(|| panic!("{what}: no HTTP half"));
    assert_eq!(half.account_id, account_id, "{what}: the half's account");
    assert_eq!(
        test.server
            .inner
            .cache
            .http_auth
            .get(split(header).1)
            .map(|entry| entry.account_id),
        None,
        "{what}: the raw token keys no entry of a key account"
    );
    fill
}

/// Fills: a fill parked between its two cache writes, after its
/// publication, superseded by a later fill, and rolled back while a later
/// fill completes.
async fn fills(test: &mut TestServer) {
    println!("  fills");
    let account = key_account(test, FILL).await;
    let id = account.id().document_id();
    let header = basic(FILL, STRONG);

    // A fill parked after staging its HTTP half and before publishing the
    // keys. The staged half is reachable from no resident entry, and an
    // account invalidation across the gap leaves nothing cached.
    forget(test, id);
    let parked = Parked::start(id, za_test::set_fill_staged, session(header.clone())).await;
    assert!(fill_of(test, &header).is_none(), "staged: nothing resident");
    assert!(
        test.server
            .inner
            .cache
            .http_auth
            .get(split(&header).1)
            .is_none(),
        "staged: the raw token keys no entry"
    );
    invalidate_account(test, id);
    assert_eq!(parked.finish().await, 200, "staged: served");
    assert_nothing_cached(test, id);

    // Task 5 fix wave, review R2: the fence is the account's own epoch. A
    // Basic fill holds no grant scope, so the grant epoch advanced across
    // the gap does not refuse it; neither does another account's
    // invalidation.
    let parked = Parked::start(id, za_test::set_fill_staged, session(header.clone())).await;
    bump_grant_epoch(test);
    assert_eq!(parked.finish().await, 200, "staged, grant epoch: served");
    assert_published(test, &header, id, "staged, grant epoch");
    forget(test, id);
    let parked = Parked::start(id, za_test::set_fill_staged, session(header.clone())).await;
    invalidate_account(test, other_account(id));
    assert_eq!(
        parked.finish().await,
        200,
        "staged, another account: served"
    );
    assert_published(test, &header, id, "staged, another account");
    forget(test, id);

    // A fill parked after its publication, before its recheck: the
    // account's own epoch moved in between withdraws both of its halves;
    // the grant epoch or another account's epoch does not.
    let parked = Parked::start(id, za_test::set_fill_published, session(header.clone())).await;
    assert!(fill_of(test, &header).is_some(), "published: resident");
    test.server.inner.cache.za_keys.bump_account_epoch(id);
    assert_eq!(
        parked.finish().await,
        200,
        "published, account epoch: served"
    );
    assert_nothing_cached(test, id);

    let parked = Parked::start(id, za_test::set_fill_published, session(header.clone())).await;
    bump_grant_epoch(test);
    test.server
        .inner
        .cache
        .za_keys
        .bump_account_epoch(other_account(id));
    assert_eq!(
        parked.finish().await,
        200,
        "published, grant and another account's epoch: served"
    );
    assert_published(
        test,
        &header,
        id,
        "published, grant and another account's epoch",
    );
    forget(test, id);

    // Overlapping fills with equal upstream metadata: the earlier one,
    // parked with its half staged, loses to the later one, which completes;
    // released, it withdraws its own staged half and leaves the later pair.
    let parked = Parked::start(id, za_test::set_fill_staged, session(header.clone())).await;
    let later = warm(test, &header, id, "overlap: the later fill").await;
    assert_eq!(
        parked.finish().await,
        200,
        "overlap: the earlier fill served"
    );
    let resident = fill_of(test, &header).expect("overlap: a resident fill");
    assert_eq!(
        resident.id, later.id,
        "overlap: the later fill stays resident"
    );
    assert!(half_of(test, &header).is_some(), "overlap: the later half");
    assert_eq!(halves(test, id), 1, "overlap: the earlier half withdrawn");
    assert_eq!(session(header.clone()).await, 200);
    assert_eq!(
        fill_of(test, &header).map(|fill| fill.id),
        Some(later.id),
        "overlap: the next request hits the later pair"
    );

    // An earlier fill at rollback while a later fill completes: published,
    // then the grant epoch moves and its keys are evicted; a later request
    // fills afresh; released, the earlier fill's recheck fails and its
    // rollback leaves the later pair intact.
    forget(test, id);
    let parked = Parked::start(id, za_test::set_fill_published, session(header.clone())).await;
    let earlier = fill_of(test, &header).expect("rollback: the earlier fill resident");
    test.server.inner.cache.za_keys.bump_account_epoch(id);
    test.server.inner.cache.za_keys.remove(
        &test
            .server
            .inner
            .cache
            .za_http_fingerprint("Basic", split(&header).1),
    );
    let later = warm(test, &header, id, "rollback: the later fill").await;
    assert!(later.id > earlier.id, "fill IDs increase");
    assert_eq!(
        parked.finish().await,
        200,
        "rollback: the earlier fill served"
    );
    assert_eq!(
        fill_of(test, &header).map(|fill| fill.id),
        Some(later.id),
        "rollback: the later fill stays resident"
    );
    assert!(half_of(test, &header).is_some(), "rollback: the later half");
    assert_eq!(halves(test, id), 1, "rollback: the earlier half withdrawn");
    forget(test, id);
}

/// Hits: a hit parked between its two reads, eviction of either half, and a
/// mismatched pair.
async fn hits(test: &mut TestServer) {
    println!("  hits");
    let account = key_account(test, HIT).await;
    let id = account.id().document_id();
    let header = basic(HIT, STRONG);
    forget(test, id);

    // A hit parked after reading the resident entry, before reading its
    // half: the half removed meanwhile sends it to a full login.
    let first = warm(test, &header, id, "hit: warm").await;
    let parked = Parked::start(id, za_test::set_hit, session(header.clone())).await;
    test.server
        .inner
        .cache
        .http_auth
        .remove(&lookup_of(test, &header));
    assert_eq!(parked.finish().await, 200, "hit, half removed: served");
    let second = fill_of(test, &header).expect("hit, half removed: refilled");
    assert!(second.id > first.id, "hit, half removed: a full login");

    // An account invalidation across the hit's reads.
    let parked = Parked::start(id, za_test::set_hit, session(header.clone())).await;
    invalidate_account(test, id);
    assert_eq!(
        parked.finish().await,
        200,
        "hit, account invalidated: served"
    );
    let third = fill_of(test, &header).expect("hit, account invalidated: refilled");
    assert!(
        third.id > second.id,
        "hit, account invalidated: a full login"
    );

    // Task 5 fix wave, review R2 and R9: the hit's final recheck is of the
    // account's own epoch. A Basic hit holds no grant scope, so the grant
    // epoch advanced across its reads serves the same fill.
    let parked = Parked::start(id, za_test::set_hit, session(header.clone())).await;
    bump_grant_epoch(test);
    assert_eq!(parked.finish().await, 200, "hit, grant epoch: served");
    assert_eq!(
        fill_of(test, &header).map(|fill| fill.id),
        Some(third.id),
        "hit, grant epoch: served from the cache"
    );

    // The account's own epoch moved alone (no half removed) while the hit
    // is parked after its checks: a full login, whose fill replaces the
    // earlier one and withdraws its orphaned HTTP half (review R5).
    let parked = Parked::start(id, za_test::set_hit_checked, session(header.clone())).await;
    test.server.inner.cache.za_keys.bump_account_epoch(id);
    assert_eq!(parked.finish().await, 200, "hit, own epoch: served");
    let own = fill_of(test, &header).expect("hit, own epoch: refilled");
    assert!(own.id > third.id, "hit, own epoch: a full login");
    assert_eq!(
        halves(test, id),
        1,
        "hit, own epoch: the replaced fill's half withdrawn"
    );

    // Another account's invalidation while the hit is parked after its
    // checks: served from the same fill.
    let parked = Parked::start(id, za_test::set_hit_checked, session(header.clone())).await;
    invalidate_account(test, other_account(id));
    assert_eq!(parked.finish().await, 200, "hit, another account: served");
    assert_eq!(
        fill_of(test, &header).map(|fill| fill.id),
        Some(own.id),
        "hit, another account: served from the cache"
    );

    // The resident fill replaced by a later fill while the hit is parked
    // after its checks: a full login.
    let parked = Parked::start(id, za_test::set_hit_checked, session(header.clone())).await;
    let replacement = {
        let cache = &test.server.inner.cache;
        let fp = cache.za_http_fingerprint("Basic", split(&header).1);
        let keys = cache
            .za_keys
            .resident(&fp, Instant::now())
            .resident
            .expect("hit, replaced: resident")
            .keys;
        let replacement = ZaFill {
            id: cache.za_keys.reserve_fill_id(),
            ..own
        };
        assert!(matches!(
            cache
                .za_keys
                .publish(fp, keys, replacement, Instant::now(), || true),
            Publication::Published(_)
        ));
        replacement
    };
    assert_eq!(parked.finish().await, 200, "hit, replaced: served");
    let fourth = fill_of(test, &header).expect("hit, replaced: refilled");
    assert!(
        fourth.id > replacement.id,
        "hit, replaced fill: a full login"
    );
    forget(test, id);
    let fourth = warm(test, &header, id, "hit: rewarmed").await;

    // A warm hit serves the same fill.
    assert_eq!(session(header.clone()).await, 200);
    assert_eq!(fill_of(test, &header).map(|f| f.id), Some(fourth.id));

    // Eviction of the resident half: a full login; the orphaned HTTP half
    // is unreachable.
    test.server.inner.cache.za_keys.remove(
        &test
            .server
            .inner
            .cache
            .za_http_fingerprint("Basic", split(&header).1),
    );
    let fifth = warm(test, &header, id, "resident evicted").await;
    assert!(fifth.id > fourth.id, "resident evicted: a full login");

    // Eviction of the HTTP half: a full login.
    test.server
        .inner
        .cache
        .http_auth
        .remove(&lookup_of(test, &header));
    let sixth = warm(test, &header, id, "HTTP half evicted").await;
    assert!(sixth.id > fifth.id, "HTTP half evicted: a full login");

    // A mismatched pair takes the cold path: the half re-planted with
    // another revision, credential ID, account or scope.
    let mut previous = sixth;
    let variants: [(&str, fn(&mut HttpAuthCache)); 4] = [
        ("revision", |e| e.revision = e.revision.wrapping_add(1)),
        ("credential ID", |e| {
            e.credential_id = Some(e.credential_id.unwrap_or(0).wrapping_add(7))
        }),
        ("account", |e| e.account_id = e.account_id.wrapping_add(1)),
        ("scope", |e| {
            e.token_scope = Some(common::auth::TokenScope::Grant {
                grant_id: u64::MAX,
                scopes: OAuthScopes::ALL,
            })
        }),
    ];
    for (what, alter) in variants {
        let cache = &test.server.inner.cache;
        let lookup = lookup_of(test, &header);
        let mut entry = cache.http_auth.get(&lookup).expect("the half");
        alter(&mut entry);
        cache.grant_revocations.insert(
            &cache.http_auth,
            &lookup,
            entry,
            cache.grant_revocations.epoch(),
        );
        assert_eq!(
            session(header.clone()).await,
            200,
            "mismatched {what}: served"
        );
        let next = fill_of(test, &header).expect("mismatched: refilled");
        assert!(next.id > previous.id, "mismatched {what}: a full login");
        previous = next;
    }
    forget(test, id);
}

/// Basic and Bearer have distinct fingerprints, the scheme's case does not
/// matter, and a Bearer token's suffix changes its fingerprint.
async fn schemes(test: &mut TestServer) {
    println!("  schemes");
    let account = key_account(test, SCHEME).await;
    let id = account.id().document_id();
    let header = basic(SCHEME, STRONG);
    let (_, token) = split(&header);
    let cache = &test.server.inner.cache;
    forget(test, id);

    assert!(
        cache.za_http_fingerprint("Basic", token) != cache.za_http_fingerprint("Bearer", token),
        "Basic and Bearer share a fingerprint"
    );
    assert!(
        cache.za_http_fingerprint("basic", token) == cache.za_http_fingerprint("BASIC", token),
        "the scheme's case changes the fingerprint"
    );

    // A lowercase scheme fills; an uppercase one hits the same fill.
    let lower = format!("basic {token}");
    let upper = format!("BASIC {token}");
    let fill = warm(test, &lower, id, "lowercase scheme").await;
    assert_eq!(session(upper.clone()).await, 200);
    assert_eq!(
        fill_of(test, &upper).map(|f| f.id),
        Some(fill.id),
        "the uppercase scheme hits the lowercase fill"
    );

    // The Basic token under the Bearer scheme reaches no Basic entry.
    let bearer = format!("Bearer {token}");
    assert_eq!(
        session_from("10.0.70.2", bearer.clone()).await,
        401,
        "a Bearer header carrying a Basic token was served"
    );
    assert_eq!(fill_of(test, &header).map(|f| f.id), Some(fill.id));

    // A keyed Bearer token: its exact value, suffix included, is
    // fingerprinted; the fill carries its grant.
    let (grant_id, keyed, _) = za_keyed_grant(test, SCHEME, id, STRONG, OAuthScopes::ALL).await;
    let (upstream, secret) = keyed.split_once('~').expect("a keyed token");
    let other = format!("{upstream}~{}", secret.chars().rev().collect::<String>());
    assert!(
        cache.za_http_fingerprint("Bearer", &keyed) != cache.za_http_fingerprint("Bearer", &other),
        "the suffix leaves the fingerprint unchanged"
    );
    assert!(
        cache.za_http_fingerprint("Bearer", &keyed)
            != cache.za_http_fingerprint("Bearer", upstream),
        "the suffix leaves the fingerprint unchanged"
    );
    let bearer = format!("Bearer {keyed}");
    let fill = warm(test, &bearer, id, "keyed bearer").await;
    assert!(
        matches!(fill.credential, VerifiedCredential::Bearer { grant_id: g, .. } if g == grant_id),
        "the bearer fill carries its grant: {:?}",
        fill.credential
    );
    let half = half_of(test, &bearer).unwrap();
    assert_eq!(
        half.token_scope
            .and_then(common::auth::TokenScope::grant_id),
        Some(grant_id)
    );
    assert_eq!(session(bearer.clone()).await, 200, "the keyed bearer hits");
    assert_eq!(fill_of(test, &bearer).map(|f| f.id), Some(fill.id));
    // A bearer hit keeps upstream's grant fence (task 5 fix wave, R2): the
    // grant epoch advanced across its checks sends it to a full login.
    let parked = Parked::start(id, za_test::set_hit_checked, session(bearer.clone())).await;
    bump_grant_epoch(test);
    assert_eq!(parked.finish().await, 200, "bearer, grant epoch: served");
    let refill = fill_of(test, &bearer).expect("bearer, grant epoch: refilled");
    assert!(
        matches!(refill.credential, VerifiedCredential::Bearer { .. }),
        "bearer, grant epoch: a bearer fill"
    );
    assert!(refill.id > fill.id, "bearer, grant epoch: a full login");
    crate::utils::za::za_revoke_grant(&test.server, grant_id).await;
    assert!(fill_of(test, &bearer).is_none(), "the revoked grant's keys");
    assert!(half_of(test, &bearer).is_none(), "the revoked grant's half");
    forget(test, id);
}

/// IMAP `AUTHENTICATE PLAIN`; the tagged answer.
async fn imap_login(user: String, secret: String) -> (Conn, String) {
    let mut conn = Conn::open(IMAP_PORT).await;
    conn.until(&["* OK"]).await;
    let response = STANDARD.encode(format!("\0{user}\0{secret}"));
    conn.send(&format!("a1 AUTHENTICATE PLAIN {response}\r\n"))
        .await;
    let line = conn.until(&["a1 "]).await;
    (conn, line)
}

/// True when the session's next NOOP is served.
async fn imap_open(conn: &mut Conn) -> bool {
    conn.send("a2 NOOP\r\n").await;
    loop {
        match conn.line().await {
            None => return false,
            Some(line) if line.starts_with("a2 OK") => return true,
            Some(line) if line.starts_with("* BYE") => return false,
            Some(line) if line.starts_with("a2 ") => panic!("NOOP answered {line:?}"),
            Some(_) => {}
        }
    }
}

/// A login parked after its verifying vault read, before the shared token
/// loads: a credential change committed in between, which a newly loaded
/// D19 binding or app publication would reflect, never replaces the value
/// verification read. The session is refused or ends at its next command;
/// the HTTP login caches nothing.
async fn verified_value(test: &mut TestServer) {
    println!("  verified_value");
    let account = key_account(test, VERIFIED).await;
    let id = account.id().document_id();

    // The primary password changed while the IMAP login is parked.
    let parked = HookParked::start(
        id,
        test_hooks::set_verified_read_pause,
        imap_login(VERIFIED.into(), STRONG.into()),
    )
    .await;
    za_post(
        "password",
        &json!({ "username": VERIFIED, "password": STRONG, "new_password": NEW }),
    )
    .await
    .expect(200);
    let (mut conn, line) = parked.finish().await;
    assert!(
        !line.starts_with("a1 OK") || !imap_open(&mut conn).await,
        "a new binding replaced the verified one: {line:?}"
    );

    // An app password revoked and its ID reissued while the login is parked.
    let first = za_app_password(VERIFIED, NEW, "verified, first").await;
    let parked = HookParked::start(
        id,
        test_hooks::set_verified_read_pause,
        imap_login(VERIFIED.into(), first.clone()),
    )
    .await;
    let first_id = common::auth::credential::AppPassword::parse(&first)
        .unwrap()
        .credential_id;
    za_post(
        "app-password/revoke",
        &json!({ "username": VERIFIED, "password": NEW, "credential_id": first_id }),
    )
    .await
    .expect(200);
    let replacement = za_app_password(VERIFIED, NEW, "verified, replacement").await;
    assert_eq!(
        common::auth::credential::AppPassword::parse(&replacement)
            .unwrap()
            .credential_id,
        first_id,
        "the replacement reuses the credential ID"
    );
    let (mut conn, line) = parked.finish().await;
    assert!(
        !line.starts_with("a1 OK") || !imap_open(&mut conn).await,
        "a new publication replaced the verified one: {line:?}"
    );

    // Over HTTP: the primary password changed while a Basic login is
    // parked after its vault read. It may be served, never cached, and the
    // old password is refused afterwards.
    forget(test, id);
    let header = basic(VERIFIED, NEW);
    let parked = HookParked::start(
        id,
        test_hooks::set_verified_read_pause,
        session_from("10.0.70.3", header.clone()),
    )
    .await;
    za_post(
        "password",
        &json!({ "username": VERIFIED, "password": NEW, "new_password": STRONG }),
    )
    .await
    .expect(200);
    let status = parked.finish().await;
    assert!(status == 200 || status == 401, "{status}");
    assert!(fill_of(test, &header).is_none(), "the crossed login cached");
    assert_eq!(session_from("10.0.70.4", header.clone()).await, 401);
    forget(test, id);
}

/// A successful Basic login that is ineligible for publication (an
/// unrelated vault write moved the generation after verification) is served
/// with its keys and its verified credential, and caches nothing.
async fn ineligible_basic(test: &mut TestServer) {
    println!("  ineligible_basic");
    let account = key_account(test, INELIGIBLE).await;
    let id = account.id().document_id();
    let account_id = account.id_string().to_string();
    let header = basic(INELIGIBLE, STRONG);
    forget(test, id);

    let request = {
        let header = header.clone();
        let account_id = account_id.clone();
        async move { mailbox_get(&header, &account_id).await }
    };
    let parked = Parked::start(id, za_test::set, request).await;
    za_app_password(INELIGIBLE, STRONG, "unrelated").await;
    let (status, response) = parked.finish().await;
    assert_eq!(
        (status, response[0].as_str()),
        (200, Some("Mailbox/get")),
        "the ineligible login was served without its keys: {response}"
    );
    assert_nothing_cached(test, id);

    // The next request fills normally.
    warm(test, &header, id, "after the ineligible login").await;
    forget(test, id);
}

/// A cached HTTP login, by primary password or by app password, whose
/// credential is then changed or revoked is refused at its next request.
async fn changed_credentials(test: &mut TestServer) {
    println!("  changed_credentials");
    let account = key_account(test, REVOKED).await;
    let id = account.id().document_id();
    forget(test, id);

    let primary = basic(REVOKED, STRONG);
    let fill = warm(test, &primary, id, "primary").await;
    assert!(
        matches!(fill.credential, VerifiedCredential::Primary { .. }),
        "{:?}",
        fill.credential
    );
    za_post(
        "password",
        &json!({ "username": REVOKED, "password": STRONG, "new_password": NEW }),
    )
    .await
    .expect(200);
    assert_eq!(
        session_from("10.0.70.5", primary.clone()).await,
        401,
        "the old password"
    );

    let app = za_app_password(REVOKED, NEW, "changed credentials").await;
    let app_header = basic(REVOKED, &app);
    let fill = warm(test, &app_header, id, "app password").await;
    let app_id = common::auth::credential::AppPassword::parse(&app)
        .unwrap()
        .credential_id;
    assert!(
        matches!(fill.credential, VerifiedCredential::AppPassword { credential_id, .. } if credential_id == app_id),
        "{:?}",
        fill.credential
    );
    za_post(
        "app-password/revoke",
        &json!({ "username": REVOKED, "password": NEW, "credential_id": app_id }),
    )
    .await
    .expect(200);
    assert_eq!(
        session_from("10.0.70.6", app_header.clone()).await,
        401,
        "the revoked app password"
    );
    forget(test, id);
}
