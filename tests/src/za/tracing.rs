/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! Spec section 10, "Traces": nothing a key account sends or receives over
//! DAV or JMAP, and no credential header from any request, reaches the HTTP
//! body traces.

use super::{
    STRONG,
    fanout::{START_A, attendee_statuses, invite},
    imip::is_request_for,
    uid_lease,
};
use crate::utils::{
    http::HttpRequest,
    server::TestServer,
    smtp_sink::sink,
    webdav::DummyWebDavClient,
    za::{AcceptAnyCert, Conn, HookParked, SERVER_URL, wait_for_queue},
};
use ::registry::{
    schema::{
        prelude::ObjectType,
        structs::{
            Account as RegistryAccount, CertificateManagement, DkimManagement, DnsManagement,
            Domain, Expression, ExpressionMatch, SubAddressing, SubAddressingCustom, UserAccount,
        },
    },
    types::{list::List, map::Map},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use common::za::{imip::ZA_IMIP_UNROUTED, test_hooks};
use hyper::{Method, StatusCode};
use serde_json::json;
use std::{collections::HashSet, sync::Arc};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio_rustls::{
    TlsConnector,
    rustls::{self, pki_types::ServerName},
};
use trc::{
    AuthEvent, CacheEvent, CalendarEvent, Collector, EvalEvent, EventType, HttpEvent, JmapEvent,
    Key,
    ipc::subscriber::{EventBatch, Interests, SubscriberBuilder},
};

/// The implicit-TLS IMAP listener.
const IMAP_TLS_PORT: u16 = 9992;
const KEY_CANARY: &str = "trace-canary-key-9f3c";
const PLAIN_CANARY: &str = "trace-canary-plain-7a1d";
const KEY_JMAP_CANARY: &str = "trace-canary-jmap-key-3b7e";
const PLAIN_JMAP_CANARY: &str = "trace-canary-jmap-plain-5c21";
const KEY_BAD_CANARY: &str = "trace-canary-jmap-key-bad-8d2f";
const PLAIN_BAD_CANARY: &str = "trace-canary-jmap-plain-bad-1e6a";
const KEY_UPLOAD_CANARY: &str = "trace-canary-upload-key-4a90";
const PLAIN_UPLOAD_CANARY: &str = "trace-canary-upload-plain-c2d7";
const KEY_WS_CANARY: &str = "trace-canary-ws-key-6f1b";
const PLAIN_WS_CANARY: &str = "trace-canary-ws-plain-2d8c";
const KEY_ARGS_CANARY: &str = "trace-canary-args-key-7e4d";
const PLAIN_ARGS_CANARY: &str = "trace-canary-args-plain-9b02";
const KEY_WS_ARGS_CANARY: &str = "trace-canary-ws-args-key-5a6c";
const PLAIN_WS_ARGS_CANARY: &str = "trace-canary-ws-args-plain-0d13";
const KEY_METHOD_CANARY: &str = "trace-canary-method-key-2c8e";
const PLAIN_METHOD_CANARY: &str = "trace-canary-method-plain-6f41";
const KEY_REF_CANARY: &str = "trace-canary-ref-key-4d07";
const PLAIN_REF_CANARY: &str = "trace-canary-ref-plain-8a35";
const OPTIONS_WRONG_SECRET: &str = "trace-canary-options-wrong-3e9a";
/// A login name no account has and no other module fails with: the probe
/// must not push a real account toward a fail2ban ban, which would turn the
/// reported event into `security.authentication-ban`.
const OPTIONS_PROBE_USER: &str = "options-probe@example.com";
/// Invitations spec 10: attendees of a key account's invitation, whose
/// fan-out lookups must not trace them. The local one names no account, so
/// it is looked up and not attempted; the external one's domain is looked
/// up. `LOOKUP_DOMAIN_CANARY` is the external domain's distinctive label.
const LOOKUP_LOCAL_CANARY: &str = "tracing-local-canary";
const LOOKUP_LOCAL_ATTENDEE: &str = "tracing-local-canary@example.com";
const LOOKUP_DOMAIN_CANARY: &str = "tracing-canary";
const LOOKUP_EXT_ATTENDEE: &str = "tracing-ext-canary@tracing-canary.remote.test";
/// A login name no account has: upstream's login looks its local part up
/// through the same cache, the positive control of the lookup traces.
const LOOKUP_AUTH_CANARY: &str = "tracing-auth-canary";
const LOOKUP_AUTH_USER: &str = "tracing-auth-canary@example.com";
/// A domain with a custom sub-addressing rule (`a.b` resolves to `a`):
/// the fan-out evaluates it on the attendee's local part, and the
/// evaluation's result must not be traced either. The positive control
/// resolves through the domain's alias, so no control event names
/// `SUBADDR_DOMAIN_CANARY`.
const SUBADDR_DOMAIN: &str = "subaddr-canary.test";
const SUBADDR_DOMAIN_ALIAS: &str = "subaddr-alias.test";
const SUBADDR_DOMAIN_CANARY: &str = "subaddr-canary";
const SUBADDR_CANARY: &str = "tracing-sub-canary";
const SUBADDR_ATTENDEE: &str = "tracing-sub-canary.topic@subaddr-canary.test";
const SUBADDR_AUTH_CANARY: &str = "tracing-sub-auth-canary";
const SUBADDR_AUTH_ADDRESS: &str = "tracing-sub-auth-canary.topic@subaddr-alias.test";
/// An account of the sub-addressing domain: only the rule turns
/// `SUBADDR_USER_ADDRESS` into it, so finding it proves the quiet path ran
/// the rule.
const SUBADDR_USER: &str = "tracing-sub-user";
const SUBADDR_USER_ADDRESS: &str = "tracing-sub-user.topic@subaddr-canary.test";
const SUBSCRIBER_ID: &str = "za-trace-test";
const CONTENT_TYPE: (&str, &str) = ("content-type", "text/calendar; charset=utf-8");

fn event(uid: &str, summary: &str) -> String {
    format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//za//EN\r\nBEGIN:VEVENT\r\nUID:{uid}\r\nDTSTAMP:20240101T000000Z\r\nDTSTART:20990102T090000Z\r\nDTEND:20990102T100000Z\r\nSUMMARY:{summary}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
    )
}

fn past_event(uid: &str, summary: &str) -> String {
    format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//za//EN\r\nBEGIN:VEVENT\r\nUID:{uid}\r\nDTSTAMP:20000101T000000Z\r\nDTSTART:20000102T090000Z\r\nDTEND:20000102T100000Z\r\nSUMMARY:{summary}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
    )
}

/// PUT a past event, then PUT it again with a changed SUMMARY: the first
/// takes the create path of the DAV PUT handler, the second the update path.
async fn put_past_twice(client: &DummyWebDavClient, collection: &str) {
    let path = format!("{collection}past.ics");
    client
        .request_with_headers(
            "PUT",
            &path,
            [CONTENT_TYPE],
            past_event("trace-past", "first"),
        )
        .await
        .with_status(StatusCode::CREATED);
    client
        .request_with_headers(
            "PUT",
            &path,
            [CONTENT_TYPE],
            past_event("trace-past", "second"),
        )
        .await
        .with_status(StatusCode::NO_CONTENT);
}

/// calendar-query returning `calendar-data` for every event whose SUMMARY
/// matches `summary`.
fn query(summary: &str) -> String {
    format!(
        "<?xml version=\"1.0\"?><A:calendar-query xmlns:D=\"DAV:\" xmlns:A=\"urn:ietf:params:xml:ns:caldav\"><D:prop><A:calendar-data/></D:prop><A:filter><A:comp-filter name=\"VCALENDAR\"><A:comp-filter name=\"VEVENT\"><A:prop-filter name=\"SUMMARY\"><A:text-match>{summary}</A:text-match></A:prop-filter></A:comp-filter></A:comp-filter></A:filter></A:calendar-query>"
    )
}

/// Every string anywhere in an event's values, flattened.
fn strings(value: &trc::Value, out: &mut Vec<String>) {
    match value {
        trc::Value::String(s) => out.push(s.to_string()),
        trc::Value::Array(items) => items.iter().for_each(|v| strings(v, out)),
        trc::Value::Event(err) => err.keys().iter().for_each(|(_, v)| strings(v, out)),
        _ => {}
    }
}

/// Where a captured event was emitted relative to the key organizer's
/// scheduling writes (iMIP spec 8.5): while the write was parked before its
/// commit, after its commit (its submissions and their delivery), or
/// elsewhere in the module.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Window {
    Other,
    PreCommit,
    PostCommit,
}

/// One captured event: its type, its window, its span id, its `Reason`, and
/// every string it carries.
struct Captured {
    typ: EventType,
    window: Window,
    span: Option<u64>,
    reason: Option<String>,
    values: String,
}

/// The SMTP session's and the queue's events: transit metadata (iMIP spec
/// section 7).
fn is_transit(typ: EventType) -> bool {
    matches!(
        typ,
        EventType::Smtp(_) | EventType::Delivery(_) | EventType::Queue(_)
    )
}

/// Moves every event the subscriber holds into `into`, tagged `window`.
fn capture(rx: &mut mpsc::Receiver<EventBatch>, window: Window, into: &mut Vec<Captured>) {
    while let Ok(batch) = rx.try_recv() {
        for event in batch {
            let mut values = Vec::new();
            let (mut span, mut reason) = (None, None);
            for (key, value) in event.keys.iter() {
                strings(value, &mut values);
                match (key, value) {
                    (Key::SpanId, trc::Value::UInt(id)) => span = Some(*id),
                    (Key::Reason, trc::Value::String(text)) => reason = Some(text.to_string()),
                    _ => {}
                }
            }
            into.push(Captured {
                typ: event.inner.typ,
                window,
                span,
                reason,
                values: values.join("\n"),
            });
        }
    }
}

/// PUT one event into `collection`, then read it back with a REPORT whose
/// response carries the event's plaintext.
async fn put_and_report(client: &DummyWebDavClient, collection: &str, uid: &str, canary: &str) {
    client
        .request_with_headers(
            "PUT",
            &format!("{collection}{uid}.ics"),
            [CONTENT_TYPE],
            event(uid, canary),
        )
        .await
        .with_status(StatusCode::CREATED);
    // An ordinary account's text match reads 1.0's Calendar search index,
    // which the index queue writes after the PUT: retried until it is
    // written (bounded). A key account's is matched in memory.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let body = client
            .request_with_headers("REPORT", collection, [("depth", "1")], query(canary))
            .await
            .with_status(StatusCode::MULTI_STATUS)
            .body
            .unwrap();
        if body.contains(canary) {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "{body}");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

/// POST a `Core/echo` call carrying `canary` to `/jmap`; the echoed
/// response carries it back.
async fn jmap_echo(user: &str, secret: &str, canary: &str) {
    let response = reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .build()
        .unwrap()
        .post(format!("{SERVER_URL}/jmap"))
        .basic_auth(user, Some(secret))
        .json(&json!({
            "using": ["urn:ietf:params:jmap:core"],
            "methodCalls": [["Core/echo", {"canary": canary}, "c0"]],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.unwrap();
    assert!(body.contains(canary), "{body}");
}

fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .build()
        .unwrap()
}

/// Ruling 135 (M14, mutations a070 and a072): no credential-bearing input
/// of a request that fails before or during authentication reaches any
/// event, for every account (the account is unknown there). Ruling 28's
/// Basic decode and unsupported-mechanism errors carry no part of the
/// Authorization value, a malformed one or one of an unknown mechanism; and
/// an OAuth token request's form (`/auth/token`), with a code, a client
/// secret or a device code, is read untraced (issue #20). Each request comes
/// from its own forwarded address, so its failure is charged to no other
/// client. The Basic decode's error event is the control: the subscriber
/// sees the refusals.
async fn credential_inputs_are_not_traced() {
    println!("credential_inputs_are_not_traced");
    const BASIC_CANARY: &str = "trace-canary-basic-4f7a";
    const NO_COLON_CANARY: &str = "trace-canary-nocolon-8b21";
    const MECHANISM_CANARY: &str = "trace-canary-mechanism-3c5e";
    const CODE_CANARY: &str = "trace-canary-code-6a0d";
    const SECRET_CANARY: &str = "trace-canary-secret-1f9b";
    const DEVICE_CANARY: &str = "trace-canary-device-7e42";
    let traced = super::mail::Traced::start(EventType::variants());
    let mut answers = Vec::new();
    for (n, authorization) in [
        format!("Basic !{BASIC_CANARY}!"),
        format!("Basic {}", STANDARD.encode(NO_COLON_CANARY)),
        format!("Negotiate {MECHANISM_CANARY}"),
    ]
    .into_iter()
    .enumerate()
    {
        let response = http_client()
            .get(format!("{SERVER_URL}/jmap/session"))
            .header("authorization", authorization)
            .header("x-forwarded-for", format!("10.77.1.{}", n + 1))
            .send()
            .await
            .unwrap();
        let status = response.status();
        assert!(status.is_client_error(), "a malformed credential: {status}");
        answers.push(response.text().await.unwrap());
    }
    for (n, form) in [
        format!(
            "grant_type=authorization_code&code={CODE_CANARY}&client_id=za-trace-client\
             &client_secret={SECRET_CANARY}&redirect_uri=https%3A%2F%2Fclient.example.com%2Fcb"
        ),
        format!(
            "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code\
             &device_code={DEVICE_CANARY}&client_id=za-trace-client"
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let response = http_client()
            .post(format!("{SERVER_URL}/auth/token"))
            .header("content-type", "application/x-www-form-urlencoded")
            .header("x-forwarded-for", format!("10.77.2.{}", n + 1))
            .body(form)
            .send()
            .await
            .unwrap();
        let status = response.status();
        assert!(
            status.is_client_error(),
            "a refused token request: {status}"
        );
        answers.push(response.text().await.unwrap());
    }
    let events = traced.finish().await;
    assert!(
        events
            .iter()
            .any(|event| event.typ == EventType::Auth(AuthEvent::Error)
                && event.details == "Failed to decode Basic auth request."),
        "control: the Basic decode's refusal was not traced"
    );
    for canary in [
        BASIC_CANARY,
        NO_COLON_CANARY,
        MECHANISM_CANARY,
        CODE_CANARY,
        SECRET_CANARY,
        DEVICE_CANARY,
    ] {
        for event in &events {
            assert!(
                !event.text.contains(canary),
                "{:?} carries {canary}: {}",
                event.typ,
                event.text
            );
        }
        assert!(
            !answers.iter().any(|answer| answer.contains(canary)),
            "an answer quotes {canary}: {answers:?}"
        );
    }
}

/// Upgrade ruling 171 (finding A1): a Bearer value this server cannot
/// decode is a credential (a foreign token, or a password a client put in
/// the Bearer field), so no event carries it, for every account (the
/// account is unknown there). Each value goes over HTTP (`Authorization:
/// Bearer`), SMTP AUTH (OAUTHBEARER and XOAUTH2, on the submission
/// listener) and IMAP AUTHENTICATE OAUTHBEARER, each in its own capture;
/// the canaries are one value with the internal token's prefix (`sw1.`)
/// and one without. The decode failure's own event is the control.
async fn bearer_values_are_not_traced() {
    println!("bearer_values_are_not_traced");
    const CANARIES: [&str; 2] = [
        "sw1.trace-canary-bearer-prefixed-5d3a",
        "trace-canary-bearer-bare-8e61",
    ];
    const USER: &str = "plain@example.com";
    const DECODE_FAILURE: &str = "Failed to decode token.";
    let check = |protocol: &str, canary: &str, events: &[super::mail::TracedEvent]| {
        assert!(
            events
                .iter()
                .any(|event| event.text.contains(DECODE_FAILURE)),
            "control: {protocol} traced no decode failure for {canary}"
        );
        for event in events {
            assert!(
                !event.text.contains(canary),
                "{protocol}: {:?} carries {canary}: {}",
                event.typ,
                event.text
            );
        }
    };
    for (n, canary) in CANARIES.into_iter().enumerate() {
        let traced = super::mail::Traced::start(EventType::variants());
        let response = http_client()
            .get(format!("{SERVER_URL}/jmap/session"))
            .header("authorization", format!("Bearer {canary}"))
            .header("x-forwarded-for", format!("10.77.3.{}", n + 1))
            .send()
            .await
            .unwrap();
        let status = response.status();
        assert_eq!(status, StatusCode::UNAUTHORIZED, "an undecodable Bearer");
        let answer = response.text().await.unwrap();
        assert!(!answer.contains(canary), "the answer quotes {canary}");
        check("HTTP", canary, &traced.finish().await);

        for (mechanism, response) in [
            (
                "OAUTHBEARER",
                STANDARD.encode(format!("n,a={USER},\u{1}auth=Bearer {canary}\u{1}\u{1}")),
            ),
            (
                "XOAUTH2",
                STANDARD.encode(format!("user={USER}\u{1}auth=Bearer {canary}\u{1}\u{1}")),
            ),
        ] {
            let traced = super::mail::Traced::start(EventType::variants());
            let mut conn = Conn::open_smtp(super::raw_input::SUBMISSION_PORT).await;
            conn.send("EHLO bearer-trace.test\r\n").await;
            conn.until(&["250 "]).await;
            // The failure is a 334 challenge; the client's answer ends it.
            conn.exchange(&format!("AUTH {mechanism} {response}\r\n"), "334")
                .await;
            conn.send("AQ==\r\n").await;
            let line = conn.until(&["4", "5"]).await;
            assert!(
                line.starts_with("535"),
                "SMTP {mechanism} answered {line:?}"
            );
            conn.exchange("QUIT\r\n", "221").await;
            check(&format!("SMTP {mechanism}"), canary, &traced.finish().await);
        }

        let traced = super::mail::Traced::start(EventType::variants());
        let mut conn = Conn::open(IMAP_TLS_PORT).await;
        conn.until(&["* OK"]).await;
        let response = STANDARD.encode(format!("n,a={USER},\u{1}auth=Bearer {canary}\u{1}\u{1}"));
        conn.exchange(&format!("b1 AUTHENTICATE OAUTHBEARER {response}\r\n"), "+")
            .await;
        conn.exchange("AQ==\r\n", "b1 NO").await;
        conn.exchange("b2 LOGOUT\r\n", "b2 OK").await;
        check("IMAP", canary, &traced.finish().await);
    }
}

/// Upgrade ruling 176 (A2): a type error in the `/api/auth` login body
/// (read untraced, as it carries the account's secret) is reported by its
/// category and position only. serde's own message quotes a string given
/// where another type is expected; neither the answer nor any event carries
/// that value. The error's own event is the control.
async fn login_type_errors_are_not_traced() {
    println!("login_type_errors_are_not_traced");
    const CANARY: &str = "trace-canary-login-type-2b9e";
    let traced = super::mail::Traced::start(EventType::variants());
    let response = http_client()
        .post(format!("{SERVER_URL}/api/auth"))
        .header("content-type", "application/json")
        .header("x-forwarded-for", "10.77.4.1")
        .body(
            json!({ "type": "authConsent", "token": "t", "query": "q", "consent": CANARY })
                .to_string(),
        )
        .send()
        .await
        .unwrap();
    let status = response.status();
    assert!(status.is_client_error(), "a malformed login body: {status}");
    let answer = response.text().await.unwrap();
    assert!(
        !answer.contains(CANARY),
        "the answer quotes the value: {answer}"
    );
    let events = traced.finish().await;
    assert!(
        events
            .iter()
            .any(|event| event.text.contains("JSON deserialization failed")),
        "control: the login body's parse error was not traced"
    );
    for event in &events {
        assert!(
            !event.text.contains(CANARY),
            "{:?} carries the value: {}",
            event.typ,
            event.text
        );
    }
}

/// DAV OPTIONS with a wrong Basic credential, from its own forwarded address
/// (the suite enables `use_x_forwarded`) so the failed attempt is not charged
/// to the suite's other clients.
async fn options_wrong_password(user: &str) -> reqwest::Response {
    http_client()
        .request(reqwest::Method::OPTIONS, format!("{SERVER_URL}/dav/cal/"))
        .basic_auth(user, Some(OPTIONS_WRONG_SECRET))
        .header("x-forwarded-for", "10.77.0.1")
        .send()
        .await
        .unwrap()
}

/// A DAV request with a wrong Basic credential for `user`, from its own
/// forwarded address, as `options_wrong_password` does.
async fn login_wrong_password(user: &str) -> reqwest::Response {
    http_client()
        .request(
            reqwest::Method::from_bytes(b"PROPFIND").unwrap(),
            format!("{SERVER_URL}/dav/cal/"),
        )
        .basic_auth(user, Some(OPTIONS_WRONG_SECRET))
        .header("x-forwarded-for", "10.77.0.2")
        .send()
        .await
        .unwrap()
}

/// POST a truncated `Core/echo` call carrying `canary` to `/jmap`.
/// The error retains the request failure type without echoing the input.
async fn jmap_malformed(user: &str, secret: &str, canary: &str) {
    let response = http_client()
        .post(format!("{SERVER_URL}/jmap"))
        .basic_auth(user, Some(secret))
        .header("content-type", "application/json")
        .body(format!(
            "{{\"using\":[\"urn:ietf:params:jmap:core\"],\"methodCalls\":[[\"Core/echo\",{{\"canary\":\"{canary}\""
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(!response.text().await.unwrap().contains(canary));
}

/// Upload a `text/plain` blob carrying `canary` to `account_id`.
async fn jmap_upload(user: &str, secret: &str, account_id: &str, canary: &str) {
    let response = http_client()
        .post(format!("{SERVER_URL}/jmap/upload/{account_id}/"))
        .basic_auth(user, Some(secret))
        .header("content-type", "text/plain")
        .body(format!("upload {canary}"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

/// Write one masked client frame (RFC 6455 section 5.2).
pub(super) async fn ws_send(stream: &mut (impl AsyncWriteExt + Unpin), opcode: u8, payload: &[u8]) {
    let mask = [0x5a, 0x17, 0xc3, 0x8e];
    let mut frame = vec![0x80 | opcode];
    match payload.len() {
        len @ 0..=125 => frame.push(0x80 | len as u8),
        len @ 126..=0xffff => {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        }
        len => {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
    }
    frame.extend_from_slice(&mask);
    frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
    stream.write_all(&frame).await.unwrap();
    stream.flush().await.unwrap();
}

/// Read one unmasked server frame: its opcode and payload, or `None` once
/// the server has hung up.
pub(super) async fn ws_recv(stream: &mut (impl AsyncReadExt + Unpin)) -> Option<(u8, Vec<u8>)> {
    let mut head = [0u8; 2];
    stream.read_exact(&mut head).await.ok()?;
    let len = match head[1] & 0x7f {
        126 => stream.read_u16().await.ok()? as usize,
        127 => stream.read_u64().await.ok()? as usize,
        len => len as usize,
    };
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).await.ok()?;
    Some((head[0] & 0x0f, payload))
}

pub(crate) type WsStream = BufReader<tokio_rustls::client::TlsStream<tokio::net::TcpStream>>;

/// Open a JMAP WebSocket with Basic credentials.
pub(super) async fn ws_connect(user: &str, secret: &str) -> WsStream {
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
    let mut stream = BufReader::new(tls);
    let auth = STANDARD.encode(format!("{user}:{secret}"));
    stream
        .write_all(
            format!(
                "GET /jmap/ws HTTP/1.1\r\nHost: 127.0.0.1:8899\r\nAuthorization: Basic {auth}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Protocol: jmap\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    stream.flush().await.unwrap();
    let mut status = String::new();
    stream.read_line(&mut status).await.unwrap();
    assert!(status.starts_with("HTTP/1.1 101"), "{status}");
    loop {
        let mut line = String::new();
        stream.read_line(&mut line).await.unwrap();
        if line == "\r\n" {
            break;
        }
    }
    stream
}

/// Send `message` as one text frame and return the server's text reply,
/// answering pings meanwhile.
pub(crate) async fn ws_call(stream: &mut WsStream, message: &str) -> String {
    ws_send(stream, 0x1, message.as_bytes()).await;
    let reply = loop {
        match ws_recv(stream)
            .await
            .expect("server hung up before replying")
        {
            (0x1, payload) => break String::from_utf8(payload).unwrap(),
            (0x9, payload) => ws_send(stream, 0xa, &payload).await,
            (opcode, _) => panic!("unexpected WebSocket frame {opcode:#x}"),
        }
    };
    reply
}

/// Close handshake: wait for the server's close frame, then hang up.
pub(super) async fn ws_close(mut stream: WsStream) {
    ws_send(&mut stream, 0x8, &[]).await;
    while let Some((opcode, _)) = ws_recv(&mut stream).await {
        if opcode == 0x8 {
            break;
        }
    }
    let _ = stream.shutdown().await;
}

/// Open a JMAP WebSocket, send `message` as one text frame, return the
/// server's text reply and close the socket. A minimal client, since
/// `jmap_client` cannot send a malformed message.
async fn ws_exchange(user: &str, secret: &str, message: &str) -> String {
    let mut stream = ws_connect(user, secret).await;
    let reply = ws_call(&mut stream, message).await;
    ws_close(stream).await;
    reply
}

/// Send a WebSocket JMAP request whose `methodCalls` is a string carrying
/// `canary`. The parser rejects it, and its error echoes the string.
async fn ws_malformed(user: &str, secret: &str, canary: &str) -> String {
    let reply = ws_exchange(
        user,
        secret,
        &format!(
            "{{\"@type\":\"Request\",\"id\":\"1\",\"using\":[\"urn:ietf:params:jmap:core\"],\"methodCalls\":\"{canary}\"}}"
        ),
    )
    .await;
    assert!(
        reply.contains("RequestError") && reply.contains("notRequest"),
        "{reply}"
    );
    reply
}

/// A well-formed request with one `Email/get` call whose `ids` is a string
/// carrying `canary`. The call's `invalidArguments` error echoes it.
fn bad_arguments(canary: &str) -> serde_json::Value {
    json!({
        "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
        "methodCalls": [["Email/get", {"ids": canary}, "c0"]],
    })
}

/// POST `bad_arguments` to `/jmap`; the client keeps the detailed error.
async fn jmap_bad_arguments(user: &str, secret: &str, canary: &str) {
    let response = http_client()
        .post(format!("{SERVER_URL}/jmap"))
        .basic_auth(user, Some(secret))
        .json(&bad_arguments(canary))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.unwrap();
    assert!(
        body.contains(canary) && body.contains("invalidArguments"),
        "{body}"
    );
}

/// POST a well-formed request with the single method call `call`, which
/// fails with `error_type` and a description echoing `canary`; the client
/// keeps the detailed error.
async fn jmap_call_error(
    user: &str,
    secret: &str,
    call: serde_json::Value,
    error_type: &str,
    canary: &str,
) {
    let response = http_client()
        .post(format!("{SERVER_URL}/jmap"))
        .basic_auth(user, Some(secret))
        .json(&json!({
            "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
            "methodCalls": [call],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.unwrap();
    assert!(body.contains(canary) && body.contains(error_type), "{body}");
}

/// An unknown method whose name carries `canary`.
async fn jmap_unknown_method(user: &str, secret: &str, canary: &str) {
    let call = json!([format!("Email/{canary}"), {}, "c0"]);
    jmap_call_error(user, secret, call, "unknownMethod", canary).await;
}

/// A result reference to a call id, `canary`, that is not in the request.
async fn jmap_bad_reference(user: &str, secret: &str, canary: &str) {
    let call = json!([
        "Email/get",
        {"#ids": {"resultOf": canary, "name": "Email/query", "path": "/ids"}},
        "c0"
    ]);
    jmap_call_error(user, secret, call, "invalidResultReference", canary).await;
}

/// Send `bad_arguments` over a WebSocket; the client keeps the detailed
/// error in the `Response` frame.
async fn ws_bad_arguments(user: &str, secret: &str, canary: &str) {
    let mut message = bad_arguments(canary);
    message["@type"] = json!("Request");
    message["id"] = json!("1");
    let reply = ws_exchange(user, secret, &message.to_string()).await;
    assert!(
        reply.contains("\"Response\"")
            && reply.contains(canary)
            && reply.contains("invalidArguments"),
        "{reply}"
    );
}

pub async fn test(test: &mut TestServer) {
    println!("Running zero-access HTTP trace tests...");
    credential_inputs_are_not_traced().await;
    bearer_values_are_not_traced().await;
    login_type_errors_are_not_traced().await;
    let key1 = test.account("key1@example.com").clone();
    let key_client = DummyWebDavClient::new(
        key1.id().document_id(),
        "key1@example.com",
        STRONG,
        "key1@example.com",
    );
    let plain = test.account("plain@example.com").clone();
    // `plain` has no email address, so `webdav_client()` cannot be used.
    let plain_client = DummyWebDavClient::new(
        plain.id().document_id(),
        plain.name(),
        plain.secret(),
        plain.name(),
    );
    let key_cal = "/dav/cal/key1%40example.com/default/";
    let plain_cal = "/dav/cal/plain%40example.com/tracing/";
    plain_client
        .request(
            "MKCALENDAR",
            plain_cal,
            "<?xml version=\"1.0\" encoding=\"utf-8\" ?><A:mkcalendar xmlns:D=\"DAV:\" xmlns:A=\"urn:ietf:params:xml:ns:caldav\"/>",
        )
        .await
        .with_status(StatusCode::CREATED);
    // Created before the subscriber, so its creation traces nothing here.
    let admin = test.account("admin@example.com").clone();
    let subaddr_domain_id = admin
        .registry_create_object(Domain {
            name: SUBADDR_DOMAIN.to_string(),
            aliases: Map::new(vec![SUBADDR_DOMAIN_ALIAS.to_string()]),
            enable: true,
            certificate_management: CertificateManagement::Manual,
            dns_management: DnsManagement::Manual,
            dkim_management: DkimManagement::Manual,
            sub_addressing: SubAddressing::Custom(SubAddressingCustom {
                custom_rule: Expression {
                    else_: "false".to_string(),
                    match_: List::from_iter([ExpressionMatch {
                        if_: "matches('^([^.]+)\\.([^.]+)', rcpt)".to_string(),
                        then: "$1".to_string(),
                    }]),
                },
            }),
            ..Default::default()
        })
        .await;

    // The test server configures no tracer, so the two Trace-level events
    // are not emitted at all until something declares interest in them.
    // Capture both the class of a failed parse and method errors that can
    // quote the arguments of ordinary calls.
    // The negative assertions below are bounded by these event types: an
    // address traced through an unsubscribed event type is not caught.
    let mut traced = vec![
        EventType::Http(HttpEvent::RequestBody),
        EventType::Http(HttpEvent::ResponseBody),
        EventType::Jmap(JmapEvent::NotRequest),
        EventType::Jmap(JmapEvent::InvalidArguments),
        EventType::Jmap(JmapEvent::UnknownMethod),
        EventType::Jmap(JmapEvent::InvalidResultReference),
        EventType::Auth(AuthEvent::Failed),
        EventType::Calendar(CalendarEvent::ItipMessageError),
        EventType::Cache(CacheEvent::Hit),
        EventType::Cache(CacheEvent::Miss),
        EventType::Eval(EvalEvent::Result),
        EventType::Eval(EvalEvent::Error),
    ];
    // iMIP spec 8.5: the SMTP session and the queue that carry the key
    // organizer's emails, so their spans can be set aside below.
    traced.extend(
        EventType::variants()
            .iter()
            .copied()
            .filter(|typ| is_transit(*typ)),
    );
    let mut interests = Interests::default();
    for event_type in &traced {
        interests.set(*event_type);
    }
    let (_tx, mut rx, _) = SubscriberBuilder::new(SUBSCRIBER_ID.into())
        .set_interests(traced.iter().copied())
        .with_lossy(false)
        .register();
    Collector::union_interests(interests);
    Collector::reload();

    put_and_report(&key_client, key_cal, "trace-key", KEY_CANARY).await;
    put_and_report(&plain_client, plain_cal, "trace-plain", PLAIN_CANARY).await;
    // JMAP: a key account's request body can carry its password (an
    // `x:AccountPassword/set`), so neither side of its exchange is traced.
    jmap_echo("key1@example.com", STRONG, KEY_JMAP_CANARY).await;
    jmap_echo(plain.name(), plain.secret(), PLAIN_JMAP_CANARY).await;
    // Malformed request bodies can contain credentials and are not traced.
    jmap_malformed("key1@example.com", STRONG, KEY_BAD_CANARY).await;
    jmap_malformed(plain.name(), plain.secret(), PLAIN_BAD_CANARY).await;
    // WebSocket errors keep the existing client replies and use safe trace details.
    let key_ws_reply = ws_malformed("key1@example.com", STRONG, KEY_WS_CANARY).await;
    let plain_ws_reply = ws_malformed(plain.name(), plain.secret(), PLAIN_WS_CANARY).await;
    // A well-formed request whose method arguments do not parse: the
    // per-method error echoes them, over HTTP and over a WebSocket.
    jmap_bad_arguments("key1@example.com", STRONG, KEY_ARGS_CANARY).await;
    jmap_bad_arguments(plain.name(), plain.secret(), PLAIN_ARGS_CANARY).await;
    ws_bad_arguments("key1@example.com", STRONG, KEY_WS_ARGS_CANARY).await;
    ws_bad_arguments(plain.name(), plain.secret(), PLAIN_WS_ARGS_CANARY).await;
    // An unknown method name and a dangling result reference are echoed
    // the same way.
    jmap_unknown_method("key1@example.com", STRONG, KEY_METHOD_CANARY).await;
    jmap_unknown_method(plain.name(), plain.secret(), PLAIN_METHOD_CANARY).await;
    jmap_bad_reference("key1@example.com", STRONG, KEY_REF_CANARY).await;
    jmap_bad_reference(plain.name(), plain.secret(), PLAIN_REF_CANARY).await;
    jmap_upload(
        "key1@example.com",
        STRONG,
        key1.id_string(),
        KEY_UPLOAD_CANARY,
    )
    .await;
    jmap_upload(
        plain.name(),
        plain.secret(),
        plain.id_string(),
        PLAIN_UPLOAD_CANARY,
    )
    .await;
    // A login through `/api/auth` carries the key account's password in its
    // body; it is traced before any verification, whatever the outcome.
    reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .build()
        .unwrap()
        .post(format!("{SERVER_URL}/api/auth"))
        .json(&json!({
            "type": "authCode",
            "accountName": "key1@example.com",
            "accountSecret": STRONG,
            "clientId": "za-trace-test",
        }))
        .send()
        .await
        .unwrap();
    // Scheduling traces on both PUT paths, for both accounts.
    put_past_twice(&key_client, key_cal).await;
    put_past_twice(&plain_client, plain_cal).await;
    // Invitations spec 8 reopened the OPTIONS gate: OPTIONS takes upstream's
    // path and is answered before authentication, so a wrong credential on
    // it yields upstream's header and no authentication failure. Its secret
    // must still never reach a trace (checked below).
    let response = options_wrong_password(OPTIONS_PROBE_USER).await;
    assert_eq!(response.status().as_u16(), 200);
    let dav = response
        .headers()
        .get("dav")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert!(dav.contains("calendar-auto-schedule"), "{dav}");
    // Invitations spec 10: the key account's fan-out looks its attendees up
    // without tracing them, on the PUT and again on the DELETE's CANCEL.
    // iMIP spec 5.4, 8.5: each write is parked at its commit pause point
    // while the events emitted before its commit are captured (where no
    // event may name an attendee), then released: its emails are submitted
    // after the commit and delivered, and those events are captured apart.
    // Three recipients each: the raw client (5 s).
    let invite_path = format!("{key_cal}trace-invite.ics");
    let mut captured = Vec::new();
    let parked = HookParked::start(
        key1.id().document_id(),
        test_hooks::set_commit_pause,
        uid_lease::put(
            "key1@example.com",
            STRONG,
            invite_path.clone(),
            invite(
                "trace-invite",
                START_A,
                &[LOOKUP_LOCAL_ATTENDEE, LOOKUP_EXT_ATTENDEE, SUBADDR_ATTENDEE],
            ),
        ),
    )
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    capture(&mut rx, Window::PreCommit, &mut captured);
    assert_eq!(parked.finish().await, 201);
    wait_for_queue(test).await;
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    capture(&mut rx, Window::PostCommit, &mut captured);
    // iMIP PR review ruling P1: the two unknown local attendees are
    // withheld before the commit (traced with ids only), never submitted,
    // so nothing is refused at RCPT after it.
    let rcpt_refusals = |captured: &[Captured]| {
        captured
            .iter()
            .filter(|event| {
                event.window == Window::PostCommit
                    && event.typ == EventType::Calendar(CalendarEvent::ItipMessageError)
                    && event.reason.as_deref() == Some("RCPT-TO")
            })
            .count()
    };
    let unrouted = |captured: &[Captured]| {
        captured
            .iter()
            .filter(|event| {
                event.window == Window::PreCommit
                    && event.typ == EventType::Calendar(CalendarEvent::ItipMessageError)
                    && event.values.contains(ZA_IMIP_UNROUTED)
            })
            .count()
    };
    assert_eq!(
        (unrouted(&captured), rcpt_refusals(&captured)),
        (2, 0),
        "the PUT's two unknown local attendees were not withheld"
    );
    // The external attendee reaches the sink.
    assert_eq!(
        sink()
            .take_to(LOOKUP_EXT_ATTENDEE)
            .iter()
            .filter(|message| is_request_for(message, "trace-invite"))
            .count(),
        1,
        "the external attendee was not mailed"
    );
    // iMIP PR review ruling P1 (fail closed): a local address no account or
    // list has is withheld (`5.1`), where release 5 first mailed it (`1.1`)
    // and release 2 recorded `5.3`.
    assert_eq!(
        attendee_statuses(&key_client, &invite_path, LOOKUP_LOCAL_ATTENDEE).await,
        ["5.1"]
    );
    // The rule resolves the attendee to a local part no account has.
    assert_eq!(
        attendee_statuses(&key_client, &invite_path, SUBADDR_ATTENDEE).await,
        ["5.1"]
    );
    capture(&mut rx, Window::Other, &mut captured);
    let request = HttpRequest::with_credentials(8899, "key1@example.com", STRONG);
    let path = invite_path.clone();
    let parked = HookParked::start(
        key1.id().document_id(),
        test_hooks::set_delete_commit_pause,
        async move {
            request
                .send_full(Method::DELETE, &path, None, None)
                .await
                .status
                .as_u16()
        },
    )
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    capture(&mut rx, Window::PreCommit, &mut captured);
    assert_eq!(parked.finish().await, 204);
    wait_for_queue(test).await;
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    capture(&mut rx, Window::PostCommit, &mut captured);
    assert_eq!(
        (unrouted(&captured), rcpt_refusals(&captured)),
        (4, 0),
        "the DELETE's two CANCELs to unknown local attendees were not withheld"
    );
    assert_eq!(
        sink().take_to(LOOKUP_EXT_ATTENDEE).len(),
        1,
        "the external attendee was not mailed its CANCEL"
    );
    // Positive control: upstream's login looks up the nonexistent name.
    assert_eq!(
        login_wrong_password(LOOKUP_AUTH_USER).await.status(),
        StatusCode::UNAUTHORIZED
    );
    // Positive control: the public lookup traces the rule's result.
    assert_eq!(
        test.server
            .account_id_from_email(SUBADDR_AUTH_ADDRESS, true)
            .await
            .unwrap(),
        None
    );

    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    capture(&mut rx, Window::Other, &mut captured);
    // The module's other checks read the event types they always read: the
    // transit events are subscribed for the spans alone.
    let typed = captured
        .iter()
        .filter(|event| !is_transit(event.typ))
        .map(|event| (event.typ, event.values.clone()))
        .collect::<Vec<_>>();
    let seen = typed
        .iter()
        .map(|(_, values)| values.clone())
        .collect::<Vec<_>>();
    // The quiet path runs the rule, observably and without a trace. The
    // account's creation traces are drained first.
    let sub_user_id = admin
        .registry_create_object(RegistryAccount::User(UserAccount {
            name: SUBADDR_USER.to_string(),
            domain_id: subaddr_domain_id,
            ..Default::default()
        }))
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    while rx.try_recv().is_ok() {}
    assert_eq!(
        test.server
            .za_account_id_from_email(SUBADDR_USER_ADDRESS)
            .await
            .unwrap(),
        Some(sub_user_id.document_id()),
        "the quiet lookup did not run the sub-addressing rule"
    );
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let mut quiet_run = Vec::new();
    while let Ok(batch) = rx.try_recv() {
        for event in batch {
            for (_, value) in event.keys.iter() {
                strings(value, &mut quiet_run);
            }
        }
    }
    let quiet_run = quiet_run.join("\n");
    assert!(
        !quiet_run.contains(SUBADDR_USER),
        "the quiet rule run traced the address: {quiet_run}"
    );
    Collector::remove_subscriber(SUBSCRIBER_ID.into());
    Collector::reload();
    let all = seen.join("\n");
    // Every string of the captured events of one type.
    let traced_as = |event_type: EventType| {
        typed
            .iter()
            .filter(|(typ, _)| *typ == event_type)
            .map(|(_, values)| values.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let invalid_arguments = traced_as(EventType::Jmap(JmapEvent::InvalidArguments));
    let invalid_request = traced_as(EventType::Jmap(JmapEvent::NotRequest));
    let unknown_method = traced_as(EventType::Jmap(JmapEvent::UnknownMethod));
    let result_reference = traced_as(EventType::Jmap(JmapEvent::InvalidResultReference));
    // Positive control: the subscriber works and plain traffic is traced.
    assert!(
        all.contains(PLAIN_CANARY),
        "no plain-account trace captured: {all}"
    );
    assert!(
        all.contains(PLAIN_JMAP_CANARY),
        "no plain-account JMAP trace captured: {all}"
    );
    assert!(invalid_request.contains("invalid JMAP request"));
    assert!(
        !all.contains(PLAIN_BAD_CANARY),
        "ordinary malformed JMAP body reached a trace"
    );
    assert!(
        all.contains(PLAIN_UPLOAD_CANARY),
        "no plain-account upload trace captured: {all}"
    );
    assert!(invalid_request.contains("Failed to parse WebSocket message"));
    assert!(
        !all.contains(PLAIN_WS_CANARY),
        "ordinary malformed WebSocket input reached a trace"
    );
    assert!(
        plain_ws_reply.contains(PLAIN_WS_CANARY),
        "plain-account WebSocket error frame lost the parser's error: {plain_ws_reply}"
    );
    // The plain account's request body is traced too, so look for its
    // method-error canaries in the method-error events themselves.
    assert!(
        invalid_arguments.contains(PLAIN_ARGS_CANARY),
        "no plain-account invalid-arguments trace captured: {invalid_arguments}"
    );
    assert!(
        invalid_arguments.contains(PLAIN_WS_ARGS_CANARY),
        "no plain-account WebSocket invalid-arguments trace captured: {invalid_arguments}"
    );
    assert!(
        unknown_method.contains(PLAIN_METHOD_CANARY),
        "no plain-account unknown-method trace captured: {unknown_method}"
    );
    assert!(
        result_reference.contains(PLAIN_REF_CANARY),
        "no plain-account invalid-result-reference trace captured: {result_reference}"
    );
    // Key-account traffic is absent on both sides.
    assert!(!all.contains(KEY_CANARY), "key-account body traced: {all}");
    assert!(
        !all.contains(KEY_JMAP_CANARY),
        "key-account JMAP body traced: {all}"
    );
    assert!(
        !all.contains(KEY_BAD_CANARY),
        "key-account malformed JMAP body traced: {all}"
    );
    assert!(
        !all.contains(KEY_UPLOAD_CANARY),
        "key-account upload traced: {all}"
    );
    assert!(
        !all.contains(KEY_WS_CANARY),
        "key-account malformed WebSocket message traced: {all}"
    );
    assert!(
        !key_ws_reply.contains(KEY_WS_CANARY),
        "key-account WebSocket error frame echoes the message: {key_ws_reply}"
    );
    assert!(
        !all.contains(KEY_ARGS_CANARY),
        "key-account method arguments traced: {all}"
    );
    assert!(
        !all.contains(KEY_WS_ARGS_CANARY),
        "key-account WebSocket method arguments traced: {all}"
    );
    assert!(
        !all.contains(KEY_METHOD_CANARY),
        "key-account unknown method name traced: {all}"
    );
    assert!(
        !all.contains(KEY_REF_CANARY),
        "key-account result reference traced: {all}"
    );
    // The key account's password never reaches the trace.
    assert!(!all.contains(STRONG), "login body traced: {all}");
    // Credentials are never traced, for any account.
    assert!(
        !all.to_ascii_lowercase().contains("basic ") && !all.contains("Bearer "),
        "credential header traced: {all}"
    );
    assert!(
        all.contains("[redacted]"),
        "redaction marker missing: {all}"
    );
    // Positive control for the credential-header assertion above: a failed
    // login is traced, so the trace did see a wrong Basic credential.
    // `login_wrong_password` is this module's only `Auth(Failed)` producer
    // (OPTIONS is answered before authentication). Its error text,
    // "Authentication failed", carries no "basic "; a malformed header would
    // instead report "Failed to decode Basic auth request." and trip the
    // credential-header assertion.
    assert!(
        typed
            .iter()
            .any(|(typ, _)| *typ == EventType::Auth(AuthEvent::Failed)),
        "login authentication failure not reported: {all}"
    );
    // OPTIONS: the wrong credential never reaches the trace (nor does the
    // login's, which sends the same secret).
    assert!(
        !all.contains(OPTIONS_WRONG_SECRET),
        "OPTIONS credential traced: {all}"
    );
    // Scheduling: a past event traces its reason on the create and the
    // update path, for the plain account and, since a key account resolves
    // its sending state under upstream's preconditions (invitations spec
    // 5.1, `SendSealed`), for the key account too. Every key-account PUT of
    // an event without an ORGANIZER now also traces upstream's
    // `NoSchedulingInfo` ("No scheduling information found") at Debug level
    // through the same arm, as a plain account's does.
    let itip = traced_as(EventType::Calendar(CalendarEvent::ItipMessageError));
    assert_eq!(
        itip.matches("lies in the past").count(),
        4,
        "scheduling reason not traced on both PUT paths of both accounts: {itip}"
    );
    assert!(
        !itip.contains("zero-access accounts"),
        "the removed key-account refusal was traced: {itip}"
    );
    // Recipient lookups: the subscriber sees upstream's cache events with
    // the looked-up local part, and none carries a key account's attendee.
    let lookups = [
        traced_as(EventType::Cache(CacheEvent::Hit)),
        traced_as(EventType::Cache(CacheEvent::Miss)),
    ]
    .join("\n");
    assert!(
        lookups.contains(LOOKUP_AUTH_CANARY),
        "no login lookup trace captured: {lookups}"
    );
    // iMIP spec 8.5: the attendee canaries are checked over the events
    // outside the submissions' spans. An event is inside when its span is
    // that of an SMTP, delivery or queue event naming the canary, or when it
    // is a cache lookup emitted after a write's commit: the SMTP session's
    // own RCPT lookups and the queue's route evaluation carry no span id at
    // HEAD (`common::cache::principals`). Every event emitted before a
    // write's commit (the fan-out's lookups) is outside.
    let outside = |canary: &str| {
        let spans = captured
            .iter()
            .filter(|event| is_transit(event.typ) && event.values.contains(canary))
            .filter_map(|event| event.span)
            .collect::<HashSet<_>>();
        captured
            .iter()
            .filter(|event| event.values.contains(canary))
            .filter(|event| {
                event.window == Window::PreCommit
                    || !(is_transit(event.typ)
                        || event.span.is_some_and(|span| spans.contains(&span))
                        || (event.window == Window::PostCommit
                            && matches!(event.typ, EventType::Cache(_))))
            })
            .map(|event| format!("{:?}: {}", event.typ, event.values))
            .collect::<Vec<_>>()
    };
    // Positive control: the submissions' SMTP layer names the external
    // attendee (the local ones are withheld before any submission, PR
    // review ruling P1).
    assert!(
        captured
            .iter()
            .any(|event| is_transit(event.typ) && event.values.contains(LOOKUP_DOMAIN_CANARY)),
        "no transit event named the external attendee"
    );
    for (canary, what) in [
        (LOOKUP_LOCAL_CANARY, "local attendee"),
        (LOOKUP_DOMAIN_CANARY, "external attendee domain"),
        (SUBADDR_CANARY, "sub-addressed attendee"),
        (SUBADDR_DOMAIN_CANARY, "sub-addressing domain"),
    ] {
        let named = outside(canary);
        assert!(
            named.is_empty(),
            "a key account's {what} traced outside the submissions: {named:#?}"
        );
    }
    // Custom sub-addressing: the subscriber sees upstream's evaluation
    // result, and none carries a key account's attendee.
    let eval_results = traced_as(EventType::Eval(EvalEvent::Result));
    assert!(
        eval_results.contains(SUBADDR_AUTH_CANARY),
        "no sub-addressing evaluation trace captured: {eval_results}"
    );

    test.wait_for_tasks().await;
    test.blob_expire_all().await;
    key_client
        .request("DELETE", &format!("{key_cal}trace-key.ics"), "")
        .await
        .with_status(StatusCode::NO_CONTENT);
    key_client
        .request("DELETE", &format!("{key_cal}past.ics"), "")
        .await
        .with_status(StatusCode::NO_CONTENT);
    plain_client
        .request("DELETE", plain_cal, "")
        .await
        .with_status(StatusCode::NO_CONTENT);
    admin
        .registry_destroy(ObjectType::Account, [sub_user_id])
        .await
        .assert_destroyed(&[sub_user_id]);
    admin
        .registry_destroy(ObjectType::Domain, [subaddr_domain_id])
        .await
        .assert_destroyed(&[subaddr_domain_id]);
    test.wait_for_tasks().await;
}
