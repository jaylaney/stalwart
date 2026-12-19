/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! Design, "Delivery, rules and blobs" (the 1.2.3 upgrade): a FETCH whose
//! output is flushed while its item is still being written (a literal
//! larger than the output threshold), followed by an `UNKNOWN-CTE` refusal
//! and the `EXISTS` of a message appended after `SELECT` and before the
//! FETCH (pending at the FETCH's start and announced at its end), reaches the
//! client as the same bytes with and without `COMPRESS DEFLATE`: the large
//! literal whole, the refusal after its message's FETCH response, the
//! announcement after both and the tagged completion last. In a key account's session
//! (`ZA_KEY_ACCOUNTS=1`) every raw output event of either session, the
//! locked flushes included, is redacted and no event carries the message's
//! content; an ordinary session's raw output carries it, as upstream traces
//! it.

use crate::{
    utils::account::Account,
    za::mail::{Traced, TracedEvent},
};
use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress};
use std::time::Duration;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};
use trc::{EventType, ImapEvent, Key};

const MAILBOX: &str = "FetchFraming";
const CANARY: &str = "fetch-framing-canary";

/// A raw IMAP client of the suite's plain listener, optionally past
/// `COMPRESS DEFLATE`.
struct Raw {
    stream: TcpStream,
    deflate: Option<(Compress, Decompress)>,
    pending: Vec<u8>,
}

impl Raw {
    async fn login(account: &Account) -> Self {
        let stream = TcpStream::connect("127.0.0.1:9991").await.unwrap();
        let mut raw = Raw {
            stream,
            deflate: None,
            pending: Vec::new(),
        };
        raw.until_line("* OK").await;
        raw.command(
            "L1",
            &format!("LOGIN \"{}\" \"{}\"", account.name(), account.secret()),
        )
        .await;
        raw
    }

    async fn compress(&mut self) {
        self.command("Z1", "COMPRESS DEFLATE").await;
        assert!(self.pending.is_empty(), "input after COMPRESS's answer");
        self.deflate = Some((
            Compress::new(Compression::default(), false),
            Decompress::new(false),
        ));
    }

    async fn send(&mut self, data: &[u8]) {
        let out = match &mut self.deflate {
            Some((tx, _)) => {
                let mut out = Vec::with_capacity(data.len() * 2 + 128);
                tx.compress_vec(data, &mut out, FlushCompress::Sync)
                    .unwrap();
                out
            }
            None => data.to_vec(),
        };
        self.stream.write_all(&out).await.unwrap();
        self.stream.flush().await.unwrap();
    }

    async fn fill(&mut self) {
        let mut input = vec![0u8; 65536];
        let read = tokio::time::timeout(Duration::from_secs(20), self.stream.read(&mut input))
            .await
            .expect("timed out waiting for the server")
            .unwrap();
        assert!(read > 0, "the server closed the connection");
        match &mut self.deflate {
            Some((_, rx)) => {
                let mut consumed = 0;
                while consumed < read {
                    let before = rx.total_in();
                    let mut out = Vec::with_capacity(262144);
                    rx.decompress_vec(&input[consumed..read], &mut out, FlushDecompress::Sync)
                        .unwrap();
                    consumed += (rx.total_in() - before) as usize;
                    self.pending.extend_from_slice(&out);
                }
            }
            None => self.pending.extend_from_slice(&input[..read]),
        }
    }

    async fn until_line(&mut self, prefix: &str) {
        loop {
            while let Some(end) = self.pending.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = self.pending.drain(..=end).collect();
                if line.starts_with(prefix.as_bytes()) {
                    return;
                }
            }
            self.fill().await;
        }
    }

    /// Sends `tag command` and returns every byte up to and including the
    /// tagged completion, literals skipped over by their announced length.
    async fn command(&mut self, tag: &str, command: &str) -> Vec<u8> {
        self.send(format!("{tag} {command}\r\n").as_bytes()).await;
        self.response(tag).await
    }

    async fn response(&mut self, tag: &str) -> Vec<u8> {
        let mut pos = 0;
        loop {
            let Some(end) = self.pending[pos..].iter().position(|b| *b == b'\n') else {
                self.fill().await;
                continue;
            };
            let line_end = pos + end + 1;
            let line = &self.pending[pos..line_end];
            if let Some(len) = literal_len(line) {
                if self.pending.len() < line_end + len {
                    self.fill().await;
                    continue;
                }
                pos = line_end + len;
                continue;
            }
            if line.starts_with(format!("{tag} ").as_bytes()) {
                let is_ok = line.starts_with(format!("{tag} OK").as_bytes());
                let out = self.pending.drain(..line_end).collect::<Vec<_>>();
                assert!(
                    is_ok,
                    "{tag} failed: {}",
                    String::from_utf8_lossy(&out[out.len().saturating_sub(400)..])
                );
                return out;
            }
            pos = line_end;
        }
    }
}

/// The length a line announces as a literal (`{N}` before its CRLF).
fn literal_len(line: &[u8]) -> Option<usize> {
    let line = line.strip_suffix(b"\r\n")?;
    let line = line.strip_suffix(b"}")?;
    let open = line.iter().rposition(|b| *b == b'{')?;
    std::str::from_utf8(&line[open + 1..]).ok()?.parse().ok()
}

fn large_message() -> String {
    let mut message = format!(
        "From: Framing <framing@example.org>\r\n\
         Subject: {CANARY} large\r\n\
         Message-ID: <large.{CANARY}@example.org>\r\n\
         Content-Type: text/plain\r\n\
         \r\n"
    );
    for n in 0..3000 {
        message.push_str(&format!(
            "{CANARY} line {n:05} of a body larger than one flush\r\n"
        ));
    }
    message
}

fn unknown_cte_message() -> String {
    format!(
        "From: Framing <framing@example.org>\r\n\
         Subject: {CANARY} unknown\r\n\
         Message-ID: <unknown.{CANARY}@example.org>\r\n\
         MIME-Version: 1.0\r\n\
         Content-Type: multipart/mixed; boundary=\"framing\"\r\n\
         \r\n\
         --framing\r\n\
         Content-Type: text/plain\r\n\
         Content-Transfer-Encoding: x-za-unknown\r\n\
         \r\n\
         {CANARY} undecodable part\r\n\
         --framing--\r\n"
    )
}

async fn append(raw: &mut Raw, tag: &str, message: &str) {
    raw.send(format!("{tag} APPEND {MAILBOX} {{{}+}}\r\n", message.len()).as_bytes())
        .await;
    raw.send(format!("{message}\r\n").as_bytes()).await;
    raw.response(tag).await;
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

pub async fn test(account: &Account, key_mode: bool) {
    println!("Running FETCH framing and redaction tests...");
    let mut writer = Raw::login(account).await;
    writer.command("W1", &format!("CREATE {MAILBOX}")).await;
    let large = large_message();
    append(&mut writer, "W2", &large).await;
    append(&mut writer, "W3", &unknown_cte_message()).await;

    let mut plain = Raw::login(account).await;
    let mut compressed = Raw::login(account).await;
    compressed.compress().await;
    for raw in [&mut plain, &mut compressed] {
        raw.command("S1", &format!("SELECT {MAILBOX}")).await;
    }

    // A third message, appended after both sessions selected and before either
    // FETCH: its EXISTS is pending when the FETCH starts.
    append(
        &mut writer,
        "W4",
        &format!("Subject: {CANARY} appended\r\n\r\nappended\r\n"),
    )
    .await;

    let traced = Traced::start(EventType::variants());
    let fetch = "FETCH 1:2 (UID BODY.PEEK[] BINARY.PEEK[1])";
    let uncompressed = plain.command("F1", fetch).await;
    let deflated = compressed.command("F1", fetch).await;
    let events = traced.finish().await;

    assert_eq!(
        uncompressed, deflated,
        "the FETCH answers differ with and without COMPRESS"
    );
    let literal = format!("{{{}}}\r\n", large.len());
    let literal_at = find(&uncompressed, literal.as_bytes()).expect("the large literal");
    assert!(
        uncompressed[literal_at + literal.len()..].starts_with(large.as_bytes()),
        "the large literal is the whole message"
    );
    let second = find(&uncompressed, b"* 2 FETCH").expect("message 2's FETCH response");
    let cte = find(&uncompressed, b"[UNKNOWN-CTE]").expect("the UNKNOWN-CTE refusal");
    let exists = find(&uncompressed, b"* 3 EXISTS").expect("the appended message's announcement");
    let done = find(&uncompressed, b"F1 OK").expect("the tagged completion");
    assert!(
        literal_at < second && second < cte && cte < exists && exists < done,
        "order: large literal {literal_at}, message 2 {second}, UNKNOWN-CTE {cte}, \
         EXISTS {exists}, completion {done}"
    );

    let outputs = events
        .iter()
        .filter(|event| event.typ == EventType::Imap(ImapEvent::RawOutput))
        .collect::<Vec<_>>();
    assert!(!outputs.is_empty(), "no raw output traced");
    // Each FETCH session flushed its answer in two writes at least (the
    // large literal is above the flush threshold), so each traced two raw
    // output events or more, in both modes.
    let mut per_session = std::collections::HashMap::<String, usize>::new();
    for event in &outputs {
        let span = event
            .keys
            .iter()
            .find(|(key, _)| *key == Key::SpanId)
            .map(|(_, value)| format!("{value:?}"))
            .expect("a raw output event names its session");
        *per_session.entry(span).or_default() += 1;
    }
    assert!(
        per_session.values().filter(|count| **count >= 2).count() >= 2,
        "each FETCH session traces two raw outputs or more: {per_session:?}"
    );
    if key_mode {
        for event in &outputs {
            assert_eq!(
                contents(event).as_deref(),
                Some("[redacted]"),
                "a key session's raw output: {}",
                event.text
            );
        }
        for event in &events {
            assert!(
                !event.text.contains(CANARY),
                "{:?} carries the key session's content",
                event.typ
            );
        }
    } else {
        assert!(
            outputs
                .iter()
                .any(|event| contents(event).is_some_and(|text| text.contains(CANARY))),
            "control: an ordinary session's raw output is traced"
        );
    }

    for raw in [&mut plain, &mut compressed] {
        raw.command("C1", "CLOSE").await;
        raw.send(b"Q1 LOGOUT\r\n").await;
    }
    writer.command("W5", &format!("DELETE {MAILBOX}")).await;
    writer.send(b"W6 LOGOUT\r\n").await;
}

fn contents(event: &TracedEvent) -> Option<String> {
    event
        .keys
        .iter()
        .find(|(key, _)| *key == Key::Contents)
        .map(|(_, value)| match value {
            trc::Value::String(text) => text.to_string(),
            trc::Value::Bytes(bytes) => String::from_utf8_lossy(bytes).into_owned(),
            other => format!("{other:?}"),
        })
}
