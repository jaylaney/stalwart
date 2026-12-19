/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! Upgrade design, "Credentials and open sessions" (Task 5, wave A): an open
//! IMAP, POP3, ManageSieve or SMTP submission session renews from the
//! credential that verified it. A key account's primary-password session
//! lives while its D19 binding does; an app-password session while its exact
//! publication stays in the vault, whatever the registry still holds; a fork
//! bearer session until its signed expiry, its grant's revocation or a D19
//! change. A session admitted at credential version zero ends once its
//! account is a key account. A refused session is closed and drops its keys.
//! Ordinary accounts keep upstream's renewal, which the controls pin.

use super::{STRONG, mail::live_keys, raw_input::SUBMISSION_PORT, user_permissions};
use crate::utils::{
    account::Account,
    jmap::JmapUtils,
    server::TestServer,
    za::{
        Conn, code, totp_url, za_app_password, za_grant_token, za_post, za_revoke_grant, za_setup,
        za_setup_token,
    },
};
use base64::{Engine, engine::general_purpose::STANDARD};
use common::{
    BuildServer,
    auth::{credential::AppPassword, oauth::scope::OAuthScopes},
    ipc::CacheInvalidation,
    za::test_hooks::VaultReadFailOnce,
};
use registry::{
    schema::{
        enums::Permission,
        prelude::{Object, ObjectInner, ObjectType},
        structs::{
            Account as RegistryAccount, AppPassword as RegistryAppPassword, Credential,
            PasswordCredential, Permissions, PermissionsList, UserAccount,
        },
    },
    types::{datetime::UTCDateTime, id::ObjectId, ipmask::IpAddrOrMask, map::Map},
};
use serde_json::json;
use std::{str::FromStr, time::Duration};
use store::{
    registry::write::{RegistryWrite, RegistryWriteResult},
    write::{BatchBuilder, now},
};
use types::{collection::Collection, field::PrincipalField, id::Id};

const IMAP_PORT: u16 = 9992;
const POP3_PORT: u16 = 4110;
const SIEVE_PORT: u16 = 4190;

/// The master user: the suite's admin, which may impersonate.
const MASTER: &str = "admin@example.com";
const MASTER_SECRET: &str = "these_pretzels_are_making_me_thirsty";

const KEY_PRIMARY: &str = "upgrade-auth-primary-key@example.com";
const KEY_APP: &str = "upgrade-auth-app-key@example.com";
const KEY_BEARER: &str = "upgrade-auth-bearer-key@example.com";
const PLAIN_BEARER: &str = "upgrade-auth-bearer-plain@example.com";
const KEY_LIMITS: &str = "upgrade-auth-limits-key@example.com";
const PLAIN_LIMITS: &str = "upgrade-auth-limits-plain@example.com";
const ZERO_TARGET: &str = "upgrade-auth-zero-target@example.com";
const ZERO_PLAIN: &str = "upgrade-auth-zero-plain@example.com";
const KEY_VAULT_ERROR: &str = "upgrade-auth-vaulterr-key@example.com";
const PLAIN_VAULT_ERROR: &str = "upgrade-auth-vaulterr-plain@example.com";
const ZERO_FAULT: &str = "upgrade-auth-zerofault-target@example.com";
const KEY_OPERATION: &str = "upgrade-auth-oprenew-key@example.com";
const PLAIN_OPERATION: &str = "upgrade-auth-oprenew-plain@example.com";
const SECONDARY_SETUP: &str = "upgrade-auth-secondary-setup@example.com";

const NEW: &str = "upgrade auth renewal passphrase 2 kestrel";
const NEW2: &str = "upgrade auth renewal passphrase 3 heron";
const PLAIN_SECRET: &str = "upgrade auth plain secret 4 wren";

/// The signed lifetime of the short bearer tokens.
const SHORT_TOKEN_SECS: u64 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Protocol {
    Imap,
    Pop3,
    Sieve,
    Smtp,
}

use Protocol::*;

const ALL: [Protocol; 4] = [Imap, Pop3, Sieve, Smtp];
/// The protocols that admit a key account's keyless login (a bearer, a
/// master user): IMAP and POP3 refuse one (mail spec 4).
const KEYLESS: [Protocol; 2] = [Sieve, Smtp];

enum Login<'x> {
    Basic(&'x str, &'x str),
    Bearer(&'x str, &'x str),
}

impl Login<'_> {
    fn sasl(&self) -> (&'static str, String) {
        match self {
            Login::Basic(user, secret) => ("PLAIN", STANDARD.encode(format!("\0{user}\0{secret}"))),
            Login::Bearer(user, token) => (
                "OAUTHBEARER",
                STANDARD.encode(format!("n,a={user},\u{1}auth=Bearer {token}\u{1}\u{1}")),
            ),
        }
    }
}

/// One authenticated session; `sender` is the address SMTP's probe names.
struct Session {
    protocol: Protocol,
    conn: Conn,
    sender: String,
    label: &'static str,
    seq: u32,
}

impl Session {
    async fn open(
        protocol: Protocol,
        login: &Login<'_>,
        sender: &str,
        label: &'static str,
    ) -> Self {
        let (mechanism, response) = login.sasl();
        let conn = match protocol {
            Imap => {
                let mut conn = Conn::open(IMAP_PORT).await;
                conn.until(&["* OK"]).await;
                conn.exchange(
                    &format!("a1 AUTHENTICATE {mechanism} {response}\r\n"),
                    "a1 OK",
                )
                .await;
                conn
            }
            Pop3 => {
                let mut conn = Conn::open(POP3_PORT).await;
                conn.until(&["+OK"]).await;
                conn.exchange(&format!("AUTH {mechanism} {response}\r\n"), "+OK")
                    .await;
                conn
            }
            Sieve => {
                let mut conn = Conn::open(SIEVE_PORT).await;
                conn.until(&["OK"]).await;
                conn.exchange(
                    &format!("AUTHENTICATE \"{mechanism}\" \"{response}\"\r\n"),
                    "OK",
                )
                .await;
                conn
            }
            Smtp => {
                let mut conn = Conn::open_smtp(SUBMISSION_PORT).await;
                conn.send("EHLO upgrade-auth.test\r\n").await;
                conn.until(&["250 "]).await;
                conn.exchange(&format!("AUTH {mechanism} {response}\r\n"), "235")
                    .await;
                conn
            }
        };
        Session {
            protocol,
            conn,
            sender: sender.to_string(),
            label,
            seq: 0,
        }
    }

    /// One protected command that renews the session's token first: IMAP
    /// NOOP, POP3 STAT, ManageSieve LISTSCRIPTS, SMTP MAIL FROM. True when it
    /// was served, false when the server closed the session.
    async fn is_open(&mut self) -> bool {
        self.seq += 1;
        match self.protocol {
            Imap => {
                let tag = format!("p{}", self.seq);
                self.conn.send(&format!("{tag} NOOP\r\n")).await;
                loop {
                    match self.conn.line().await {
                        None => return false,
                        Some(line) if line.starts_with(&format!("{tag} OK")) => return true,
                        Some(line) if line.starts_with("* BYE") => {
                            assert!(line.starts_with("* BYE Account access changed"), "{line:?}");
                            self.assert_end().await;
                            return false;
                        }
                        Some(line) if line.starts_with(&format!("{tag} ")) => {
                            panic!("{}: IMAP NOOP answered {line:?}", self.label)
                        }
                        Some(_) => {}
                    }
                }
            }
            Pop3 => {
                self.conn.send("STAT\r\n").await;
                match self.conn.line().await {
                    None => false,
                    Some(line) if line.starts_with("+OK") => true,
                    Some(line) => panic!("{}: POP3 STAT answered {line:?}", self.label),
                }
            }
            Sieve => {
                self.conn.send("LISTSCRIPTS\r\n").await;
                loop {
                    match self.conn.line().await {
                        None => return false,
                        Some(line) if line.starts_with("OK") => return true,
                        // A refused renewal is answered NO, then the
                        // connection ends.
                        Some(line) if line.starts_with("NO") || line.starts_with("BYE") => {
                            self.assert_end().await;
                            return false;
                        }
                        Some(_) => {}
                    }
                }
            }
            Smtp => {
                self.conn
                    .send(&format!("MAIL FROM:<{}>\r\n", self.sender))
                    .await;
                match self.conn.line().await {
                    None => false,
                    Some(line) if line.starts_with("250") => {
                        self.conn.exchange("RSET\r\n", "250").await;
                        true
                    }
                    Some(line) if line.starts_with("421") => {
                        self.assert_end().await;
                        false
                    }
                    Some(line) => panic!("{}: MAIL FROM answered {line:?}", self.label),
                }
            }
        }
    }

    async fn assert_end(&mut self) {
        assert_eq!(
            self.conn.line().await,
            None,
            "{}: the connection ends after the refusal",
            self.label
        );
    }
}

async fn open_all(
    protocols: &[Protocol],
    login: &Login<'_>,
    sender: &str,
    label: &'static str,
) -> Vec<Session> {
    let mut sessions = Vec::with_capacity(protocols.len());
    for protocol in protocols {
        sessions.push(Session::open(*protocol, login, sender, label).await);
    }
    sessions
}

/// The outcomes that differed from the expected ones: every case runs, and
/// the module fails at its end with the whole list.
static MISMATCHES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Every session's next protected command is served (`open`) or ends it.
async fn expect(sessions: &mut [Session], open: bool, what: &str) {
    for session in sessions.iter_mut() {
        if session.is_open().await != open {
            let mismatch = format!(
                "{what}: {} over {:?} was {}",
                session.label,
                session.protocol,
                if open { "closed" } else { "served" }
            );
            println!("    MISMATCH {mismatch}");
            MISMATCHES.lock().unwrap().push(mismatch);
        }
    }
}

/// The account's session keys are gone once its sessions ended (the HTTP
/// key cache's own entries are dropped first: the vault endpoints log in).
async fn assert_keys_dropped(test: &TestServer, account_id: u32, what: &str) {
    for _ in 0..100 {
        let caches = &test.server.inner.cache;
        caches.za_remove_account_keys(account_id);
        caches.grant_revocations.clear(&caches.http_auth);
        if live_keys(account_id) == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{what}: {} session keys still live", live_keys(account_id));
}

/// The suite's user permissions, and LISTSCRIPTS for ManageSieve's probe.
fn permissions() -> Vec<Permission> {
    let mut permissions = user_permissions();
    permissions.push(Permission::SieveListScripts);
    permissions
}

async fn key_account(test: &mut TestServer, name: &'static str) -> Account {
    let account = test
        .account(MASTER)
        .create_key_user_account(name, STRONG, "Upgrade auth", &[], permissions())
        .await;
    test.insert_account(account.clone());
    account
}

async fn plain_account(test: &TestServer, name: &'static str) -> Account {
    test.account(MASTER)
        .create_user_account(name, PLAIN_SECRET, "Upgrade auth plain", &[], permissions())
        .await
}

fn credential_id(app_password: &str) -> u32 {
    AppPassword::parse(app_password).unwrap().credential_id
}

async fn change_password(name: &str, password: &str, new_password: &str) {
    za_post(
        "password",
        &json!({ "username": name, "password": password, "new_password": new_password }),
    )
    .await
    .expect(200);
}

async fn revoke_app_password(name: &str, password: &str, credential_id: u32) {
    za_post(
        "app-password/revoke",
        &json!({ "username": name, "password": password, "credential_id": credential_id }),
    )
    .await
    .expect(200);
}

/// Edits a user account in the registry as an operator would, then applies
/// the invalidation the registry API sends.
async fn edit_user(test: &TestServer, id: Id, edit: impl FnOnce(&mut UserAccount)) {
    let server = &test.server;
    let object = server
        .registry()
        .get(ObjectId::new(ObjectType::Account, id))
        .await
        .unwrap()
        .unwrap();
    let ObjectInner::Account(account) = &object.inner else {
        panic!("not an account");
    };
    let RegistryAccount::User(user) = account.as_ref() else {
        panic!("not a user account");
    };
    let mut user = user.clone();
    edit(&mut user);
    let old_object = Object::with_revision(object.inner, object.revision);
    let result = server
        .registry()
        .write(RegistryWrite::Update {
            object: &Object::new(ObjectInner::Account(Box::new(RegistryAccount::User(user)))),
            id,
            old_object: &old_object,
        })
        .await
        .unwrap();
    assert!(
        matches!(result, RegistryWriteResult::Success(_)),
        "the account edit was rejected"
    );
    server
        .za_invalidate_account(id.document_id())
        .await
        .unwrap();
}

fn set_allowed_ips(user: &mut UserAccount, ips: &[&str]) {
    let ips = || {
        Map::new(
            ips.iter()
                .map(|ip| IpAddrOrMask::from_str(ip).unwrap())
                .collect(),
        )
    };
    for credential in user.credentials.values_mut() {
        match credential {
            Credential::Password(credential) => credential.allowed_ips = ips(),
            Credential::AppPassword(credential) | Credential::ApiKey(credential) => {
                credential.allowed_ips = ips()
            }
            Credential::Passkey(_) => {}
        }
    }
}

async fn raw_vault(test: &TestServer, account_id: u32) -> Vec<u8> {
    test.server
        .store()
        .get_value::<common::auth::vault::RawValue>(store::ValueKey::property(
            account_id,
            Collection::Principal,
            0,
            PrincipalField::ZeroAccessVault,
        ))
        .await
        .unwrap()
        .expect("a vault record")
        .0
}

async fn set_raw_vault(test: &TestServer, account_id: u32, raw: Vec<u8>) {
    let mut batch = BatchBuilder::new();
    batch
        .with_account_id(account_id)
        .with_collection(Collection::Principal)
        .with_document(0)
        .set(PrincipalField::ZeroAccessVault, raw);
    test.server.store().write_batch(&mut batch).await.unwrap();
    test.server.za_invalidate_account(account_id).await.unwrap();
}

/// The first half of an app password's revocation: its wrap leaves the
/// vault in one committed write, while the registry credential stays (the
/// cleanup the revoke endpoint does next is still pending).
async fn withdraw_publication(test: &TestServer, account_id: u32, credential_id: u32) {
    let read = test
        .server
        .za_vault_record(account_id)
        .await
        .unwrap()
        .expect("a vault record");
    let mut record = read.record.clone();
    let before = record.app_wraps.len();
    record
        .app_wraps
        .retain(|wrap| wrap.credential_id != credential_id);
    assert_eq!(record.app_wraps.len() + 1, before, "the wrap was published");
    test.server
        .za_vault_commit(account_id, &mut record, Some(&read), None, None)
        .await
        .unwrap();
}

/// The local invalidation an unrelated edit of the account sends: the
/// account token's inner is evicted, so the next renewal loads it again.
fn invalidate(test: &TestServer, account_id: u32) {
    test.server
        .invalidate_local_caches(&[CacheInvalidation::AccessToken(account_id)]);
}

/// Records a mismatch when `ok` is false.
fn check(ok: bool, what: String) {
    if !ok {
        println!("    MISMATCH {what}");
        MISMATCHES.lock().unwrap().push(what);
    }
}

async fn revoke_grant_if_present(test: &TestServer, grant_id: u64) {
    if test.server.oauth_grant(grant_id).await.unwrap().is_some() {
        za_revoke_grant(&test.server, grant_id).await;
    }
}

pub async fn test(test: &mut TestServer) {
    println!("Running the open-session renewal tests...");
    primary_binding(test).await;
    app_publication(test).await;
    fork_bearer(test).await;
    restrictions(test).await;
    version_zero(test).await;
    version_zero_lookup_error(test).await;
    secondary_across_setup(test).await;
    transient_vault(test).await;
    operation_renewal(test).await;
    let mismatches = std::mem::take(&mut *MISMATCHES.lock().unwrap());
    assert!(mismatches.is_empty(), "{mismatches:#?}");
}

/// The primary password's D19 binding: an unrelated vault write leaves the
/// sessions open; a password change, a recovery and a TOTP change each end
/// them, and the IMAP and POP3 sessions' keys drop.
async fn primary_binding(test: &mut TestServer) {
    println!("  primary_binding");
    let account = key_account(test, KEY_PRIMARY).await;
    let id = account.id().document_id();

    let mut sessions = open_all(
        &ALL,
        &Login::Basic(KEY_PRIMARY, STRONG),
        KEY_PRIMARY,
        "primary",
    )
    .await;
    expect(&mut sessions, true, "a cold primary login").await;
    za_app_password(KEY_PRIMARY, STRONG, "unrelated").await;
    expect(&mut sessions, true, "an unrelated vault write").await;
    change_password(KEY_PRIMARY, STRONG, NEW).await;
    expect(&mut sessions, false, "a password change").await;
    drop(sessions);
    assert_keys_dropped(test, id, "a password change").await;

    let mut sessions = open_all(
        &ALL,
        &Login::Basic(KEY_PRIMARY, NEW),
        KEY_PRIMARY,
        "primary",
    )
    .await;
    expect(&mut sessions, true, "a login with the new password").await;
    let recovery = za_post(
        "recover",
        &json!({
            "username": KEY_PRIMARY,
            "recovery_key": account.recovery_key.as_deref().unwrap(),
            "new_password": NEW2,
        }),
    )
    .await
    .str(200, "recovery_key");
    expect(&mut sessions, false, "a recovery").await;
    drop(sessions);
    assert_keys_dropped(test, id, "a recovery").await;
    let mut account = account;
    account.recovery_key = Some(recovery);
    test.insert_account(account);

    let mut sessions = open_all(
        &ALL,
        &Login::Basic(KEY_PRIMARY, NEW2),
        KEY_PRIMARY,
        "primary",
    )
    .await;
    expect(&mut sessions, true, "a login with the recovered password").await;
    let url = totp_url();
    za_post(
        "totp",
        &json!({ "username": KEY_PRIMARY, "password": NEW2, "otp_auth": url, "confirm": code(&url) }),
    )
    .await
    .expect(200);
    expect(&mut sessions, false, "a TOTP enrolment").await;
    drop(sessions);
    assert_keys_dropped(test, id, "a TOTP enrolment").await;
}

/// The app password's exact publication: another app password's revocation
/// and a primary-password change leave its sessions open; its own wrap's
/// removal ends them while the registry credential is still there; a reused
/// credential ID names another publication; an unusable vault record ends
/// them.
async fn app_publication(test: &mut TestServer) {
    println!("  app_publication");
    let account = key_account(test, KEY_APP).await;
    let id = account.id().document_id();
    let other = za_app_password(KEY_APP, STRONG, "another app").await;
    let app = za_app_password(KEY_APP, STRONG, "this app").await;
    let app_id = credential_id(&app);

    let mut sessions = open_all(&ALL, &Login::Basic(KEY_APP, &app), KEY_APP, "app").await;
    expect(&mut sessions, true, "a cold app-password login").await;
    revoke_app_password(KEY_APP, STRONG, credential_id(&other)).await;
    expect(&mut sessions, true, "another app password's revocation").await;
    change_password(KEY_APP, STRONG, NEW).await;
    expect(&mut sessions, true, "a primary-password change").await;

    withdraw_publication(test, id, app_id).await;
    expect(
        &mut sessions,
        false,
        "the publication withdrawn, its registry credential still present",
    )
    .await;
    drop(sessions);
    assert_keys_dropped(test, id, "the withdrawn publication").await;
    // The revoke endpoint completes the registry cleanup.
    revoke_app_password(KEY_APP, NEW, app_id).await;

    // A credential ID reused by the next app password.
    let first = za_app_password(KEY_APP, NEW, "reused id, first").await;
    let mut sessions = open_all(&ALL, &Login::Basic(KEY_APP, &first), KEY_APP, "reused").await;
    expect(&mut sessions, true, "the first holder's login").await;
    revoke_app_password(KEY_APP, NEW, credential_id(&first)).await;
    let replacement = za_app_password(KEY_APP, NEW, "reused id, replacement").await;
    assert_eq!(
        credential_id(&replacement),
        credential_id(&first),
        "the replacement reuses the revoked credential ID"
    );
    expect(
        &mut sessions,
        false,
        "the reused ID names another publication",
    )
    .await;
    drop(sessions);
    assert_keys_dropped(test, id, "the reused ID").await;

    // An unusable vault record ends the session (fail closed).
    let mut sessions = open_all(
        &ALL,
        &Login::Basic(KEY_APP, &replacement),
        KEY_APP,
        "replacement",
    )
    .await;
    expect(&mut sessions, true, "the replacement's login").await;
    let raw = raw_vault(test, id).await;
    let mut broken = raw.clone();
    *broken.last_mut().unwrap() ^= u8::MAX;
    set_raw_vault(test, id, broken).await;
    expect(&mut sessions, false, "an unusable vault record").await;
    drop(sessions);
    assert_keys_dropped(test, id, "an unusable vault record").await;
    set_raw_vault(test, id, raw).await;
    let mut sessions = open_all(
        &ALL,
        &Login::Basic(KEY_APP, &replacement),
        KEY_APP,
        "replacement",
    )
    .await;
    expect(&mut sessions, true, "a login once the record is restored").await;
}

/// A fork bearer on the protocols that accept one keyless: a valid token
/// without a key suffix logs in; an unrelated vault write leaves the session
/// open; a grant revocation, a D19 change and the signed expiry each end it.
/// The ordinary account's controls: upstream ends its session on the grant's
/// revocation and keeps it past the signed expiry.
async fn fork_bearer(test: &mut TestServer) {
    println!("  fork_bearer");
    key_account(test, KEY_BEARER).await;
    let plain = plain_account(test, PLAIN_BEARER).await;

    let (grant, token) = za_grant_token(&test.server, KEY_BEARER, OAuthScopes::ALL).await;
    assert!(!token.contains('~'), "a bearer without a key suffix");
    let mut sessions = open_all(
        &KEYLESS,
        &Login::Bearer(KEY_BEARER, &token),
        KEY_BEARER,
        "bearer",
    )
    .await;
    expect(&mut sessions, true, "a keyless bearer login").await;
    za_app_password(KEY_BEARER, STRONG, "unrelated").await;
    expect(&mut sessions, true, "an unrelated vault write").await;
    za_revoke_grant(&test.server, grant).await;
    expect(&mut sessions, false, "the grant's revocation").await;
    drop(sessions);

    let (grant, token) = za_grant_token(&test.server, KEY_BEARER, OAuthScopes::ALL).await;
    let mut sessions = open_all(
        &KEYLESS,
        &Login::Bearer(KEY_BEARER, &token),
        KEY_BEARER,
        "bearer",
    )
    .await;
    expect(&mut sessions, true, "a second bearer login").await;
    change_password(KEY_BEARER, STRONG, NEW).await;
    expect(&mut sessions, false, "a D19 change").await;
    drop(sessions);
    revoke_grant_if_present(test, grant).await;

    // Tokens whose signed expiry passes while their sessions are open.
    let server = test.server.inner.build_server();
    let mut core = (*server.core).clone();
    core.oauth.oauth_expiry_token = SHORT_TOKEN_SECS;
    let minting = common::Server {
        inner: server.inner.clone(),
        core: std::sync::Arc::new(core),
    };
    let (key_grant, key_token) = za_grant_token(&minting, KEY_BEARER, OAuthScopes::ALL).await;
    let (plain_grant, plain_token) = za_grant_token(&minting, PLAIN_BEARER, OAuthScopes::ALL).await;
    let mut key_sessions = open_all(
        &KEYLESS,
        &Login::Bearer(KEY_BEARER, &key_token),
        KEY_BEARER,
        "short bearer",
    )
    .await;
    let mut plain_sessions = open_all(
        &KEYLESS,
        &Login::Bearer(PLAIN_BEARER, &plain_token),
        PLAIN_BEARER,
        "ordinary short bearer",
    )
    .await;
    tokio::time::sleep(Duration::from_secs(SHORT_TOKEN_SECS + 2)).await;
    expect(&mut key_sessions, false, "the bearer's signed expiry").await;
    expect(
        &mut plain_sessions,
        true,
        "an ordinary session past its bearer's signed expiry (upstream)",
    )
    .await;
    drop(key_sessions);
    drop(plain_sessions);
    revoke_grant_if_present(test, key_grant).await;
    revoke_grant_if_present(test, plain_grant).await;

    let (grant, token) = za_grant_token(&test.server, PLAIN_BEARER, OAuthScopes::ALL).await;
    let mut sessions = open_all(
        &KEYLESS,
        &Login::Bearer(PLAIN_BEARER, &token),
        PLAIN_BEARER,
        "ordinary bearer",
    )
    .await;
    expect(&mut sessions, true, "an ordinary bearer login").await;
    za_revoke_grant(&test.server, grant).await;
    expect(
        &mut sessions,
        false,
        "an ordinary grant's revocation (upstream)",
    )
    .await;
    drop(sessions);

    test.account(MASTER).destroy_account(plain).await;
}

/// Restrictions upstream renewal enforces, for a key account and the
/// ordinary control alike: changed permissions and IP restrictions end the
/// sessions. The ordinary app password keeps upstream's numeric-ID renewal
/// (a reused ID renews) and its expiry.
async fn restrictions(test: &mut TestServer) {
    println!("  restrictions");
    let key = key_account(test, KEY_LIMITS).await;
    let plain = plain_account(test, PLAIN_LIMITS).await;
    let key_app = za_app_password(KEY_LIMITS, STRONG, "limits").await;

    let mut sessions = open_all(&ALL, &Login::Basic(KEY_LIMITS, STRONG), KEY_LIMITS, "key").await;
    sessions.extend(
        open_all(
            &ALL,
            &Login::Basic(PLAIN_LIMITS, PLAIN_SECRET),
            PLAIN_LIMITS,
            "plain",
        )
        .await,
    );
    expect(&mut sessions, true, "the logins").await;
    for account in [&key, &plain] {
        edit_user(test, account.id(), |user| {
            user.permissions = Permissions::Merge(PermissionsList {
                enabled_permissions: Map::new(vec![
                    Permission::UnlimitedRequests,
                    Permission::UnlimitedUploads,
                    Permission::DavPrincipalList,
                    Permission::SieveListScripts,
                ]),
                disabled_permissions: Map::new(vec![Permission::DavPrincipalSearch]),
            });
        })
        .await;
    }
    expect(&mut sessions, false, "changed permissions").await;
    drop(sessions);

    let mut sessions = open_all(&ALL, &Login::Basic(KEY_LIMITS, STRONG), KEY_LIMITS, "key").await;
    sessions.extend(
        open_all(
            &ALL,
            &Login::Basic(KEY_LIMITS, &key_app),
            KEY_LIMITS,
            "key app",
        )
        .await,
    );
    sessions.extend(
        open_all(
            &ALL,
            &Login::Basic(PLAIN_LIMITS, PLAIN_SECRET),
            PLAIN_LIMITS,
            "plain",
        )
        .await,
    );
    expect(&mut sessions, true, "the logins").await;
    for account in [&key, &plain] {
        edit_user(test, account.id(), |user| {
            set_allowed_ips(user, &["10.0.0.2"])
        })
        .await;
    }
    expect(&mut sessions, false, "an IP restriction").await;
    drop(sessions);
    for account in [&key, &plain] {
        edit_user(test, account.id(), |user| set_allowed_ips(user, &[])).await;
    }
    assert_keys_dropped(test, key.id().document_id(), "the restrictions").await;

    // The ordinary app password: a reused numeric ID renews (upstream), and
    // its expiry ends the session.
    let created = plain
        .registry_create([RegistryAppPassword {
            description: "first".to_string(),
            ..Default::default()
        }])
        .await;
    let first_id = created.created(0).object_id();
    let first = created.created(0).text_field("secret").to_string();
    let mut sessions = open_all(
        &ALL,
        &Login::Basic(PLAIN_LIMITS, &first),
        PLAIN_LIMITS,
        "plain app",
    )
    .await;
    expect(&mut sessions, true, "an ordinary app-password login").await;
    plain
        .registry_destroy(ObjectType::AppPassword, [first_id])
        .await
        .assert_destroyed(&[first_id]);
    let created = plain
        .registry_create([RegistryAppPassword {
            description: "second".to_string(),
            ..Default::default()
        }])
        .await;
    let second_id = created.created(0).object_id();
    let second = created.created(0).text_field("secret").to_string();
    assert_eq!(
        credential_id(&second),
        credential_id(&first),
        "the second app password reuses the ID"
    );
    expect(
        &mut sessions,
        true,
        "an ordinary session renewed by a reused ID (upstream)",
    )
    .await;
    plain
        .registry_update_object(
            ObjectType::AppPassword,
            second_id,
            json!({ "expiresAt": UTCDateTime::from_timestamp((now() + 2) as i64) }),
        )
        .await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    expect(&mut sessions, false, "an ordinary app password's expiry").await;
    drop(sessions);
    plain
        .registry_destroy(ObjectType::AppPassword, [second_id])
        .await
        .assert_destroyed(&[second_id]);

    test.account(MASTER).destroy_account(plain).await;
}

/// Sessions admitted at credential version zero: master-user sessions of a
/// passwordless account end once setup makes it a key account, on every
/// protocol; the ordinary control keeps upstream's version-zero renewal
/// when a password appears. A new master-user login of the key account
/// stays keyless: refused by IMAP, admitted by ManageSieve and SMTP, whose
/// sessions renew across an unrelated vault write.
async fn version_zero(test: &mut TestServer) {
    println!("  version_zero");
    let admin = test.account(MASTER).clone();
    let mut target = admin
        .create_passwordless_user_account(ZERO_TARGET, STRONG, "Zero", &[], permissions())
        .await;
    let plain = admin
        .create_passwordless_user_account(
            ZERO_PLAIN,
            PLAIN_SECRET,
            "Zero plain",
            &[],
            permissions(),
        )
        .await;
    let target_master = format!("{ZERO_TARGET}%{MASTER}");
    let plain_master = format!("{ZERO_PLAIN}%{MASTER}");

    let mut target_sessions = open_all(
        &ALL,
        &Login::Basic(&target_master, MASTER_SECRET),
        ZERO_TARGET,
        "pre-setup master",
    )
    .await;
    let mut plain_sessions = open_all(
        &ALL,
        &Login::Basic(&plain_master, MASTER_SECRET),
        ZERO_PLAIN,
        "ordinary master",
    )
    .await;
    expect(&mut target_sessions, true, "a pre-setup master-user login").await;
    expect(&mut plain_sessions, true, "an ordinary master-user login").await;

    let token = za_setup_token(&admin, ZERO_TARGET).await;
    target.recovery_key = Some(za_setup(ZERO_TARGET, &token, STRONG).await);
    test.insert_account(target.clone());
    expect(
        &mut target_sessions,
        false,
        "a version-zero session of a now-key account",
    )
    .await;
    drop(target_sessions);
    assert_keys_dropped(test, target.id().document_id(), "the setup").await;

    edit_user(test, plain.id(), |user| {
        let credential_id = Id::from(user.next_credential_id());
        user.credentials
            .push(Credential::Password(PasswordCredential {
                credential_id,
                secret: "upgrade-auth version-zero control".to_string(),
                ..Default::default()
            }));
    })
    .await;
    expect(
        &mut plain_sessions,
        true,
        "an ordinary version-zero session once a password appears (upstream)",
    )
    .await;
    drop(plain_sessions);

    // A new master-user login of the key account: keyless.
    let mut imap = Conn::open(IMAP_PORT).await;
    imap.until(&["* OK"]).await;
    let (_, response) = Login::Basic(&target_master, MASTER_SECRET).sasl();
    imap.send(&format!("a1 AUTHENTICATE PLAIN {response}\r\n"))
        .await;
    let line = imap.until(&["a1 "]).await;
    assert!(line.starts_with("a1 NO [NOPERM]"), "{line:?}");
    drop(imap);
    let mut sessions = open_all(
        &KEYLESS,
        &Login::Basic(&target_master, MASTER_SECRET),
        ZERO_TARGET,
        "key master",
    )
    .await;
    expect(&mut sessions, true, "a master-user login of a key account").await;
    assert_keys_dropped(test, target.id().document_id(), "the keyless master login").await;
    za_app_password(ZERO_TARGET, STRONG, "unrelated").await;
    expect(
        &mut sessions,
        true,
        "a master-user session renewed across an unrelated vault write",
    )
    .await;
    drop(sessions);

    admin.destroy_account(plain).await;
}

/// Whole-branch review A1: a session an ordinary account opened with a
/// secondary credential (an app password) ends once setup makes the account
/// a key account, even when the key account's own app password, made
/// through the vault endpoint, reuses the session's credential ID. The
/// session was admitted at a nonzero credential version and carries no
/// verifying credential, so neither the version-zero rule nor upstream's
/// scope-0 version check refuses it; `za_renewal_check`'s secondary rule
/// does, on every protocol.
async fn secondary_across_setup(test: &mut TestServer) {
    println!("  secondary_across_setup");
    let admin = test.account(MASTER).clone();
    // Its password is the key account's own from setup on (`STRONG`), as
    // the suite's later modules expect of a key account.
    let mut target = admin
        .create_user_account(SECONDARY_SETUP, STRONG, "Secondary", &[], permissions())
        .await;
    let id = target.id();
    let created = target
        .registry_create([RegistryAppPassword {
            description: "pre-setup".to_string(),
            ..Default::default()
        }])
        .await;
    let first = created.created(0).text_field("secret").to_string();

    let mut sessions = open_all(
        &ALL,
        &Login::Basic(SECONDARY_SETUP, &first),
        SECONDARY_SETUP,
        "pre-setup app",
    )
    .await;
    expect(&mut sessions, true, "a pre-setup app-password login").await;

    // Setup requires an account without credentials: both go.
    edit_user(test, id, |user| user.credentials = Default::default()).await;
    let token = za_setup_token(&admin, SECONDARY_SETUP).await;
    target.recovery_key = Some(za_setup(SECONDARY_SETUP, &token, STRONG).await);
    test.insert_account(target.clone());

    // The key account's own app password takes the session's credential ID.
    let reused = za_app_password(SECONDARY_SETUP, STRONG, "reuses the id").await;
    assert_eq!(
        credential_id(&reused),
        credential_id(&first),
        "the vault endpoint's app password reuses the pre-setup ID"
    );
    expect(
        &mut sessions,
        false,
        "a pre-setup secondary-credential session after setup and ID reuse",
    )
    .await;
    drop(sessions);
    revoke_app_password(SECONDARY_SETUP, STRONG, credential_id(&reused)).await;
}

/// The lines an IMAP session writes until `tag`'s answer, a BYE, or its
/// connection's end (`None`), the last included.
async fn imap_answer(conn: &mut Conn, tag: &str) -> Vec<Option<String>> {
    let mut lines = Vec::new();
    loop {
        let line = conn.line().await;
        let last = line
            .as_ref()
            .is_none_or(|line| line.starts_with(tag) || line.starts_with("* BYE"));
        lines.push(line);
        if last {
            return lines;
        }
    }
}

/// Task 5 fix wave 2, F1: the version-zero rule's account lookup fails for
/// a keyless session (a pre-setup master-user session): the command is
/// answered with the error, unserved and without closing the session, and
/// its token stays unrenewed, so the next command looks the account up
/// again and is refused (the session closes). The fault hits the lookup's
/// own vault read: both caches are cold, so the renewal reads the vault
/// twice, at the account token's load and at the account's load, and the
/// second fails.
async fn version_zero_lookup_error(test: &mut TestServer) {
    println!("  version_zero_lookup_error");
    let admin = test.account(MASTER).clone();
    let mut target = admin
        .create_passwordless_user_account(ZERO_FAULT, STRONG, "Zero fault", &[], permissions())
        .await;
    let id = target.id().document_id();
    let master = format!("{ZERO_FAULT}%{MASTER}");
    let mut session = Session::open(
        Imap,
        &Login::Basic(&master, MASTER_SECRET),
        ZERO_FAULT,
        "pre-setup lookup error",
    )
    .await;
    expect(
        std::slice::from_mut(&mut session),
        true,
        "a pre-setup master-user login",
    )
    .await;

    let token = za_setup_token(&admin, ZERO_FAULT).await;
    target.recovery_key = Some(za_setup(ZERO_FAULT, &token, STRONG).await);
    test.insert_account(target.clone());
    test.server.invalidate_local_caches(&[
        CacheInvalidation::AccessToken(id),
        CacheInvalidation::Account(id),
    ]);
    let fault = VaultReadFailOnce::after(id, 1);
    session.conn.send("z1 NOOP\r\n").await;
    let lines = imap_answer(&mut session.conn, "z1 ").await;
    check(
        matches!(lines.last(), Some(Some(line)) if line.starts_with("z1 ") && !line.starts_with("z1 OK")),
        format!("a version-zero lookup error answered {lines:?}"),
    );
    check(
        !fault.is_armed(),
        "the version-zero lookup's vault read took no fault".to_string(),
    );
    drop(fault);
    expect(
        std::slice::from_mut(&mut session),
        false,
        "the command after a version-zero lookup error",
    )
    .await;
    drop(session);
}

/// Task 5 fix wave, review R1 and R10 (owner decision A4, outcome-note item
/// 1059): a transient vault error during a key account's renewal ends the
/// session, fail closed, on IMAP, POP3, ManageSieve and SMTP submission, and
/// the IMAP and POP3 sessions' keys drop. The fault is one-shot, so each
/// session meets its own: once at the account token's load (the inner
/// evicted by an invalidation), once at the renewal check's own read (a
/// fresh login's first command, its inner still cached). The ordinary
/// control: an ordinary account's renewal reads no vault record, so the
/// armed fault stays unread and its sessions stay open (upstream's path).
async fn transient_vault(test: &mut TestServer) {
    println!("  transient_vault");
    let account = key_account(test, KEY_VAULT_ERROR).await;
    let id = account.id().document_id();
    let plain = plain_account(test, PLAIN_VAULT_ERROR).await;
    let plain_id = plain.id().document_id();
    let login = Login::Basic(KEY_VAULT_ERROR, STRONG);

    for protocol in ALL {
        // At the account token's load, after an invalidation.
        let mut session = Session::open(protocol, &login, KEY_VAULT_ERROR, "vault error").await;
        expect(
            std::slice::from_mut(&mut session),
            true,
            "before the vault error",
        )
        .await;
        invalidate(test, id);
        let fault = VaultReadFailOnce::new(id);
        expect(
            std::slice::from_mut(&mut session),
            false,
            "a vault error at the account token's load",
        )
        .await;
        check(
            !fault.is_armed(),
            format!("{protocol:?}: the renewal after an invalidation read no vault record"),
        );
        drop(fault);
        drop(session);
        if matches!(protocol, Imap | Pop3) {
            assert_keys_dropped(test, id, "a vault error at the token's load").await;
        }

        // At the renewal check's read: a fresh login renews once on its
        // first command, while its inner is still cached.
        let mut session = Session::open(protocol, &login, KEY_VAULT_ERROR, "vault error").await;
        let fault = VaultReadFailOnce::new(id);
        expect(
            std::slice::from_mut(&mut session),
            false,
            "a vault error at the renewal check's read",
        )
        .await;
        check(
            !fault.is_armed(),
            format!("{protocol:?}: a fresh login's first command read no vault record"),
        );
        drop(fault);
        drop(session);
        if matches!(protocol, Imap | Pop3) {
            assert_keys_dropped(test, id, "a vault error at the check's read").await;
        }
    }

    // The ordinary control.
    let mut sessions = open_all(
        &ALL,
        &Login::Basic(PLAIN_VAULT_ERROR, PLAIN_SECRET),
        PLAIN_VAULT_ERROR,
        "ordinary vault error",
    )
    .await;
    expect(&mut sessions, true, "an ordinary login").await;
    invalidate(test, plain_id);
    let fault = VaultReadFailOnce::new(plain_id);
    expect(
        &mut sessions,
        true,
        "an ordinary renewal with a vault fault armed (upstream)",
    )
    .await;
    check(
        fault.is_armed(),
        "an ordinary account's renewal read a vault record".to_string(),
    );
    drop(fault);
    drop(sessions);
    test.account(MASTER).destroy_account(plain).await;
}

/// Task 5 fix wave 2, F2: an IMAP operation that renews the session's token
/// on its own (CREATE's mailbox refresh), while the token is current so the
/// access check takes upstream's fast path, meets a transient vault error:
/// a key account's session ends (a BYE, then the connection's end) and its
/// keys drop. The ordinary control reads no vault record, so the fault
/// stays armed and CREATE is served (upstream).
async fn operation_renewal(test: &mut TestServer) {
    println!("  operation_renewal");
    let account = key_account(test, KEY_OPERATION).await;
    let id = account.id().document_id();
    let plain = plain_account(test, PLAIN_OPERATION).await;
    let plain_id = plain.id().document_id();

    for (name, secret, account_id, is_key) in [
        (KEY_OPERATION, STRONG, id, true),
        (PLAIN_OPERATION, PLAIN_SECRET, plain_id, false),
    ] {
        let mut session =
            Session::open(Imap, &Login::Basic(name, secret), name, "operation renewal").await;
        // The login's first command renews it, so the token is current.
        expect(
            std::slice::from_mut(&mut session),
            true,
            "an operation session's first command",
        )
        .await;
        let fault = VaultReadFailOnce::new(account_id);
        session.conn.send("o1 CREATE \"upgrade-oprenew\"\r\n").await;
        let mut lines = imap_answer(&mut session.conn, "o1 ").await;
        if is_key {
            if matches!(lines.last(), Some(Some(line)) if line.starts_with("* BYE")) {
                lines.push(session.conn.line().await);
            }
            check(
                matches!(
                    lines.as_slice(),
                    [.., Some(bye), None] if bye.starts_with("* BYE Account access changed")
                ) && !lines.iter().flatten().any(|line| line.starts_with("o1 ")),
                format!("a key account's refused CREATE renewal wrote {lines:?}"),
            );
            check(
                !fault.is_armed(),
                "a key account's CREATE read no vault record".to_string(),
            );
            drop(fault);
            drop(session);
            assert_keys_dropped(test, id, "a refused operation renewal").await;
        } else {
            check(
                matches!(lines.last(), Some(Some(line)) if line.starts_with("o1 OK")),
                format!("an ordinary CREATE with a vault fault armed answered {lines:?}"),
            );
            check(
                fault.is_armed(),
                "an ordinary account's CREATE read a vault record".to_string(),
            );
            drop(fault);
            session
                .conn
                .exchange("o2 DELETE \"upgrade-oprenew\"\r\n", "o2 OK")
                .await;
            drop(session);
        }
    }
    test.account(MASTER).destroy_account(plain).await;
}
