/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! Upgrade design, "Credentials and open sessions" (Task 5, wave C): the
//! long-lived sessions renew from the credential that verified them.
//!
//! - A JMAP WebSocket or EventSource is admitted only while the publication
//!   or bearer that verified it still authorizes it, checked before the
//!   stream is accepted and again before the upgraded socket subscribes; it
//!   is checked again before every request's dispatch, push flush and
//!   EventSource output, and a refused check ends it. An unrelated eviction
//!   renews the same publication. Streams stay keyless.
//! - IMAP IDLE checks on each wake and before its completion on DONE; a
//!   refused renewal ends the connection and drops its keys.
//! - R48: an authenticated raw read of IMAP, POP3, ManageSieve or SMTP
//!   submission is traced only while the session's token is current; after
//!   any invalidation the whole read (fragments, pipelined commands,
//!   compressed IMAP and the parser's diagnostics) is traced redacted until
//!   renewal succeeds or closes the session.

use super::{
    STRONG,
    mail::{Traced, deliver, live_keys, message_with},
    raw_input::SUBMISSION_PORT,
    tracing::{WsStream, ws_recv, ws_send},
    user_permissions,
    websocket::enable_state_push,
};
use crate::utils::{
    account::Account,
    server::TestServer,
    smtp::SmtpConnection,
    tls::fixture_https_client_builder,
    za::{
        AcceptAnyCert, Conn, HookParked, SERVER_URL, za_app_password, za_grant_token, za_post,
        za_revoke_grant, za_setup, za_setup_token,
    },
};
use base64::{Engine, engine::general_purpose::STANDARD};
use common::{
    BuildServer,
    auth::{credential::AppPassword, oauth::scope::OAuthScopes},
    ipc::CacheInvalidation,
    za::test_hooks::{self, VaultReadFailOnce},
};
use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress};
use registry::schema::enums::Permission;
use rustls::pki_types::ServerName;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio_rustls::TlsConnector;
use trc::{EventType, ImapEvent, ManageSieveEvent, Pop3Event, SmtpEvent};

const IMAP_PORT: u16 = 9992;
const POP3_PORT: u16 = 4110;
const SIEVE_PORT: u16 = 4190;

const MASTER: &str = "admin@example.com";
const MASTER_SECRET: &str = "these_pretzels_are_making_me_thirsty";

const STREAM_KEY: &str = "upgrade-auth-stream-key@example.com";
const STREAM_BEARER: &str = "upgrade-auth-streambearer-key@example.com";
const IDLE_KEY: &str = "upgrade-auth-idle-key@example.com";
const TRACE_PLAIN: &str = "upgrade-auth-trace-plain@example.com";
const TRACE_ZERO: &str = "upgrade-auth-tracezero-target@example.com";
const STREAM_VAULT: &str = "upgrade-auth-streamvault-key@example.com";

const NEW: &str = "upgrade auth stream passphrase 2 dunlin";
const NEW2: &str = "upgrade auth stream passphrase 4 godwit";
const NEW3: &str = "upgrade auth stream passphrase 5 plover";
const PLAIN_SECRET: &str = "upgrade auth trace secret 3 avocet";
const SHORT_TOKEN_SECS: u64 = 3;

const MAIL_USING: [&str; 2] = ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"];

/// The outcomes that differed from the expected ones: every case runs, and
/// the module fails at its end with the whole list.
static MISMATCHES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn check(ok: bool, what: impl Into<String>) {
    if !ok {
        let what = what.into();
        println!("    MISMATCH {what}");
        MISMATCHES.lock().unwrap().push(what);
    }
}

fn basic(name: &str, secret: &str) -> String {
    format!("Basic {}", STANDARD.encode(format!("{name}:{secret}")))
}

fn permissions() -> Vec<Permission> {
    let mut permissions = user_permissions();
    permissions.push(Permission::SieveListScripts);
    permissions.push(Permission::ImapIdle);
    permissions
}

async fn key_account(test: &mut TestServer, name: &'static str) -> Account {
    let account = test
        .account(MASTER)
        .create_key_user_account(name, STRONG, "Upgrade stream", &[], permissions())
        .await;
    test.insert_account(account.clone());
    account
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

fn credential_id(app_password: &str) -> u32 {
    AppPassword::parse(app_password).unwrap().credential_id
}

/// Drops every HTTP authentication the caches hold for the account, so the
/// next login verifies its credential (a cache miss).
fn forget(test: &TestServer, account_id: u32) {
    let cache = &test.server.inner.cache;
    cache.za_keys.remove_account(account_id);
    cache
        .http_auth
        .retain(|entry| entry.account_id != account_id);
}

/// The local invalidation an unrelated edit of the account sends.
fn invalidate(test: &TestServer, account_id: u32) {
    test.server
        .invalidate_local_caches(&[CacheInvalidation::AccessToken(account_id)]);
}

fn client() -> reqwest::Client {
    fixture_https_client_builder()
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap()
}

/// `GET /jmap/session`: warms the HTTP caches for `authorization`.
async fn warm(authorization: &str, ip: &'static str) -> u16 {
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

/// Creates a mailbox in the account (a keyless route): a state change its
/// streams are told of. Resolves to the HTTP status.
async fn touch(authorization: String, account_id: String, name: String) -> u16 {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let name = format!(
        "{name}-{}",
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    client()
        .post(format!("{SERVER_URL}/jmap"))
        .header("Authorization", authorization)
        .header("X-Forwarded-For", "10.0.71.200")
        .header("Content-Type", "application/json")
        .body(
            json!({
                "using": MAIL_USING,
                "methodCalls": [["Mailbox/set", {
                    "accountId": account_id,
                    "create": { "m": { "name": name } }
                }, "c0"]]
            })
            .to_string(),
        )
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

/// A raw TLS connection to the HTTP listener.
async fn http_tls() -> WsStream {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAnyCert(provider)))
        .with_no_client_auth();
    let tcp = tokio::net::TcpStream::connect("127.0.0.1:8899")
        .await
        .unwrap();
    let tls = TlsConnector::from(Arc::new(config))
        .connect(ServerName::try_from("127.0.0.1").unwrap(), tcp)
        .await
        .unwrap();
    BufReader::new(tls)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Stream {
    WebSocket,
    EventSource,
}

/// Opens a stream with `authorization` from `ip`: its status line and, past
/// the response head, the connection.
async fn open(stream: Stream, authorization: String, ip: &'static str) -> (String, WsStream) {
    let mut conn = http_tls().await;
    let request = match stream {
        Stream::WebSocket => format!(
            "GET /jmap/ws HTTP/1.1\r\nHost: 127.0.0.1:8899\r\nAuthorization: {authorization}\r\nX-Forwarded-For: {ip}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Protocol: jmap\r\n\r\n"
        ),
        Stream::EventSource => format!(
            "GET /jmap/eventsource?types=*&closeafter=no HTTP/1.1\r\nHost: 127.0.0.1:8899\r\nAuthorization: {authorization}\r\nX-Forwarded-For: {ip}\r\nAccept: text/event-stream\r\n\r\n"
        ),
    };
    conn.write_all(request.as_bytes()).await.unwrap();
    conn.flush().await.unwrap();
    let mut status = String::new();
    tokio::time::timeout(Duration::from_secs(10), conn.read_line(&mut status))
        .await
        .expect("timed out waiting for the stream's status")
        .unwrap();
    loop {
        let mut line = String::new();
        let read = tokio::time::timeout(Duration::from_secs(10), conn.read_line(&mut line))
            .await
            .expect("timed out reading the response head")
            .unwrap_or(0);
        if read == 0 || line == "\r\n" {
            break;
        }
    }
    (status, conn)
}

fn admitted(stream: Stream, status: &str) -> bool {
    match stream {
        Stream::WebSocket => status.starts_with("HTTP/1.1 101"),
        Stream::EventSource => status.starts_with("HTTP/1.1 200"),
    }
}

fn refused(status: &str) -> bool {
    status.starts_with("HTTP/1.1 4")
}

/// What a stream delivered next.
#[derive(Debug)]
enum Next {
    /// A WebSocket text frame or an EventSource event's name.
    Output(String),
    /// A close frame (its code) or the connection's end.
    Closed(Option<u16>),
    /// Nothing within the limit.
    Quiet,
}

async fn next(stream: Stream, conn: &mut WsStream, limit: Duration) -> Next {
    let read = async {
        match stream {
            Stream::WebSocket => loop {
                match ws_recv(conn).await {
                    None => return Next::Closed(None),
                    Some((0x8, payload)) => {
                        return Next::Closed(
                            (payload.len() >= 2)
                                .then(|| u16::from_be_bytes([payload[0], payload[1]])),
                        );
                    }
                    Some((0x9, payload)) => ws_send(conn, 0xa, &payload).await,
                    Some((0x1, payload)) => {
                        return Next::Output(String::from_utf8_lossy(&payload).into_owned());
                    }
                    Some(_) => {}
                }
            },
            Stream::EventSource => loop {
                let mut line = String::new();
                match conn.read_line(&mut line).await {
                    Ok(0) | Err(_) => return Next::Closed(None),
                    Ok(_) => {
                        let line = line.trim_end();
                        if let Some(event) = line.strip_prefix("event: ") {
                            if event != "ping" {
                                return Next::Output(event.to_string());
                            }
                        } else if line == "0" {
                            // The chunked body's terminal chunk.
                            return Next::Closed(None);
                        }
                    }
                }
            },
        }
    };
    tokio::time::timeout(limit, read)
        .await
        .unwrap_or(Next::Quiet)
}

/// Reads whatever the stream had queued (pushes of earlier steps) until it
/// is quiet; `Some` with the close code when it ended meanwhile.
async fn drain(stream: Stream, conn: &mut WsStream) -> Option<Option<u16>> {
    loop {
        match next(stream, conn, Duration::from_millis(500)).await {
            Next::Output(_) => {}
            Next::Closed(code) => return Some(code),
            Next::Quiet => return None,
        }
    }
}

/// The stream ends (a WebSocket with a policy close) before it writes
/// anything else.
async fn expect_closed(stream: Stream, conn: &mut WsStream, what: &str) {
    match next(stream, conn, Duration::from_secs(5)).await {
        Next::Closed(code) if stream == Stream::EventSource || code == Some(1008) => {}
        other => check(false, format!("{what}: {stream:?} delivered {other:?}")),
    }
}

/// A WebSocket request served (`true`) or the socket ended without a reply.
async fn ws_served(conn: &mut WsStream, what: &str) -> bool {
    let request = json!({
        "@type": "Request",
        "id": "r",
        "using": ["urn:ietf:params:jmap:core"],
        "methodCalls": [["Core/echo", { "upgrade": "stream" }, "c0"]]
    });
    if let Some(code) = drain(Stream::WebSocket, conn).await {
        check(
            code == Some(1008),
            format!("{what}: closed with {code:?}, not a policy close"),
        );
        return false;
    }
    ws_send(conn, 0x1, request.to_string().as_bytes()).await;
    loop {
        match next(Stream::WebSocket, conn, Duration::from_secs(10)).await {
            Next::Output(reply) => {
                let reply: Value = serde_json::from_str(&reply).unwrap();
                if reply["@type"] == "StateChange" {
                    continue;
                }
                assert_eq!(reply["@type"], "Response", "{what}: {reply}");
                return true;
            }
            Next::Closed(code) => {
                check(
                    code == Some(1008),
                    format!("{what}: closed with {code:?}, not a policy close"),
                );
                return false;
            }
            Next::Quiet => panic!("{what}: no reply and no close"),
        }
    }
}

/// After a state change of the account, the stream delivers it (`true`) or
/// ends without it.
async fn notified(
    stream: Stream,
    conn: &mut WsStream,
    trigger: impl std::future::Future<Output = u16>,
    what: &str,
) -> bool {
    if let Some(code) = drain(stream, conn).await {
        check(
            stream == Stream::EventSource || code == Some(1008),
            format!("{what}: closed with {code:?}, not a policy close"),
        );
        return false;
    }
    assert_eq!(trigger.await, 200, "{what}: the state change");
    match next(stream, conn, Duration::from_secs(10)).await {
        Next::Output(_) => true,
        Next::Closed(code) => {
            check(
                stream == Stream::EventSource || code == Some(1008),
                format!("{what}: closed with {code:?}, not a policy close"),
            );
            false
        }
        Next::Quiet => panic!("{what}: no state change and no close"),
    }
}

/// Opens a stream that must be admitted; a WebSocket asks for Mailbox
/// pushes.
async fn admit(stream: Stream, authorization: String, ip: &'static str, what: &str) -> WsStream {
    let (status, mut conn) = open(stream, authorization, ip).await;
    assert!(admitted(stream, &status), "{what}: {stream:?} {status:?}");
    if stream == Stream::WebSocket {
        enable_state_push(&mut conn, "Mailbox").await;
    }
    conn
}

pub async fn test(test: &mut TestServer) {
    println!("Running the upgrade's stream and trace renewal tests (Task 5, wave C)...");
    streams(test).await;
    bearer_streams(test).await;
    stream_vault_errors(test).await;
    idle(test).await;
    traces(test).await;
    let mismatches = std::mem::take(&mut *MISMATCHES.lock().unwrap());
    assert!(
        mismatches.is_empty(),
        "{} outcomes differed:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
}

/// WebSocket and EventSource streams of a key account's primary password and
/// app password.
async fn streams(test: &mut TestServer) {
    println!("  streams");
    let account = key_account(test, STREAM_KEY).await;
    let id = account.id().document_id();
    let account_id = account.id_string().to_string();
    let mut password = STRONG;
    let mut other = NEW;
    let touch_as = |password: &str, name: &str| {
        touch(
            basic(STREAM_KEY, password),
            account_id.clone(),
            name.to_string(),
        )
    };

    for stream in [Stream::WebSocket, Stream::EventSource] {
        // Admission on a cache hit and on a miss; served while current.
        assert_eq!(warm(&basic(STREAM_KEY, password), "10.0.71.1").await, 200);
        let mut hit = admit(stream, basic(STREAM_KEY, password), "10.0.71.1", "hit").await;
        forget(test, id);
        let mut miss = admit(stream, basic(STREAM_KEY, password), "10.0.71.1", "miss").await;
        let label = format!("{stream:?} hit");
        check(
            notified(stream, &mut hit, touch_as(password, "hit-1"), &label).await,
            format!("{label}: a current stream is notified"),
        );
        let label = format!("{stream:?} miss");
        check(
            notified(stream, &mut miss, touch_as(password, "miss-1"), &label).await,
            format!("{label}: a current stream is notified"),
        );

        // An unrelated eviction renews the same publication.
        invalidate(test, id);
        let label = format!("{stream:?} unrelated eviction");
        check(
            notified(stream, &mut hit, touch_as(password, "evicted-1"), &label).await,
            format!("{label}: renewed"),
        );
        if stream == Stream::WebSocket {
            invalidate(test, id);
            check(
                ws_served(&mut hit, "WebSocket request after an eviction").await,
                "an unrelated eviction ends a WebSocket's request",
            );
        }

        // A password change ends both.
        change_password(STREAM_KEY, password, other).await;
        std::mem::swap(&mut password, &mut other);
        let label = format!("{stream:?} hit after a password change");
        check(
            !notified(stream, &mut hit, touch_as(password, "changed-1"), &label).await,
            format!("{label}: still notified"),
        );
        if stream == Stream::WebSocket {
            check(
                !ws_served(&mut miss, "WebSocket miss after a password change").await,
                "a WebSocket request served after the password change",
            );
        } else {
            let label = format!("{stream:?} miss after a password change");
            check(
                !notified(stream, &mut miss, touch_as(password, "changed-2"), &label).await,
                format!("{label}: still notified"),
            );
        }
    }

    // A login crossed by a password change during its admission.
    for (stream, ip) in [
        (Stream::WebSocket, "10.0.71.2"),
        (Stream::EventSource, "10.0.71.3"),
    ] {
        forget(test, id);
        let parked = HookParked::start(
            id,
            test_hooks::set_verified_read_pause,
            open(stream, basic(STREAM_KEY, password), ip),
        )
        .await;
        change_password(STREAM_KEY, password, other).await;
        std::mem::swap(&mut password, &mut other);
        let (status, mut conn) = parked.finish().await;
        check(
            refused(&status),
            format!("{stream:?} admitted across a password change: {status:?}"),
        );
        if admitted(stream, &status) {
            if stream == Stream::WebSocket {
                enable_state_push(&mut conn, "Mailbox").await;
            }
            check(
                !notified(stream, &mut conn, touch_as(password, "crossed"), "crossed").await,
                format!("{stream:?} crossed admission notified"),
            );
        }
    }

    // A WebSocket upgraded, then revoked before it subscribes: closed at
    // once, before any request or push.
    let parked = HookParked::start(
        id,
        test_hooks::set_stream_subscribe_pause,
        open(Stream::WebSocket, basic(STREAM_KEY, password), "10.0.71.4"),
    )
    .await;
    change_password(STREAM_KEY, password, other).await;
    std::mem::swap(&mut password, &mut other);
    let (status, mut conn) = parked.finish().await;
    assert!(admitted(Stream::WebSocket, &status), "{status:?}");
    match next(Stream::WebSocket, &mut conn, Duration::from_secs(3)).await {
        Next::Closed(Some(1008)) => {}
        other => check(
            false,
            format!("a WebSocket revoked before it subscribed: {other:?}"),
        ),
    }

    // Revocation parked before a request's dispatch.
    let conn = admit(
        Stream::WebSocket,
        basic(STREAM_KEY, password),
        "10.0.71.1",
        "dispatch",
    )
    .await;
    let parked = HookParked::start(id, test_hooks::set_stream_dispatch_pause, async move {
        let mut conn = conn;
        let request = json!({
            "@type": "Request",
            "id": "parked",
            "using": ["urn:ietf:params:jmap:core"],
            "methodCalls": [["Core/echo", {}, "c0"]]
        });
        ws_send(&mut conn, 0x1, request.to_string().as_bytes()).await;
        conn
    })
    .await;
    change_password(STREAM_KEY, password, other).await;
    std::mem::swap(&mut password, &mut other);
    let mut conn = parked.finish().await;
    expect_closed(
        Stream::WebSocket,
        &mut conn,
        "revocation parked before dispatch",
    )
    .await;

    // Revocation parked before a push flush, and before EventSource output.
    for (stream, set) in [
        (
            Stream::WebSocket,
            test_hooks::set_stream_flush_pause as fn(_),
        ),
        (Stream::EventSource, test_hooks::set_stream_emit_pause),
    ] {
        let mut conn = admit(stream, basic(STREAM_KEY, password), "10.0.71.1", "parked").await;
        let parked = HookParked::start(id, set, touch_as(password, "parked")).await;
        change_password(STREAM_KEY, password, other).await;
        std::mem::swap(&mut password, &mut other);
        assert_eq!(parked.finish().await, 200);
        expect_closed(stream, &mut conn, "revocation parked before output").await;
    }

    // App passwords: a revoked publication whose credential ID is reissued
    // ends the stream; the live publication is admitted, the revoked one
    // refused.
    for stream in [Stream::WebSocket, Stream::EventSource] {
        let first = za_app_password(STREAM_KEY, password, "stream, first").await;
        assert_eq!(warm(&basic(STREAM_KEY, &first), "10.0.71.1").await, 200);
        let mut conn = admit(stream, basic(STREAM_KEY, &first), "10.0.71.1", "app").await;
        revoke_app_password(STREAM_KEY, password, credential_id(&first)).await;
        let replacement = za_app_password(STREAM_KEY, password, "stream, replacement").await;
        assert_eq!(credential_id(&replacement), credential_id(&first));
        let label = format!("{stream:?} reused app password ID");
        check(
            !notified(stream, &mut conn, touch_as(password, "reused"), &label).await,
            format!("{label}: still notified"),
        );
        let (status, _) = open(stream, basic(STREAM_KEY, &first), "10.0.71.5").await;
        check(
            refused(&status),
            format!("{stream:?}: the revoked publication admitted: {status:?}"),
        );
        let (status, _) = open(stream, basic(STREAM_KEY, &replacement), "10.0.71.1").await;
        check(
            admitted(stream, &status),
            format!("{stream:?}: the live publication refused: {status:?}"),
        );
        revoke_app_password(STREAM_KEY, password, credential_id(&replacement)).await;
    }

    // Streams stay keyless.
    forget(test, id);
    assert_eq!(
        live_keys(id),
        0,
        "a stream of the account holds session keys"
    );
}

/// WebSocket and EventSource streams of a keyless fork bearer: a grant's
/// revocation and the signed expiry end them.
async fn bearer_streams(test: &mut TestServer) {
    println!("  bearer_streams");
    let account = key_account(test, STREAM_BEARER).await;
    let account_id = account.id_string().to_string();
    let touch_now = |name: &str| {
        touch(
            basic(STREAM_BEARER, STRONG),
            account_id.clone(),
            name.to_string(),
        )
    };

    for stream in [Stream::WebSocket, Stream::EventSource] {
        let (grant, token) = za_grant_token(&test.server, STREAM_BEARER, OAuthScopes::ALL).await;
        let mut conn = admit(stream, format!("Bearer {token}"), "10.0.71.1", "bearer").await;
        let label = format!("{stream:?} bearer");
        check(
            notified(stream, &mut conn, touch_now("bearer-1"), &label).await,
            format!("{label}: a current bearer stream is notified"),
        );
        za_revoke_grant(&test.server, grant).await;
        let label = format!("{stream:?} revoked bearer");
        check(
            !notified(stream, &mut conn, touch_now("bearer-2"), &label).await,
            format!("{label}: still notified"),
        );
        let (status, _) = open(stream, format!("Bearer {token}"), "10.0.71.6").await;
        check(
            refused(&status),
            format!("{stream:?}: a revoked grant admitted: {status:?}"),
        );
    }

    // Tokens whose signed expiry passes while their streams are open.
    let server = test.server.inner.build_server();
    let mut core = (*server.core).clone();
    core.oauth.oauth_expiry_token = SHORT_TOKEN_SECS;
    let minting = common::Server {
        inner: server.inner.clone(),
        core: Arc::new(core),
    };
    let mut open_streams = Vec::new();
    let mut grants = Vec::new();
    for stream in [Stream::WebSocket, Stream::EventSource] {
        let (grant, token) = za_grant_token(&minting, STREAM_BEARER, OAuthScopes::ALL).await;
        grants.push(grant);
        open_streams.push((
            stream,
            admit(stream, format!("Bearer {token}"), "10.0.71.1", "short").await,
        ));
    }
    tokio::time::sleep(Duration::from_secs(SHORT_TOKEN_SECS + 2)).await;
    for (stream, mut conn) in open_streams {
        let label = format!("{stream:?} expired bearer");
        check(
            !notified(stream, &mut conn, touch_now("expired"), &label).await,
            format!("{label}: still notified"),
        );
    }
    for grant in grants {
        if test.server.oauth_grant(grant).await.unwrap().is_some() {
            za_revoke_grant(&test.server, grant).await;
        }
    }
}

async fn imap_login(user: &str, secret: &str) -> Conn {
    let mut conn = Conn::open(IMAP_PORT).await;
    conn.until(&["* OK"]).await;
    let response = STANDARD.encode(format!("\0{user}\0{secret}"));
    conn.exchange(&format!("a1 AUTHENTICATE PLAIN {response}\r\n"), "a1 OK")
        .await;
    conn
}

/// The IDLE command, selected on INBOX, up to its continuation.
async fn idle_on(conn: &mut Conn) {
    conn.exchange("a2 SELECT INBOX\r\n", "a2 OK").await;
    conn.send("a3 IDLE\r\n").await;
    conn.until(&["+ "]).await;
}

/// The lines an IDLE session writes until its connection ends: a refusal
/// is a BYE, then the end, and never the IDLE's completion or an update.
async fn idle_refused(conn: &mut Conn, what: &str) {
    let mut lines = Vec::new();
    while let Ok(Some(line)) = tokio::time::timeout(Duration::from_secs(5), conn.line()).await {
        lines.push(line);
    }
    check(
        lines
            .first()
            .is_some_and(|line| line.starts_with("* BYE Account access changed"))
            && !lines.iter().any(|line| {
                line.starts_with("a3 OK") || line.contains("EXISTS") || line.contains("FETCH")
            }),
        format!("{what}: the IDLE session wrote {lines:?}"),
    );
}

/// IDLE: a revocation before DONE refuses the completion; a revocation
/// before a wake refuses the update; both close and drop the keys.
async fn idle(test: &mut TestServer) {
    println!("  idle");
    let account = key_account(test, IDLE_KEY).await;
    let id = account.id().document_id();

    // DONE after the primary password changed.
    let mut conn = imap_login(IDLE_KEY, STRONG).await;
    idle_on(&mut conn).await;
    change_password(IDLE_KEY, STRONG, NEW).await;
    conn.send("DONE\r\n").await;
    idle_refused(&mut conn, "DONE after a password change").await;
    drop(conn);
    assert_keys_dropped(test, id, "DONE after a password change").await;

    // A wake after the app password's publication was revoked: a message
    // appended by another session of the account.
    let app = za_app_password(IDLE_KEY, NEW, "idle").await;
    let mut conn = imap_login(IDLE_KEY, &app).await;
    idle_on(&mut conn).await;
    revoke_app_password(IDLE_KEY, NEW, credential_id(&app)).await;
    let mut writer = imap_login(IDLE_KEY, NEW).await;
    let message = "From: a@example.com\r\nSubject: idle\r\n\r\nwake\r\n";
    writer
        .exchange(
            &format!("w1 APPEND INBOX {{{}+}}\r\n{message}\r\n", message.len()),
            "w1 OK",
        )
        .await;
    idle_refused(&mut conn, "a wake after a revoked publication").await;
    drop(conn);
    writer.exchange("w2 LOGOUT\r\n", "* BYE").await;
    drop(writer);
    assert_keys_dropped(test, id, "a wake after a revoked publication").await;

    // Task 5 fix wave, review R8: a change buffered across a credential
    // change. DONE's renewal is parked before its vault read (the account
    // invalidated, so DONE renews); a message is delivered meanwhile, which
    // IDLE, busy with DONE, never wakes for; the password changes; released,
    // DONE is refused: a BYE, no update and no completion.
    let mut conn = imap_login(IDLE_KEY, NEW).await;
    idle_on(&mut conn).await;
    invalidate(test, id);
    let parked = HookParked::start(id, test_hooks::set_renewal_check_pause, async move {
        conn.send("DONE\r\n").await;
        conn
    })
    .await;
    deliver(
        test,
        "sender@example.org",
        IDLE_KEY,
        &message_with("idle buffered", "buffered before DONE"),
    )
    .await;
    change_password(IDLE_KEY, NEW, NEW2).await;
    let mut conn = parked.finish().await;
    idle_refused(
        &mut conn,
        "DONE after a buffered change and a password change",
    )
    .await;
    drop(conn);
    assert_keys_dropped(test, id, "DONE after a buffered change").await;

    // The same change waking IDLE: the wake's renewal is parked before its
    // vault read, holding the delivered message's notification; the
    // password changes and DONE is sent; released, the wake is refused
    // before it writes the change.
    let mut conn = imap_login(IDLE_KEY, NEW2).await;
    idle_on(&mut conn).await;
    invalidate(test, id);
    let message = message_with("idle wake", "buffered at the wake");
    let parked = HookParked::start(id, test_hooks::set_renewal_check_pause, async move {
        SmtpConnection::connect()
            .await
            .ingest("sender@example.org", &[IDLE_KEY], &message)
            .await;
    })
    .await;
    change_password(IDLE_KEY, NEW2, NEW3).await;
    conn.send("DONE\r\n").await;
    parked.finish().await;
    idle_refused(
        &mut conn,
        "a wake holding a change across a password change",
    )
    .await;
    drop(conn);
    assert_keys_dropped(test, id, "a wake holding a buffered change").await;

    // Task 5 fix wave 2, F7 (review R3): DONE keeps its checked renewal as
    // the session's token, so the next command takes upstream's fast path
    // and never reaches the renewal check (its pause stays unclaimed).
    let mut conn = imap_login(IDLE_KEY, NEW3).await;
    idle_on(&mut conn).await;
    invalidate(test, id);
    conn.send("DONE\r\n").await;
    conn.until(&["a3 OK"]).await;
    let pause = Arc::new(test_hooks::Pause::new(id));
    test_hooks::set_renewal_check_pause(Some(pause.clone()));
    conn.send("a4 NOOP\r\n").await;
    let renewed = tokio::select! {
        _ = pause.arrived.notified() => true,
        line = conn.until(&["a4 "]) => {
            check(
                line.starts_with("a4 OK"),
                format!("the command after DONE answered {line:?}"),
            );
            false
        }
    };
    test_hooks::set_renewal_check_pause(None);
    if renewed {
        pause.release.notify_one();
        conn.until(&["a4 "]).await;
    }
    check(
        !renewed,
        "the command after DONE renewed again: DONE's checked renewal was not kept",
    );
    conn.exchange("a5 LOGOUT\r\n", "* BYE").await;
    drop(conn);
    assert_keys_dropped(test, id, "a logout after DONE").await;
}

/// Task 5 fix wave, review R10: a transient vault error at a stream's
/// renewal (its account token's load, the inner evicted by an invalidation)
/// ends a WebSocket at its next request and an EventSource at its next
/// wake, fail closed.
async fn stream_vault_errors(test: &mut TestServer) {
    println!("  stream_vault_errors");
    let account = key_account(test, STREAM_VAULT).await;
    let id = account.id().document_id();
    let account_id = account.id_string().to_string();
    let ip = "10.0.71.7";

    let mut conn = admit(
        Stream::WebSocket,
        basic(STREAM_VAULT, STRONG),
        ip,
        "vault error",
    )
    .await;
    check(
        ws_served(&mut conn, "WebSocket before the vault error").await,
        "a WebSocket refused before the vault error",
    );
    invalidate(test, id);
    let fault = VaultReadFailOnce::new(id);
    check(
        !ws_served(&mut conn, "WebSocket request at a vault error").await,
        "a WebSocket request served across a vault error",
    );
    check(
        !fault.is_armed(),
        "the WebSocket's renewal read no vault record",
    );
    drop(fault);
    drop(conn);

    let mut conn = admit(
        Stream::EventSource,
        basic(STREAM_VAULT, STRONG),
        ip,
        "vault error",
    )
    .await;
    let parked = HookParked::start(
        id,
        test_hooks::set_stream_emit_pause,
        touch(
            basic(STREAM_VAULT, STRONG),
            account_id,
            "vault-error".into(),
        ),
    )
    .await;
    invalidate(test, id);
    let fault = VaultReadFailOnce::new(id);
    assert_eq!(parked.finish().await, 200);
    expect_closed(
        Stream::EventSource,
        &mut conn,
        "an EventSource wake at a vault error",
    )
    .await;
    check(
        !fault.is_armed(),
        "the EventSource's renewal read no vault record",
    );
}

async fn assert_keys_dropped(test: &TestServer, account_id: u32, what: &str) {
    for _ in 0..100 {
        let caches = &test.server.inner.cache;
        caches.za_keys.remove_account(account_id);
        caches.grant_revocations.clear(&caches.http_auth);
        if live_keys(account_id) == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    check(
        false,
        format!("{what}: {} session keys still live", live_keys(account_id)),
    );
}

/// An IMAP session past `COMPRESS DEFLATE`.
struct Deflated {
    stream: tokio_rustls::client::TlsStream<tokio::net::TcpStream>,
    tx: Compress,
    rx: Decompress,
    pending: Vec<u8>,
}

impl Deflated {
    async fn start(mut conn: Conn) -> Self {
        conn.exchange("z1 COMPRESS DEFLATE\r\n", "z1 OK").await;
        let reader = conn.into_inner();
        assert!(reader.buffer().is_empty(), "input after COMPRESS's answer");
        Deflated {
            stream: reader.into_inner(),
            tx: Compress::new(Compression::default(), false),
            rx: Decompress::new(false),
            pending: Vec::new(),
        }
    }

    async fn send(&mut self, data: &str) {
        let mut out = Vec::with_capacity(data.len() * 2 + 128);
        self.tx
            .compress_vec(data.as_bytes(), &mut out, FlushCompress::Sync)
            .unwrap();
        self.stream.write_all(&out).await.unwrap();
        self.stream.flush().await.unwrap();
    }

    async fn until(&mut self, prefix: &str) -> String {
        loop {
            while let Some(end) = self.pending.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = self.pending.drain(..=end).collect();
                let line = String::from_utf8_lossy(&line).into_owned();
                if line.starts_with(prefix) {
                    return line;
                }
            }
            let mut input = vec![0u8; 8192];
            let read = tokio::time::timeout(Duration::from_secs(10), self.stream.read(&mut input))
                .await
                .unwrap_or_else(|_| panic!("timed out waiting for {prefix:?}"))
                .unwrap();
            assert!(read > 0, "connection closed waiting for {prefix:?}");
            let mut consumed = 0;
            while consumed < read {
                let before = self.rx.total_in();
                let mut out = Vec::with_capacity(65536);
                self.rx
                    .decompress_vec(&input[consumed..read], &mut out, FlushDecompress::Sync)
                    .unwrap();
                consumed += (self.rx.total_in() - before) as usize;
                self.pending.extend_from_slice(&out);
            }
        }
    }
}

const IMAP_TRACES: [EventType; 3] = [
    EventType::Imap(ImapEvent::RawInput),
    EventType::Imap(ImapEvent::Error),
    EventType::Imap(ImapEvent::RawOutput),
];
const POP3_TRACES: [EventType; 2] = [
    EventType::Pop3(Pop3Event::RawInput),
    EventType::Pop3(Pop3Event::Error),
];
const SIEVE_TRACES: [EventType; 2] = [
    EventType::ManageSieve(ManageSieveEvent::RawInput),
    EventType::ManageSieve(ManageSieveEvent::Error),
];
/// ManageSieve traces its parser's errors as IMAP events.
const SIEVE_DIAGNOSTICS: [EventType; 3] = [
    EventType::ManageSieve(ManageSieveEvent::RawInput),
    EventType::ManageSieve(ManageSieveEvent::Error),
    EventType::Imap(ImapEvent::Error),
];
const SMTP_TRACES: [EventType; 1] = [EventType::Smtp(SmtpEvent::RawInput)];

/// R48: authenticated raw reads are traced while the session's token is
/// current, and redacted whole while it is stale.
async fn traces(test: &mut TestServer) {
    println!("  traces");
    let admin = test.account(MASTER).clone();
    let plain = admin
        .create_user_account(
            TRACE_PLAIN,
            PLAIN_SECRET,
            "Upgrade trace plain",
            &[],
            permissions(),
        )
        .await;
    let plain_id = plain.id().document_id();
    let mut zero = admin
        .create_passwordless_user_account(
            TRACE_ZERO,
            STRONG,
            "Upgrade trace zero",
            &[],
            permissions(),
        )
        .await;
    let zero_master = format!("{TRACE_ZERO}%{MASTER}");

    let mut types = Vec::new();
    types.extend(IMAP_TRACES);
    types.extend(POP3_TRACES);
    types.extend(SIEVE_TRACES);
    types.extend(SMTP_TRACES);
    let traced = Traced::start(&types);
    // (canary, the event types it must reach, or must not reach)
    let mut visible: Vec<(&str, &[EventType])> = Vec::new();
    let mut hidden: Vec<(&str, &[EventType])> = Vec::new();

    // IMAP, an ordinary account: fresh reads traced; after an unrelated
    // eviction the first read (fragmented, pipelined, a parser diagnostic
    // and the read after it) is redacted until a command renews the token.
    let mut imap = imap_login(TRACE_PLAIN, PLAIN_SECRET).await;
    imap.exchange("r48ctla NOOP\r\n", "r48ctla OK").await;
    imap.exchange("r48dgctl R48DIAGCTL\r\n", "r48dgctl BAD")
        .await;
    visible.push(("r48ctla", &IMAP_TRACES[..1]));
    visible.push(("r48dgctl", &IMAP_TRACES[1..2]));
    invalidate(test, plain_id);
    imap.send("r48fraga STATUS \"r48fragb").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    imap.send("r48fragc\" (MESSAGES)\r\n").await;
    imap.until(&["r48fraga "]).await;
    hidden.push(("r48fraga", &IMAP_TRACES[..1]));
    hidden.push(("r48fragc", &IMAP_TRACES[..1]));
    imap.exchange("r48ctlb NOOP\r\n", "r48ctlb OK").await;
    visible.push(("r48ctlb", &IMAP_TRACES[..1]));
    invalidate(test, plain_id);
    imap.send("r48pipea NOOP\r\nr48pipeb NOOP\r\n").await;
    imap.until(&["r48pipeb OK"]).await;
    hidden.push(("r48pipea", &IMAP_TRACES[..1]));
    hidden.push(("r48pipeb", &IMAP_TRACES[..1]));
    invalidate(test, plain_id);
    imap.exchange("r48sd R48STALECMD\r\n", "r48sd BAD").await;
    hidden.push(("r48sd", &IMAP_TRACES));
    hidden.push(("R48STALECMD", &IMAP_TRACES));
    imap.exchange("r48after NOOP\r\n", "r48after OK").await;
    hidden.push(("r48after", &IMAP_TRACES[..1]));
    imap.exchange("r48ctlc NOOP\r\n", "r48ctlc OK").await;
    visible.push(("r48ctlc", &IMAP_TRACES[..1]));
    imap.exchange("a9 LOGOUT\r\n", "a9 OK").await;

    // IMAP past COMPRESS DEFLATE.
    let shared = &test.server.inner.shared_core;
    let saved = shared.load_full();
    let mut core = (*saved).clone();
    core.imap.compression_level = Some(6);
    shared.store(Arc::new(core));
    let conn = imap_login(TRACE_PLAIN, PLAIN_SECRET).await;
    shared.store(saved);
    let mut deflated = Deflated::start(conn).await;
    deflated.send("r48zctl NOOP\r\n").await;
    deflated.until("r48zctl OK").await;
    visible.push(("r48zctl", &IMAP_TRACES[..1]));
    invalidate(test, plain_id);
    deflated.send("r48zstale NOOP\r\n").await;
    deflated.until("r48zstale OK").await;
    hidden.push(("r48zstale", &IMAP_TRACES[..1]));
    drop(deflated);

    // POP3: a parse error's read, and its diagnostic, while stale.
    let mut pop3 = Conn::open(POP3_PORT).await;
    pop3.until(&["+OK"]).await;
    let response = STANDARD.encode(format!("\0{TRACE_PLAIN}\0{PLAIN_SECRET}"));
    pop3.exchange(&format!("AUTH PLAIN {response}\r\n"), "+OK")
        .await;
    pop3.exchange("r48popctl\r\n", "-ERR").await;
    visible.push(("r48popctl", &POP3_TRACES[..1]));
    invalidate(test, plain_id);
    pop3.exchange("r48popstale\r\n", "-ERR").await;
    hidden.push(("r48popstale", &POP3_TRACES));
    pop3.exchange("STAT\r\n", "+OK").await;
    pop3.exchange("r48popctl2\r\n", "-ERR").await;
    visible.push(("r48popctl2", &POP3_TRACES[..1]));
    pop3.exchange("QUIT\r\n", "+OK").await;

    // ManageSieve: a stale command, a stale diagnostic and the read after
    // it, then a renewed read.
    let mut sieve = Conn::open(SIEVE_PORT).await;
    sieve.until(&["OK"]).await;
    sieve
        .exchange(&format!("AUTHENTICATE \"PLAIN\" \"{response}\"\r\n"), "OK")
        .await;
    sieve
        .exchange("HAVESPACE \"r48sievectl\" 10\r\n", "OK")
        .await;
    visible.push(("r48sievectl", &SIEVE_TRACES[..1]));
    invalidate(test, plain_id);
    sieve
        .exchange("HAVESPACE \"r48sievestale\" 10\r\n", "OK")
        .await;
    hidden.push(("r48sievestale", &SIEVE_TRACES[..1]));
    invalidate(test, plain_id);
    sieve.exchange("R48SIEVEDG\r\n", "NO").await;
    hidden.push(("R48SIEVEDG", &SIEVE_DIAGNOSTICS));
    sieve
        .exchange("HAVESPACE \"r48sieveafter\" 10\r\n", "OK")
        .await;
    hidden.push(("r48sieveafter", &SIEVE_TRACES[..1]));
    sieve
        .exchange("HAVESPACE \"r48sievectl2\" 10\r\n", "OK")
        .await;
    visible.push(("r48sievectl2", &SIEVE_TRACES[..1]));
    sieve.exchange("LOGOUT\r\n", "OK").await;

    // SMTP submission.
    let mut smtp = Conn::open_smtp(SUBMISSION_PORT).await;
    smtp.send("EHLO upgrade-trace.test\r\n").await;
    smtp.until(&["250 "]).await;
    smtp.exchange(&format!("AUTH PLAIN {response}\r\n"), "235")
        .await;
    smtp.exchange("NOOP r48smtpctl\r\n", "250").await;
    visible.push(("r48smtpctl", &SMTP_TRACES));
    invalidate(test, plain_id);
    smtp.exchange("NOOP r48smtpstale\r\n", "250").await;
    hidden.push(("r48smtpstale", &SMTP_TRACES));
    smtp.exchange(&format!("MAIL FROM:<{TRACE_PLAIN}>\r\n"), "250")
        .await;
    smtp.exchange("RSET\r\n", "250").await;
    smtp.exchange("NOOP r48smtpctl2\r\n", "250").await;
    visible.push(("r48smtpctl2", &SMTP_TRACES));
    smtp.exchange("QUIT\r\n", "221").await;

    // Master-user sessions of an account without credentials, opened while
    // it is ordinary: traced; its setup makes their next read redacted,
    // and renewal then ends them.
    let master = STANDARD.encode(format!("\0{zero_master}\0{MASTER_SECRET}"));
    let mut imap = Conn::open(IMAP_PORT).await;
    imap.until(&["* OK"]).await;
    imap.exchange(&format!("a1 AUTHENTICATE PLAIN {master}\r\n"), "a1 OK")
        .await;
    imap.exchange("r48zeroctl NOOP\r\n", "r48zeroctl OK").await;
    visible.push(("r48zeroctl", &IMAP_TRACES[..1]));
    let mut pop3 = Conn::open(POP3_PORT).await;
    pop3.until(&["+OK"]).await;
    pop3.exchange(&format!("AUTH PLAIN {master}\r\n"), "+OK")
        .await;
    let mut sieve = Conn::open(SIEVE_PORT).await;
    sieve.until(&["OK"]).await;
    sieve
        .exchange(&format!("AUTHENTICATE \"PLAIN\" \"{master}\"\r\n"), "OK")
        .await;
    let mut smtp = Conn::open_smtp(SUBMISSION_PORT).await;
    smtp.send("EHLO upgrade-trace.test\r\n").await;
    smtp.until(&["250 "]).await;
    smtp.exchange(&format!("AUTH PLAIN {master}\r\n"), "235")
        .await;

    let token = za_setup_token(&admin, TRACE_ZERO).await;
    zero.recovery_key = Some(za_setup(TRACE_ZERO, &token, STRONG).await);
    test.insert_account(zero.clone());

    imap.send("r48zeroimap NOOP\r\n").await;
    let line = imap.line().await;
    check(
        line.as_deref()
            .is_some_and(|line| line.starts_with("* BYE Account access changed")),
        format!("the pre-setup IMAP session answered {line:?}"),
    );
    hidden.push(("r48zeroimap", &IMAP_TRACES[..1]));
    pop3.exchange("r48zeropop\r\n", "-ERR").await;
    pop3.send("STAT\r\n").await;
    check(
        !pop3
            .line()
            .await
            .is_some_and(|line| line.starts_with("+OK")),
        "the pre-setup POP3 session served STAT",
    );
    hidden.push(("r48zeropop", &POP3_TRACES));
    sieve.send("HAVESPACE \"r48zerosieve\" 10\r\n").await;
    check(
        !sieve
            .line()
            .await
            .is_some_and(|line| line.starts_with("OK")),
        "the pre-setup ManageSieve session served HAVESPACE",
    );
    hidden.push(("r48zerosieve", &SIEVE_TRACES[..1]));
    smtp.exchange("NOOP r48zerosmtp\r\n", "250").await;
    smtp.send(&format!("MAIL FROM:<{TRACE_ZERO}>\r\n")).await;
    check(
        smtp.line()
            .await
            .is_some_and(|line| line.starts_with("421")),
        "the pre-setup SMTP session was not closed",
    );
    hidden.push(("r48zerosmtp", &SMTP_TRACES));
    drop((imap, pop3, sieve, smtp));

    let captured = traced.finish().await;
    let reaches = |canary: &str, types: &[EventType]| {
        captured
            .iter()
            .any(|event| types.contains(&event.typ) && event.text.contains(canary))
    };
    for (canary, types) in visible {
        check(
            reaches(canary, types),
            format!("the current read {canary:?} was not traced"),
        );
    }
    for (canary, types) in hidden {
        check(
            !reaches(canary, types),
            format!("the stale read {canary:?} was traced"),
        );
    }

    admin.destroy_account(plain).await;
}
