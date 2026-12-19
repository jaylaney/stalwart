/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! The leak scan: every logical key and value of a stopped store, with the server's value
//! encodings decoded, searched for marker strings.
//!
//! RocksDB's own block compression is undone by RocksDB itself when the values are read. The
//! server's value encodings are decoded here:
//!
//! - zstd frames, with or without one of the shipped dictionaries (`resources/zstd/`): the
//!   frames of archives (`crates/store/src/write/serialize.rs`), of the blob codec
//!   (`crates/store/src/write/blob_codec/mod.rs`, trailer `0xa2`), of search documents
//!   (`crates/store/src/search/codec.rs`, trailer `1`) and the compressed headers inside a
//!   message metadata row (`crates/email/src/message/metadata/row.rs`). Every occurrence of the
//!   frame magic in a value, and in what a frame decodes to, is decoded; one that does not
//!   decode makes the value unscanned when its frame header is plausible
//!   (`Decoder::plausible_frame`), and a frame at the depth limit whose decoded form holds a
//!   plausible frame makes it unscanned too.
//! - LZ4 bodies with a little-endian `u32` size prefix: the blob codec's (trailer `0xa1`, column
//!   family `t`) and an archive whose marker has the LZ4 bit and whose integrity hash holds.
//!   Neither the released writer (upstream 1.0.3) nor the candidate (1.2.3) writes an LZ4
//!   archive (`Archiver::serialize` and `serialize_raw` compress with zstd only; the only LZ4
//!   compressors are the blob codec and the registry's pickle), so a value whose last byte
//!   reads as an unhashed LZ4 marker is a plain value: a search manifest's keyed tag ends in
//!   such a byte one time in 32.
//! - Plain values, archives without compression and the blob codec's plain trailers are
//!   searched as they are stored.
//!
//! An encrypted blob (blob codec trailer with bit `0x10`) cannot be read without the server's
//! keyring and is unscanned, as is any value whose encoding claims a compression that does not
//! decode. The gate fails on an unscanned value.

use std::collections::BTreeMap;
use zstd::{
    bulk::Decompressor,
    dict::DecoderDictionary,
    zstd_safe::{
        find_frame_compressed_size, get_dict_id_from_dict, get_dict_id_from_frame,
        get_frame_content_size,
    },
};

pub const LEAK_FORMAT: &str = "upgrade-store-leak-scan 1";
pub const BLOB_CF: &str = "t";

const ZSTD_MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];
/// The largest decoded value the scan accepts (the blob codec's own bound is `u32::MAX`; no
/// fixture value comes near this).
const MAX_DECODED: u64 = 256 << 20;
/// How deep a frame inside a decoded frame is followed.
const MAX_DEPTH: usize = 3;

// Archive markers (`crates/store/src/write/serialize.rs`).
const ARCHIVE_MAGIC: u8 = 1 << 7;
const ARCHIVE_VERSIONED: u8 = 1 << 6;
const ARCHIVE_HASHED: u8 = 1 << 5;
const ARCHIVE_LZ4: u8 = 1 << 4;
const ARCHIVE_ZSTD: u8 = 1 << 3;

// Blob codec trailers (`crates/store/src/write/blob_codec/mod.rs`).
const BLOB_PLAIN: u8 = 0x00;
const BLOB_MAGIC: u8 = 0xa0;
const BLOB_MAGIC_MASK: u8 = 0xe0;
const BLOB_ENCRYPTED: u8 = 0x10;
const BLOB_COMPRESSION_MASK: u8 = 0x0f;
const BLOB_LZ4: u8 = 0x01;
const BLOB_ZSTD: u8 = 0x02;

const DICTIONARIES: [&[u8]; 6] = [
    include_bytes!("../../../resources/zstd/common-v1.dict"),
    include_bytes!("../../../resources/zstd/email-v1.dict"),
    include_bytes!("../../../resources/zstd/calendar-v1.dict"),
    include_bytes!("../../../resources/zstd/contact-v1.dict"),
    include_bytes!("../../../resources/zstd/sieve-v1.dict"),
    include_bytes!("../../../resources/zstd/term-v1.dict"),
];

/// Why a value was not scanned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Unscanned {
    /// A zstd frame magic whose frame does not decode.
    Zstd,
    /// A blob codec LZ4 body that does not decode.
    BlobLz4,
    /// A blob codec trailer claiming zstd without a frame.
    BlobZstd,
    /// A blob codec trailer with an unknown compression.
    BlobCodec,
    /// An encrypted blob.
    Encrypted,
    /// An archive whose LZ4 body does not decode: its hash holds, or it has none and its size
    /// prefix is one an LZ4 body of its length can decode to.
    ArchiveLz4,
    /// A frame at the depth limit whose decoded form holds a frame.
    Depth,
}

impl Unscanned {
    pub fn as_str(self) -> &'static str {
        match self {
            Unscanned::Zstd => "zstd",
            Unscanned::BlobLz4 => "blob-lz4",
            Unscanned::BlobZstd => "blob-zstd",
            Unscanned::BlobCodec => "blob-codec",
            Unscanned::Encrypted => "encrypted",
            Unscanned::ArchiveLz4 => "archive-lz4",
            Unscanned::Depth => "depth",
        }
    }
}

/// What one value decodes to: its decoded forms (the stored bytes are searched besides them)
/// and the first reason it could not be read in full.
#[derive(Debug, Default)]
pub struct Decoded {
    pub views: Vec<Vec<u8>>,
    pub unscanned: Option<Unscanned>,
    pub frames: usize,
    pub lz4: usize,
}

impl Decoded {
    fn fail(&mut self, reason: Unscanned) {
        self.unscanned.get_or_insert(reason);
    }
}

pub struct Decoder {
    dictionaries: Vec<(u32, DecoderDictionary<'static>)>,
}

impl Decoder {
    pub fn new() -> Result<Self, String> {
        let mut dictionaries = Vec::with_capacity(DICTIONARIES.len());
        for dict in DICTIONARIES {
            let id = get_dict_id_from_dict(dict)
                .ok_or("a shipped dictionary carries no identifier")?
                .get();
            dictionaries.push((id, DecoderDictionary::copy(dict)));
        }
        Ok(Decoder { dictionaries })
    }

    /// The frame at the head of `data`: its decoded bytes and its compressed length.
    pub fn zstd_frame(&self, data: &[u8]) -> Result<(Vec<u8>, usize), String> {
        let size = find_frame_compressed_size(data).map_err(|_| "no complete frame")?;
        let frame = data.get(..size).ok_or("frame past the value's end")?;
        let capacity = match get_frame_content_size(frame) {
            Ok(Some(size)) if size <= MAX_DECODED => size as usize,
            Ok(Some(_)) => return Err("frame too large".into()),
            Ok(None) => return Err("frame declares no content size".into()),
            Err(_) => return Err("malformed frame header".into()),
        };
        let mut decompressor = match get_dict_id_from_frame(frame) {
            None => Decompressor::new(),
            Some(id) => match self
                .dictionaries
                .iter()
                .find(|(known, _)| *known == id.get())
            {
                Some((_, dictionary)) => Decompressor::with_prepared_dictionary(dictionary),
                None => return Err("unknown dictionary".into()),
            },
        }
        .map_err(|err| err.to_string())?;
        let out = decompressor
            .decompress(frame, capacity)
            .map_err(|err| err.to_string())?;
        if out.len() != capacity {
            return Err("frame decoded to another size".into());
        }
        Ok((out, size))
    }

    /// Whether the bytes at `data`'s head (the frame magic) begin a frame header the server
    /// could have written: the descriptor's reserved bit (3) clear and its dictionary id
    /// absent, zero or one of the shipped dictionaries' (RFC 8878, 3.1.1.1.1). A magic in
    /// random bytes passes about one time in eight; one too short to tell passes.
    pub fn plausible_frame(&self, data: &[u8]) -> bool {
        let Some(&descriptor) = data.get(4) else {
            return true;
        };
        if descriptor & 0x08 != 0 {
            return false;
        }
        let width = [0, 1, 2, 4][(descriptor & 0x03) as usize];
        if width == 0 {
            return true;
        }
        // The window descriptor byte is absent in a single-segment frame.
        let at = 5 + usize::from(descriptor & 0x20 == 0);
        let Some(bytes) = data.get(at..at + width) else {
            return true;
        };
        let id = bytes
            .iter()
            .rev()
            .fold(0u32, |id, &byte| (id << 8) | byte as u32);
        id == 0 || self.dictionaries.iter().any(|(known, _)| *known == id)
    }

    /// Whether `data` holds a frame magic with a plausible header.
    pub fn holds_frame(&self, data: &[u8]) -> bool {
        let mut at = 0;
        while let Some(found) = find(&data[at..], &ZSTD_MAGIC) {
            if self.plausible_frame(&data[at + found..]) {
                return true;
            }
            at += found + 1;
        }
        false
    }

    /// Every zstd frame in `data`, and in what each decodes to, up to `MAX_DEPTH`.
    fn frames(&self, data: &[u8], depth: usize, out: &mut Decoded) {
        let mut at = 0;
        while let Some(found) = find(&data[at..], &ZSTD_MAGIC) {
            let start = at + found;
            match self.zstd_frame(&data[start..]) {
                Ok((decoded, size)) => {
                    out.frames += 1;
                    if depth < MAX_DEPTH {
                        self.frames(&decoded, depth + 1, out);
                    } else if self.holds_frame(&decoded) {
                        out.fail(Unscanned::Depth);
                    }
                    out.views.push(decoded);
                    at = start + size;
                }
                Err(_) => {
                    if self.plausible_frame(&data[start..]) {
                        out.fail(Unscanned::Zstd);
                    }
                    at = start + 1;
                }
            }
        }
    }

    /// A value of column family `cf`, decoded as the server would read it.
    pub fn decode(&self, cf: &str, value: &[u8]) -> Decoded {
        let mut out = Decoded::default();
        if cf == BLOB_CF {
            blob(value, &mut out);
        } else {
            match archive_lz4(value) {
                Some(Ok(decoded)) => {
                    out.lz4 += 1;
                    out.views.push(decoded);
                }
                Some(Err(())) => out.fail(Unscanned::ArchiveLz4),
                None => {}
            }
        }
        let lz4_views = out.views.clone();
        self.frames(value, 0, &mut out);
        for view in &lz4_views {
            self.frames(view, 1, &mut out);
        }
        out
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// The blob codec's trailer: plain, LZ4, zstd (a frame at the head, decoded by the frame scan),
/// encrypted, or a legacy unmarked value, which the server passes through as it is.
fn blob(value: &[u8], out: &mut Decoded) {
    let Some((&flags, body)) = value.split_last() else {
        return;
    };
    if flags == BLOB_PLAIN || flags & BLOB_MAGIC_MASK != BLOB_MAGIC {
        return;
    }
    if flags & BLOB_ENCRYPTED != 0 {
        out.fail(Unscanned::Encrypted);
        return;
    }
    match flags & BLOB_COMPRESSION_MASK {
        0 => {}
        BLOB_LZ4 => match lz4(body) {
            Some(decoded) => {
                out.lz4 += 1;
                out.views.push(decoded);
            }
            None => out.fail(Unscanned::BlobLz4),
        },
        BLOB_ZSTD => {
            if !body.starts_with(&ZSTD_MAGIC) {
                out.fail(Unscanned::BlobZstd);
            }
        }
        _ => out.fail(Unscanned::BlobCodec),
    }
}

fn lz4(body: &[u8]) -> Option<Vec<u8>> {
    let size = u32::from_le_bytes(body.get(..4)?.try_into().ok()?) as u64;
    if size > MAX_DECODED {
        return None;
    }
    let decoded = lz4_flex::block::decompress_size_prepended(body).ok()?;
    (decoded.len() as u64 == size).then_some(decoded)
}

/// An archive marked LZ4: `Some(Ok)` decoded, `Some(Err)` an archive whose hash holds but
/// whose body does not decode, `None` when the value is not such an archive.
fn archive_lz4(value: &[u8]) -> Option<Result<Vec<u8>, ()>> {
    let (&marker, contents) = value.split_last()?;
    if marker & ARCHIVE_MAGIC == 0 || marker & ARCHIVE_ZSTD != 0 || marker & ARCHIVE_LZ4 == 0 {
        return None;
    }
    let contents = if marker & ARCHIVE_VERSIONED != 0 {
        contents.get(..contents.len().checked_sub(8)?)?
    } else {
        contents
    };
    if marker & (ARCHIVE_HASHED | ARCHIVE_VERSIONED) != 0 {
        let (body, hash) = contents.split_at_checked(contents.len().checked_sub(4)?)?;
        let computed = (xxhash_rust::xxh3::xxh3_64(body) as u32).to_be_bytes();
        if computed.as_slice() != hash {
            return None;
        }
        Some(lz4(body).ok_or(()))
    } else {
        // Without a hash an LZ4 marker cannot be told from a plain value's last byte, and no
        // writer of these stores emits an LZ4 archive: a plain value, searched as stored.
        None
    }
}

/// A marker the scan counts: its label (the only form the report prints) and its bytes.
pub struct Marker {
    pub label: String,
    pub bytes: Vec<u8>,
}

/// Parses the marker file: one `<label> <marker>` per line. Labels are lowercase letters,
/// digits and dashes; markers are printable ASCII without spaces, at least 16 bytes long.
pub fn parse_markers(text: &str) -> Result<Vec<Marker>, String> {
    let mut markers: Vec<Marker> = Vec::new();
    for line in text.lines() {
        let (label, marker) = line
            .split_once(' ')
            .ok_or("a marker line lacks its marker")?;
        if label.is_empty()
            || !label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err("a marker label is malformed".into());
        }
        if marker.len() < 16 || !marker.bytes().all(|b| b.is_ascii_graphic()) {
            return Err("a marker is malformed".into());
        }
        if markers.iter().any(|known| known.label == label) {
            return Err("a marker label repeats".into());
        }
        markers.push(Marker {
            label: label.to_string(),
            bytes: marker.as_bytes().to_vec(),
        });
    }
    if markers.is_empty() {
        return Err("no marker".into());
    }
    Ok(markers)
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FamilyCounts {
    pub values: u64,
    pub scanned: u64,
    pub unscanned: BTreeMap<&'static str, u64>,
    pub frames: u64,
    pub lz4: u64,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct HitCounts {
    pub keys: u64,
    pub values: u64,
}

/// The scan's counts: per column family, and per marker and column family.
#[derive(Default)]
pub struct Scan {
    pub families: BTreeMap<String, FamilyCounts>,
    pub hits: BTreeMap<(String, String), HitCounts>,
}

impl Scan {
    pub fn family(&mut self, cf: &str) {
        self.families.entry(cf.to_string()).or_default();
    }

    /// Counts one key and value of `cf`.
    pub fn add(
        &mut self,
        decoder: &Decoder,
        markers: &[Marker],
        cf: &str,
        key: &[u8],
        value: &[u8],
    ) {
        let decoded = decoder.decode(cf, value);
        let family = self.families.entry(cf.to_string()).or_default();
        family.values += 1;
        family.frames += decoded.frames as u64;
        family.lz4 += decoded.lz4 as u64;
        match decoded.unscanned {
            Some(reason) => *family.unscanned.entry(reason.as_str()).or_default() += 1,
            None => family.scanned += 1,
        }
        for marker in markers {
            let in_key = find(key, &marker.bytes).is_some();
            let in_value = find(value, &marker.bytes).is_some()
                || decoded
                    .views
                    .iter()
                    .any(|view| find(view, &marker.bytes).is_some());
            if in_key || in_value {
                let hits = self
                    .hits
                    .entry((marker.label.clone(), cf.to_string()))
                    .or_default();
                hits.keys += in_key as u64;
                hits.values += in_value as u64;
            }
        }
    }

    /// The report: a format line, a line per column family, per unscanned class and per hit,
    /// and a trailer with the totals. Markers appear by label only.
    pub fn render(&self) -> String {
        let mut out = format!("{LEAK_FORMAT}\n");
        let (mut values, mut scanned, mut unscanned) = (0u64, 0u64, 0u64);
        for (cf, counts) in &self.families {
            let missed: u64 = counts.unscanned.values().sum();
            values += counts.values;
            scanned += counts.scanned;
            unscanned += missed;
            out.push_str(&format!(
                "cf name={cf} values={} scanned={} unscanned={missed} frames={} lz4={}\n",
                counts.values, counts.scanned, counts.frames, counts.lz4
            ));
            for (class, count) in &counts.unscanned {
                out.push_str(&format!("unscanned cf={cf} class={class} count={count}\n"));
            }
        }
        for ((label, cf), hits) in &self.hits {
            out.push_str(&format!(
                "hit label={label} cf={cf} keys={} values={}\n",
                hits.keys, hits.values
            ));
        }
        out.push_str(&format!(
            "end values={values} scanned={scanned} unscanned={unscanned}\n"
        ));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zstd::bulk::Compressor;

    const MARKER: &[u8] = b"za-upgrade-private-0123456789ab";

    fn text() -> Vec<u8> {
        let mut text = b"BEGIN:VCALENDAR\r\nSUMMARY:".to_vec();
        text.extend_from_slice(MARKER);
        text.extend_from_slice(&b"\r\nDESCRIPTION:padding padding padding\r\n".repeat(20));
        text
    }

    fn frame(dictionary: Option<usize>, input: &[u8]) -> Vec<u8> {
        let mut compressor = match dictionary {
            Some(index) => Compressor::with_dictionary(3, DICTIONARIES[index]).unwrap(),
            None => Compressor::new(3).unwrap(),
        };
        // As the server compresses (`crates/store/src/write/compress.rs`).
        for parameter in [
            zstd::zstd_safe::CParameter::ChecksumFlag(true),
            zstd::zstd_safe::CParameter::ContentSizeFlag(true),
        ] {
            compressor.set_parameter(parameter).unwrap();
        }
        compressor.compress(input).unwrap()
    }

    fn hashed_archive(contents: &[u8], marker: u8) -> Vec<u8> {
        let mut value = contents.to_vec();
        value.extend_from_slice(&(xxhash_rust::xxh3::xxh3_64(contents) as u32).to_be_bytes());
        value.push(marker);
        value
    }

    /// The decoded forms hold the whole original text (a frame or an LZ4 body may keep the
    /// marker's bytes as a literal, so the marker alone proves nothing about decoding).
    fn sees(decoded: &Decoded) -> bool {
        let text = text();
        decoded.views.iter().any(|view| find(view, &text).is_some())
    }

    #[test]
    fn dictionary_frames_of_every_shipped_dictionary_decode() {
        let decoder = Decoder::new().unwrap();
        for index in 0..DICTIONARIES.len() {
            let mut value = frame(Some(index), &text());
            assert!(
                find(&value, &text()).is_none(),
                "the frame stores the text as it is"
            );
            value.push(ARCHIVE_MAGIC | ARCHIVE_HASHED | ARCHIVE_ZSTD);
            let decoded = decoder.decode("p", &value);
            assert_eq!(decoded.unscanned, None, "dictionary {index}");
            assert_eq!(decoded.frames, 1);
            assert!(sees(&decoded), "dictionary {index}");
        }
    }

    #[test]
    fn versioned_archives_blobs_and_documents_decode() {
        let decoder = Decoder::new().unwrap();
        let mut archive = frame(Some(2), &text());
        archive.extend_from_slice(&7u64.to_be_bytes());
        archive.push(ARCHIVE_MAGIC | ARCHIVE_HASHED | ARCHIVE_VERSIONED | ARCHIVE_ZSTD);
        let mut blob = frame(None, &text());
        blob.push(BLOB_MAGIC | BLOB_ZSTD);
        let mut document = frame(Some(5), &text());
        document.push(1);
        for (cf, value) in [("p", archive), ("t", blob), ("m", document)] {
            let decoded = decoder.decode(cf, &value);
            assert_eq!(decoded.unscanned, None, "{cf}");
            assert!(sees(&decoded), "{cf}");
        }
    }

    #[test]
    fn a_frame_after_a_prefix_and_a_nested_frame_decode() {
        let decoder = Decoder::new().unwrap();
        let inner = frame(Some(1), &text());
        let mut outer_input = b"prefix".to_vec();
        outer_input.extend_from_slice(&inner);
        outer_input.extend_from_slice(&[0u8; 300]);
        let mut value = b"row".to_vec();
        value.extend_from_slice(&frame(None, &outer_input));
        value.extend_from_slice(&[4, 0, 0, 0, 1]);
        let decoded = decoder.decode("p", &value);
        assert_eq!(decoded.unscanned, None);
        assert_eq!(decoded.frames, 2);
        assert!(sees(&decoded));
    }

    #[test]
    fn lz4_blobs_and_hashed_lz4_archives_decode() {
        let decoder = Decoder::new().unwrap();
        let body = lz4_flex::block::compress_prepend_size(&text());
        assert!(
            find(&body, &text()).is_none(),
            "the body stores the text as it is"
        );
        let mut blob = body.clone();
        blob.push(BLOB_MAGIC | BLOB_LZ4);
        let decoded = decoder.decode("t", &blob);
        assert_eq!(decoded.unscanned, None);
        assert_eq!(decoded.lz4, 1);
        assert!(sees(&decoded));
        let archive = hashed_archive(&body, ARCHIVE_MAGIC | ARCHIVE_HASHED | ARCHIVE_LZ4);
        let decoded = decoder.decode("p", &archive);
        assert_eq!(decoded.unscanned, None);
        assert!(sees(&decoded));
        // An LZ4 body holding a frame: the frame is decoded too.
        let mut nested = lz4_flex::block::compress_prepend_size(&frame(Some(0), &text()));
        nested.push(BLOB_MAGIC | BLOB_LZ4);
        let decoded = decoder.decode("t", &nested);
        assert_eq!(decoded.unscanned, None);
        assert!(sees(&decoded));
    }

    #[test]
    fn plain_values_are_scanned_as_stored() {
        let decoder = Decoder::new().unwrap();
        let mut blob = text();
        blob.push(BLOB_PLAIN);
        for (cf, value) in [("t", blob), ("p", text()), ("t", text())] {
            let decoded = decoder.decode(cf, &value);
            assert_eq!(decoded.unscanned, None);
            assert!(decoded.views.is_empty());
        }
        // A last byte that looks like an LZ4 archive marker without a valid hash is plain.
        let mut value = text();
        value.push(ARCHIVE_MAGIC | ARCHIVE_HASHED | ARCHIVE_LZ4);
        assert_eq!(decoder.decode("p", &value).unscanned, None);
    }

    #[test]
    fn undecodable_values_are_unscanned() {
        let decoder = Decoder::new().unwrap();
        let mut truncated = frame(Some(2), &text());
        truncated.truncate(truncated.len() / 2);
        truncated.push(ARCHIVE_MAGIC | ARCHIVE_HASHED | ARCHIVE_ZSTD);
        let mut corrupted = frame(None, &text());
        let middle = corrupted.len() / 2;
        corrupted[middle] ^= 0xff;
        corrupted.push(BLOB_MAGIC | BLOB_ZSTD);
        let mut encrypted = text();
        encrypted.push(BLOB_MAGIC | BLOB_ENCRYPTED | BLOB_ZSTD);
        let mut bad_lz4 = vec![200, 0, 0, 0, 0xff, 0xff, 0xff];
        bad_lz4.push(BLOB_MAGIC | BLOB_LZ4);
        let mut no_frame = text();
        no_frame.push(BLOB_MAGIC | BLOB_ZSTD);
        let mut unknown = text();
        unknown.push(BLOB_MAGIC | 0x07);
        let archive = hashed_archive(
            &[200, 0, 0, 0, 0xff, 0xff],
            ARCHIVE_MAGIC | ARCHIVE_HASHED | ARCHIVE_LZ4,
        );
        for (cf, value, reason) in [
            ("p", truncated, Unscanned::Zstd),
            ("t", corrupted, Unscanned::Zstd),
            ("t", encrypted, Unscanned::Encrypted),
            ("t", bad_lz4, Unscanned::BlobLz4),
            ("t", no_frame, Unscanned::BlobZstd),
            ("t", unknown, Unscanned::BlobCodec),
            ("p", archive, Unscanned::ArchiveLz4),
        ] {
            assert_eq!(
                decoder.decode(cf, &value).unscanned,
                Some(reason),
                "{reason:?}"
            );
        }
    }

    #[test]
    fn a_frame_past_the_depth_limit_is_unscanned() {
        let decoder = Decoder::new().unwrap();
        // Five frames, each inside the one before: the scan decodes four levels and finds a
        // frame in the fourth's decoded form that it does not follow.
        let mut value = text();
        for _ in 0..5 {
            value = frame(None, &value);
        }
        value.push(ARCHIVE_MAGIC | ARCHIVE_HASHED | ARCHIVE_ZSTD);
        let decoded = decoder.decode("p", &value);
        assert!(!sees(&decoded), "the scan followed every level");
        assert_eq!(decoded.unscanned.map(Unscanned::as_str), Some("depth"));
        // Four levels are within the limit.
        let mut value = text();
        for _ in 0..4 {
            value = frame(None, &value);
        }
        let decoded = decoder.decode("p", &value);
        assert_eq!(decoded.unscanned, None);
        assert!(sees(&decoded));
    }

    #[test]
    fn an_unhashed_lz4_marker_is_a_plain_value() {
        let decoder = Decoder::new().unwrap();
        // A version 2 search manifest (field 152, family `p`): version 2, kind index, revision
        // 1 little-endian, then its fields and a keyed BLAKE3 tag, whose last byte is in the
        // archive-marker range one time in 32. Its first four bytes read as a size an LZ4 body
        // of its length could decode to. Neither writer emits an LZ4 archive, so it is a plain
        // value, searched as stored (the record run's fifth attempt at the review's fix wave
        // failed its matrix gate on one such value).
        let mut value = vec![2, 1, 1, 0, 0, 0, 0, 0, 0, 0];
        value.extend_from_slice(&[0x5a; 380]);
        value.push(ARCHIVE_MAGIC | ARCHIVE_LZ4 | 0x03);
        assert_eq!(decoder.decode("p", &value).unscanned, None);
        // Any unhashed LZ4 marker: a plain value, decoded or not.
        let mut value = 40u32.to_le_bytes().to_vec();
        value.extend_from_slice(&[0xff; 12]);
        value.push(ARCHIVE_MAGIC | ARCHIVE_LZ4);
        assert_eq!(decoder.decode("p", &value).unscanned, None);
        let mut value = text();
        value.push(ARCHIVE_MAGIC | ARCHIVE_LZ4);
        assert_eq!(decoder.decode("p", &value).unscanned, None);
        // A hashed LZ4 archive whose hash holds is still decoded, or unscanned when its body
        // does not decode (`undecodable_encodings_are_unscanned`).
        let mut body = lz4_flex::block::compress_prepend_size(&text());
        body.extend_from_slice(&(xxhash_rust::xxh3::xxh3_64(&body) as u32).to_be_bytes());
        body.push(ARCHIVE_MAGIC | ARCHIVE_HASHED | ARCHIVE_LZ4);
        let decoded = decoder.decode("p", &body);
        assert_eq!(decoded.unscanned, None);
        assert!(sees(&decoded));
    }

    /// The four-byte magic, then a frame header descriptor and whatever follows it.
    fn stray(descriptor: &[u8]) -> Vec<u8> {
        let mut value = b"ciphertext-like bytes ".to_vec();
        value.extend_from_slice(&ZSTD_MAGIC);
        value.extend_from_slice(descriptor);
        value.extend_from_slice(&[0x5a; 24]);
        value
    }

    #[test]
    fn a_stray_magic_is_unscanned_only_with_a_plausible_frame_header() {
        let decoder = Decoder::new().unwrap();
        let known = get_dict_id_from_dict(DICTIONARIES[1]).unwrap().get();
        let mut known_header = vec![0x23];
        known_header.extend_from_slice(&known.to_le_bytes());
        let mut unknown_header = vec![0x23];
        unknown_header.extend_from_slice(&(known ^ 0x5a5a).to_le_bytes());
        for (descriptor, plausible) in [
            // No dictionary, the reserved bit clear: a frame that does not decode.
            (vec![0x20], true),
            (vec![0xe4], true),
            // A shipped dictionary's id.
            (known_header, true),
            // The reserved bit set: no zstd frame.
            (vec![0x28], false),
            // A dictionary the server does not ship.
            (unknown_header, false),
            (vec![0x21, 0x07], false),
        ] {
            let value = stray(&descriptor);
            assert_eq!(
                decoder.decode("p", &value).unscanned,
                plausible.then_some(Unscanned::Zstd),
                "{descriptor:02x?}"
            );
        }
    }

    #[test]
    fn the_report_counts_hits_by_label_and_family() {
        let decoder = Decoder::new().unwrap();
        let markers = parse_markers(
            "private-mail za-upgrade-private-0123456789ab\ncontrol-mail za-upgrade-control-0123456789ab\n",
        )
        .unwrap();
        let mut scan = Scan::default();
        scan.family("k");
        let mut value = frame(Some(2), &text());
        value.push(ARCHIVE_MAGIC | ARCHIVE_HASHED | ARCHIVE_ZSTD);
        scan.add(&decoder, &markers, "p", b"key", &value);
        scan.add(&decoder, &markers, "p", MARKER, b"plain");
        let mut bad = text();
        bad.push(BLOB_MAGIC | BLOB_ENCRYPTED);
        scan.add(&decoder, &markers, "t", b"hash", &bad);
        let report = scan.render();
        assert!(!report.contains("za-upgrade"), "the report names a marker");
        let lines: Vec<&str> = report.lines().collect();
        assert_eq!(
            lines,
            [
                LEAK_FORMAT,
                "cf name=k values=0 scanned=0 unscanned=0 frames=0 lz4=0",
                "cf name=p values=2 scanned=2 unscanned=0 frames=1 lz4=0",
                "cf name=t values=1 scanned=0 unscanned=1 frames=0 lz4=0",
                "unscanned cf=t class=encrypted count=1",
                "hit label=private-mail cf=p keys=1 values=1",
                "hit label=private-mail cf=t keys=0 values=1",
                "end values=3 scanned=2 unscanned=1",
            ]
        );
    }

    #[test]
    fn malformed_marker_files_are_refused() {
        for text in [
            "",
            "label",
            "Label za-upgrade-private-0123456789ab",
            "label short",
            "label za-upgrade private 0123456789ab",
            "a za-upgrade-private-0123456789ab\na za-upgrade-private-0123456789ac",
        ] {
            assert!(parse_markers(text).is_err(), "{text:?}");
        }
    }
}
