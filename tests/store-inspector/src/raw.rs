/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! The raw pass: every file of a stopped store's data directory, searched for marker strings
//! byte by byte, with the compressed forms found in it decoded, as
//! `scripts/local-server/leakcheck.sh` reads them. The leak scan (`leak`) reads the values
//! RocksDB still references; this pass also reads what it no longer references (obsolete
//! blocks of a live file, write-ahead log records, blob file records) and what RocksDB itself
//! never decodes for a reader.
//!
//! What each file yields, besides its stored bytes:
//!
//! - SST files (`*.sst`): every RocksDB LZ4 block at any offset (a varint32 decoded size, then
//!   an LZ4 block body that decodes to exactly that size). A block followed by RocksDB's
//!   compression-type byte for LZ4 (4) is a confirmed block: its span of the file is covered
//!   by its decoded form.
//! - Blob files (`*.blob`): parsed as RocksDB's blob log (header, records, footer). Each
//!   record's value is decoded with the file's compression (none or LZ4, as an SST block); a
//!   value that does not decode is unscanned. A file that does not parse is unscanned and is
//!   then read as an SST is.
//! - Write-ahead logs (`*.log`) and manifests (`MANIFEST-*`): RocksDB's log format, its 32 KiB
//!   blocks and fragment headers removed and the fragments of each record joined, so a frame
//!   that straddles a block boundary is read whole. A log that does not parse is unscanned.
//! - In every form: each zstd frame (with or without a shipped dictionary, nested up to the
//!   leak scan's depth) and each LZ4 body with a little-endian `u32` size prefix (the blob
//!   codec's and the LZ4 archive's form).
//!
//! A zstd frame magic whose frame does not decode is unscanned, unless it lies in the stored
//! bytes of a span a confirmed block or a parsed log covers (the decoded form holds it), or in
//! a form that was decoded opportunistically: an unconfirmed LZ4 block or a size-prefixed LZ4
//! body found by probing. Those probes decode random bytes now and then, and what they decode
//! is searched for markers, but a truncated frame in it proves nothing. The gate fails on any
//! unscanned count. Random bytes outside a covered span hold the four-byte magic with a
//! probability of about 2^-32 per offset, which the gate then reports as unscanned.

use crate::leak::{Decoder, Marker};
use std::collections::{BTreeMap, BTreeSet};

pub const RAW_FORMAT: &str = "upgrade-store-raw-scan 1";

const ZSTD_MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];
const MIN_BLOCK: usize = 16;
const MAX_BLOCK: usize = 64 << 20;
/// RocksDB's `kLZ4Compression`, the first byte of an SST block trailer and a blob file's
/// compression byte.
const LZ4_COMPRESSION: u8 = 4;
const NO_COMPRESSION: u8 = 0;
const LOG_BLOCK: usize = 32768;
const BLOB_MAGIC: u32 = 2_395_959;
const BLOB_HEADER: usize = 30;
const BLOB_RECORD_HEADER: usize = 32;
const BLOB_FOOTER: usize = 32;
const MAX_DEPTH: usize = 3;

/// A byte range of a file: start, end.
pub type Span = (usize, usize);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Sst,
    Blob,
    Wal,
    Manifest,
    Other,
}

impl Kind {
    pub fn of(name: &str) -> Kind {
        if name.ends_with(".sst") {
            Kind::Sst
        } else if name.ends_with(".blob") {
            Kind::Blob
        } else if name.ends_with(".log") {
            Kind::Wal
        } else if name.starts_with("MANIFEST-") {
            Kind::Manifest
        } else {
            Kind::Other
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Sst => "sst",
            Kind::Blob => "blob",
            Kind::Wal => "wal",
            Kind::Manifest => "manifest",
            Kind::Other => "other",
        }
    }
}

/// An LZ4 block body at `src[at..]` that decodes to exactly `n` bytes: the decoded bytes and
/// the offset just past the body. The block ends with its last literal run.
pub fn lz4_block(src: &[u8], mut at: usize, n: usize, out: &mut Vec<u8>) -> Option<usize> {
    out.clear();
    let end = src.len();
    loop {
        let token = *src.get(at)?;
        at += 1;
        let mut literals = (token >> 4) as usize;
        if literals == 15 {
            loop {
                let byte = *src.get(at)?;
                at += 1;
                literals += byte as usize;
                if byte != 255 {
                    break;
                }
            }
        }
        if at + literals > end || out.len() + literals > n {
            return None;
        }
        out.extend_from_slice(&src[at..at + literals]);
        at += literals;
        if out.len() == n {
            return Some(at);
        }
        let offset = u16::from_le_bytes([*src.get(at)?, *src.get(at + 1)?]) as usize;
        at += 2;
        if offset == 0 || offset > out.len() {
            return None;
        }
        let mut length = (token & 15) as usize;
        if length == 15 {
            loop {
                let byte = *src.get(at)?;
                at += 1;
                length += byte as usize;
                if byte != 255 {
                    break;
                }
            }
        }
        length += 4;
        if out.len() + length > n {
            return None;
        }
        let start = out.len() - offset;
        for index in 0..length {
            let byte = out[start + index];
            out.push(byte);
        }
    }
}

fn varint32(src: &[u8], at: usize) -> Option<(usize, usize)> {
    let mut value = 0usize;
    for (shift, index) in (at..at + 5).enumerate() {
        let byte = *src.get(index)?;
        value |= ((byte & 0x7f) as usize) << (7 * shift);
        if byte & 0x80 == 0 {
            return Some((value, index + 1));
        }
    }
    None
}

/// A RocksDB-compressed value (varint32 size, LZ4 body) that is exactly `value`.
fn rocksdb_lz4(value: &[u8]) -> Option<Vec<u8>> {
    let (n, at) = varint32(value, 0)?;
    if n > MAX_BLOCK {
        return None;
    }
    let mut out = Vec::new();
    (lz4_block(value, at, n, &mut out)? == value.len()).then_some(out)
}

/// The records of a RocksDB log file (write-ahead log or manifest), fragments joined.
pub fn log_records(data: &[u8]) -> Result<Vec<Vec<u8>>, &'static str> {
    let mut records = Vec::new();
    let mut current: Option<Vec<u8>> = None;
    let mut block = 0;
    while block < data.len() {
        let block_end = (block + LOG_BLOCK).min(data.len());
        let mut at = block;
        while block_end - at >= 7 {
            let length = u16::from_le_bytes([data[at + 4], data[at + 5]]) as usize;
            let kind = data[at + 6];
            let header = match kind {
                // Zero-filled space: the rest of the block holds no record.
                0 => break,
                1..=4 | 9 | 10 => 7,
                5..=8 | 11 => 11,
                // Record types RocksDB may ignore carry bit 7; the recyclable one has the
                // longer header.
                131 => 11,
                kind if kind & 0x80 != 0 => 7,
                _ => return Err("log-format"),
            };
            let payload_end = at + header + length;
            if payload_end > block_end {
                return Err("log-format");
            }
            let payload = &data[at + header..payload_end];
            match kind {
                1 | 5 => {
                    if current.is_some() {
                        return Err("log-format");
                    }
                    records.push(payload.to_vec());
                }
                2 | 6 => {
                    if current.replace(payload.to_vec()).is_some() {
                        return Err("log-format");
                    }
                }
                3 | 7 => current
                    .as_mut()
                    .ok_or("log-format")?
                    .extend_from_slice(payload),
                4 | 8 => {
                    let mut record = current.take().ok_or("log-format")?;
                    record.extend_from_slice(payload);
                    records.push(record);
                }
                9 => {
                    if payload.first().is_some_and(|&compression| compression != 0) {
                        return Err("log-compressed");
                    }
                }
                _ => records.push(payload.to_vec()),
            }
            at = payload_end;
        }
        block += LOG_BLOCK;
    }
    if current.is_some() {
        return Err("log-format");
    }
    Ok(records)
}

fn u64_le(data: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(data.get(at..at + 8)?.try_into().ok()?))
}

/// A blob file's compression byte and the span of each record's value.
pub fn blob_values(data: &[u8]) -> Result<(u8, Vec<Span>), &'static str> {
    let magic = u32::from_le_bytes(
        data.get(..4)
            .ok_or("blob-format")?
            .try_into()
            .map_err(|_| "blob-format")?,
    );
    if magic != BLOB_MAGIC || data.len() < BLOB_HEADER {
        return Err("blob-format");
    }
    let compression = data[12];
    if compression != NO_COMPRESSION && compression != LZ4_COMPRESSION {
        return Err("blob-codec");
    }
    let footer = data.len() >= BLOB_HEADER + BLOB_FOOTER
        && data[data.len() - BLOB_FOOTER..data.len() - BLOB_FOOTER + 4] == BLOB_MAGIC.to_le_bytes();
    let end = if footer {
        data.len() - BLOB_FOOTER
    } else {
        data.len()
    };
    let mut values = Vec::new();
    let mut at = BLOB_HEADER;
    while at < end {
        let key = u64_le(data, at).ok_or("blob-format")? as usize;
        let value = u64_le(data, at + 8).ok_or("blob-format")? as usize;
        let start = at
            .checked_add(BLOB_RECORD_HEADER)
            .and_then(|start| start.checked_add(key))
            .ok_or("blob-format")?;
        let stop = start.checked_add(value).ok_or("blob-format")?;
        if stop > end {
            return Err("blob-format");
        }
        values.push((start, stop));
        at = stop;
    }
    Ok((compression, values))
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct KindCounts {
    pub files: u64,
    pub bytes: u64,
    pub frames: u64,
    pub lz4: u64,
    pub unscanned: BTreeMap<&'static str, u64>,
}

/// The raw pass's counts: per kind of file, and per marker and kind the files that hold it.
#[derive(Default)]
pub struct RawScan {
    pub kinds: BTreeMap<Kind, KindCounts>,
    pub hits: BTreeMap<(String, Kind), u64>,
}

/// One file's visit: the labels found and the counts.
struct Visit<'x> {
    decoder: &'x Decoder,
    markers: &'x [Marker],
    found: BTreeSet<usize>,
    frames: u64,
    lz4: u64,
    unscanned: BTreeMap<&'static str, u64>,
    buffer: Vec<u8>,
}

impl Visit<'_> {
    fn search(&mut self, view: &[u8]) {
        for (index, marker) in self.markers.iter().enumerate() {
            if !self.found.contains(&index) && find(view, &marker.bytes).is_some() {
                self.found.insert(index);
            }
        }
    }

    /// Every zstd frame of `view`, its decoded form visited; `counts` says whether a frame
    /// that does not decode is unscanned, and `covered` whether its offset is covered.
    fn frames(&mut self, view: &[u8], depth: usize, counts: bool, covered: &dyn Fn(usize) -> bool) {
        let mut at = 0;
        while let Some(found) = find(&view[at..], &ZSTD_MAGIC) {
            let start = at + found;
            match self.decoder.zstd_frame(&view[start..]) {
                Ok((decoded, size)) => {
                    self.frames += 1;
                    self.search(&decoded);
                    if depth < MAX_DEPTH {
                        self.frames(&decoded, depth + 1, counts, &|_| false);
                    }
                    at = start + size;
                }
                Err(_) => {
                    if counts && !covered(start) {
                        *self.unscanned.entry("zstd").or_default() += 1;
                    }
                    at = start + 1;
                }
            }
        }
    }

    /// Every LZ4 body with a little-endian `u32` size prefix in `view`, decoded
    /// opportunistically: searched, its frames decoded, a failure not counted.
    fn size_prefixed(&mut self, view: &[u8]) {
        let mut out = std::mem::take(&mut self.buffer);
        for at in 0..view.len().saturating_sub(4) {
            let n = u32::from_le_bytes(view[at..at + 4].try_into().unwrap()) as usize;
            if (MIN_BLOCK..=MAX_BLOCK).contains(&n)
                && lz4_block(view, at + 4, n, &mut out).is_some()
            {
                self.lz4 += 1;
                self.search(&out);
                let decoded = std::mem::take(&mut out);
                self.frames(&decoded, 1, false, &|_| false);
                out = decoded;
            }
        }
        self.buffer = out;
    }

    /// A decoded form: searched, its frames and size-prefixed bodies decoded.
    fn form(&mut self, view: &[u8], counts: bool) {
        self.search(view);
        self.frames(view, 1, counts, &|_| false);
        self.size_prefixed(view);
    }

    /// Every RocksDB LZ4 block in `data`: the spans of confirmed blocks (followed by the LZ4
    /// trailer byte when `confirm` is set; all of them otherwise).
    fn blocks(&mut self, data: &[u8], confirm: bool) -> Vec<Span> {
        let mut covered = Vec::new();
        let mut out = std::mem::take(&mut self.buffer);
        for at in 0..data.len() {
            let Some((n, body)) = varint32(data, at) else {
                continue;
            };
            if !(MIN_BLOCK..=MAX_BLOCK).contains(&n) {
                continue;
            }
            let Some(end) = lz4_block(data, body, n, &mut out) else {
                continue;
            };
            self.lz4 += 1;
            let confirmed = !confirm || data.get(end) == Some(&LZ4_COMPRESSION);
            if confirmed {
                covered.push((at, end));
            }
            let decoded = std::mem::take(&mut out);
            self.form(&decoded, confirmed);
            out = decoded;
        }
        self.buffer = out;
        covered
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    let first = needle[0];
    let last = haystack.len() - needle.len();
    let mut at = 0;
    while at <= last {
        let offset = haystack[at..=last].iter().position(|&byte| byte == first)?;
        at += offset;
        if &haystack[at..at + needle.len()] == needle {
            return Some(at);
        }
        at += 1;
    }
    None
}

fn within(spans: &[Span], offset: usize) -> bool {
    spans
        .iter()
        .any(|&(start, end)| start <= offset && offset < end)
}

impl RawScan {
    /// Counts one file named `name` holding `data`.
    pub fn add(&mut self, decoder: &Decoder, markers: &[Marker], name: &str, data: &[u8]) {
        let kind = Kind::of(name);
        let mut visit = Visit {
            decoder,
            markers,
            found: BTreeSet::new(),
            frames: 0,
            lz4: 0,
            unscanned: BTreeMap::new(),
            buffer: Vec::new(),
        };
        visit.search(data);
        let mut covered: Vec<Span> = Vec::new();
        match kind {
            Kind::Sst => covered = visit.blocks(data, true),
            Kind::Blob => match blob_values(data) {
                Ok((compression, values)) => {
                    for (start, end) in values {
                        let value = &data[start..end];
                        if compression == LZ4_COMPRESSION {
                            match rocksdb_lz4(value) {
                                Some(decoded) => {
                                    visit.lz4 += 1;
                                    visit.form(&decoded, true);
                                    covered.push((start, end));
                                }
                                None => *visit.unscanned.entry("blob-lz4").or_default() += 1,
                            }
                        }
                    }
                }
                Err(class) => {
                    *visit.unscanned.entry(class).or_default() += 1;
                    visit.blocks(data, false);
                }
            },
            Kind::Wal | Kind::Manifest => match log_records(data) {
                Ok(records) => {
                    for record in &records {
                        visit.form(record, true);
                    }
                    covered.push((0, data.len()));
                }
                Err(class) => *visit.unscanned.entry(class).or_default() += 1,
            },
            Kind::Other => {}
        }
        visit.frames(data, 0, true, &|offset| within(&covered, offset));
        visit.size_prefixed(data);

        let counts = self.kinds.entry(kind).or_default();
        counts.files += 1;
        counts.bytes += data.len() as u64;
        counts.frames += visit.frames;
        counts.lz4 += visit.lz4;
        for (class, count) in visit.unscanned {
            *counts.unscanned.entry(class).or_default() += count;
        }
        for index in visit.found {
            *self
                .hits
                .entry((markers[index].label.clone(), kind))
                .or_default() += 1;
        }
    }

    /// The report: a format line, a line per kind of file, per unscanned class and per hit,
    /// and a trailer with the totals. Markers appear by label only.
    pub fn render(&self) -> String {
        let mut out = format!("{RAW_FORMAT}\n");
        let (mut files, mut bytes, mut unscanned) = (0u64, 0u64, 0u64);
        for (kind, counts) in &self.kinds {
            let missed: u64 = counts.unscanned.values().sum();
            files += counts.files;
            bytes += counts.bytes;
            unscanned += missed;
            out.push_str(&format!(
                "kind name={} files={} bytes={} frames={} lz4={} unscanned={missed}\n",
                kind.as_str(),
                counts.files,
                counts.bytes,
                counts.frames,
                counts.lz4
            ));
            for (class, count) in &counts.unscanned {
                out.push_str(&format!(
                    "unscanned kind={} class={class} count={count}\n",
                    kind.as_str()
                ));
            }
        }
        for ((label, kind), count) in &self.hits {
            out.push_str(&format!(
                "hit label={label} kind={} files={count}\n",
                kind.as_str()
            ));
        }
        out.push_str(&format!(
            "end files={files} bytes={bytes} unscanned={unscanned}\n"
        ));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::leak::parse_markers;
    use zstd::bulk::Compressor;

    const PRIVATE: &str = "za-upgrade-private-0123456789abcdef";
    const CONTROL: &str = "za-upgrade-control-fedcba9876543210";

    fn markers() -> Vec<Marker> {
        parse_markers(&format!("private-one {PRIVATE}\ncontrol-one {CONTROL}\n")).unwrap()
    }

    /// Text that LZ4 and zstd compress, with `marker` inside it.
    fn text(marker: &str) -> Vec<u8> {
        let mut text = b"BEGIN:VCALENDAR\r\nSUMMARY:".to_vec();
        text.extend_from_slice(marker.as_bytes());
        text.extend_from_slice(&b"\r\nDESCRIPTION:padding padding padding\r\n".repeat(40));
        text
    }

    fn frame(input: &[u8]) -> Vec<u8> {
        let mut compressor = Compressor::new(3).unwrap();
        for parameter in [
            zstd::zstd_safe::CParameter::ChecksumFlag(true),
            zstd::zstd_safe::CParameter::ContentSizeFlag(true),
        ] {
            compressor.set_parameter(parameter).unwrap();
        }
        compressor.compress(input).unwrap()
    }

    fn varint(mut value: usize) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let byte = (value & 0x7f) as u8;
            value >>= 7;
            if value == 0 {
                out.push(byte);
                return out;
            }
            out.push(byte | 0x80);
        }
    }

    /// A RocksDB block: varint32 size, LZ4 body, then a trailer (type byte and checksum).
    fn sst_block(contents: &[u8], trailer: u8) -> Vec<u8> {
        let mut block = varint(contents.len());
        block.extend_from_slice(&lz4_flex::block::compress(contents));
        block.extend_from_slice(&[trailer, 1, 2, 3, 4]);
        block
    }

    fn scan(name: &str, data: &[u8]) -> RawScan {
        let mut scan = RawScan::default();
        scan.add(&Decoder::new().unwrap(), &markers(), name, data);
        scan
    }

    fn hit(scan: &RawScan, label: &str, kind: Kind) -> u64 {
        scan.hits
            .get(&(label.to_string(), kind))
            .copied()
            .unwrap_or(0)
    }

    fn unscanned(scan: &RawScan, kind: Kind) -> u64 {
        scan.kinds
            .get(&kind)
            .map(|counts| counts.unscanned.values().sum())
            .unwrap_or(0)
    }

    #[test]
    fn the_lz4_decoder_matches_lz4_flex() {
        let input = text(PRIVATE);
        let compressed = lz4_flex::block::compress(&input);
        let mut out = Vec::new();
        assert_eq!(
            lz4_block(&compressed, 0, input.len(), &mut out),
            Some(compressed.len())
        );
        assert_eq!(out, input);
        assert_eq!(lz4_block(&compressed, 0, input.len() + 1, &mut out), None);
    }

    #[test]
    fn a_marker_in_an_lz4_block_of_an_sst_is_found() {
        let mut data = b"prefix".to_vec();
        let mut inner = text(CONTROL);
        inner.extend_from_slice(&frame(&text(PRIVATE)));
        let block = sst_block(&inner, LZ4_COMPRESSION);
        // The compressed block holds the marker as a literal, but not the whole text.
        assert!(find(&block, &inner).is_none());
        data.extend_from_slice(&block);
        let scan = scan("000012.sst", &data);
        assert!(scan.kinds[&Kind::Sst].lz4 >= 1);
        assert!(scan.kinds[&Kind::Sst].frames >= 1);
        assert_eq!(hit(&scan, "control-one", Kind::Sst), 1);
        assert_eq!(hit(&scan, "private-one", Kind::Sst), 1);
        assert_eq!(unscanned(&scan, Kind::Sst), 0);
    }

    #[test]
    fn a_size_prefixed_lz4_body_and_a_plain_frame_are_decoded() {
        let input = text(PRIVATE);
        let mut data = (input.len() as u32).to_le_bytes().to_vec();
        data.extend_from_slice(&lz4_flex::block::compress(&input));
        data.push(0xa1);
        data.extend_from_slice(&frame(&text(CONTROL)));
        let scan = scan("OPTIONS-000007", &data);
        assert_eq!(hit(&scan, "private-one", Kind::Other), 1);
        assert_eq!(hit(&scan, "control-one", Kind::Other), 1);
        assert_eq!(unscanned(&scan, Kind::Other), 0);
    }

    #[test]
    fn an_undecodable_frame_outside_a_block_is_unscanned() {
        let mut data = frame(&text(PRIVATE));
        data.truncate(data.len() / 2);
        let scan = scan("000013.sst", &data);
        assert_eq!(unscanned(&scan, Kind::Sst), 1);
        assert_eq!(hit(&scan, "private-one", Kind::Sst), 0);
        assert!(
            scan.render()
                .contains("unscanned kind=sst class=zstd count=1\n")
        );
    }

    #[test]
    fn a_truncated_frame_inside_a_confirmed_block_is_covered() {
        // The frame sits in the block's compressed bytes as literals; if any of it is not
        // decodable there, the decoded block holds it whole.
        let mut inner = b"x".repeat(32);
        inner.extend_from_slice(&frame(&text(PRIVATE)));
        let data = sst_block(&inner, LZ4_COMPRESSION);
        let scan = scan("000014.sst", &data);
        assert_eq!(unscanned(&scan, Kind::Sst), 0);
        assert_eq!(hit(&scan, "private-one", Kind::Sst), 1);
    }

    #[test]
    fn an_undecodable_frame_in_a_confirmed_block_is_unscanned() {
        let mut broken = frame(&text(PRIVATE));
        broken.truncate(broken.len() - 6);
        let mut inner = b"y".repeat(24);
        inner.extend_from_slice(&broken);
        let data = sst_block(&inner, LZ4_COMPRESSION);
        let scan = scan("000015.sst", &data);
        assert!(unscanned(&scan, Kind::Sst) >= 1);
    }

    fn log_file(records: &[Vec<u8>]) -> Vec<u8> {
        let mut out = Vec::new();
        for record in records {
            let mut rest = record.as_slice();
            let mut first = true;
            loop {
                let room = LOG_BLOCK - out.len() % LOG_BLOCK;
                if room < 7 {
                    out.extend(std::iter::repeat_n(0, room));
                    continue;
                }
                let take = rest.len().min(room - 7);
                let last = take == rest.len();
                let kind = match (first, last) {
                    (true, true) => 1,
                    (true, false) => 2,
                    (false, false) => 3,
                    (false, true) => 4,
                };
                out.extend_from_slice(&[9, 9, 9, 9]);
                out.extend_from_slice(&(take as u16).to_le_bytes());
                out.push(kind);
                out.extend_from_slice(&rest[..take]);
                rest = &rest[take..];
                first = false;
                if last {
                    break;
                }
            }
        }
        out
    }

    #[test]
    fn a_frame_split_across_log_blocks_is_joined() {
        let mut padding = vec![b'p'; LOG_BLOCK - 7 - 40];
        let mut record = std::mem::take(&mut padding);
        record.extend_from_slice(&frame(&text(PRIVATE)));
        let data = log_file(&[b"first record".to_vec(), record]);
        assert!(data.len() > LOG_BLOCK);
        let records = log_records(&data).unwrap();
        assert_eq!(records.len(), 2);
        let scan = scan("000020.log", &data);
        assert_eq!(hit(&scan, "private-one", Kind::Wal), 1);
        assert_eq!(unscanned(&scan, Kind::Wal), 0);
        // Read as a file of another kind, the split frame is unscanned.
        assert!(unscanned(&self::scan("000020.other", &data), Kind::Other) >= 1);
    }

    #[test]
    fn a_malformed_log_is_unscanned() {
        let mut data = log_file(&[b"a record".to_vec()]);
        data[6] = 3;
        assert_eq!(log_records(&data), Err("log-format"));
        let scan = scan("MANIFEST-000005", &data);
        assert_eq!(unscanned(&scan, Kind::Manifest), 1);
    }

    fn blob_file(compression: u8, values: &[Vec<u8>]) -> Vec<u8> {
        let mut out = BLOB_MAGIC.to_le_bytes().to_vec();
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.push(compression);
        out.push(0);
        out.extend_from_slice(&[0; 16]);
        for value in values {
            let key = b"blob-key";
            out.extend_from_slice(&(key.len() as u64).to_le_bytes());
            out.extend_from_slice(&(value.len() as u64).to_le_bytes());
            out.extend_from_slice(&[0; 16]);
            out.extend_from_slice(key);
            out.extend_from_slice(value);
        }
        out.extend_from_slice(&BLOB_MAGIC.to_le_bytes());
        out.extend_from_slice(&(values.len() as u64).to_le_bytes());
        out.extend_from_slice(&[0; 20]);
        out
    }

    #[test]
    fn blob_file_values_are_decoded() {
        let mut value = varint(text(PRIVATE).len());
        value.extend_from_slice(&lz4_flex::block::compress(&text(PRIVATE)));
        let data = blob_file(LZ4_COMPRESSION, &[value, b"\x01\x02".to_vec()]);
        let (compression, values) = blob_values(&data).unwrap();
        assert_eq!((compression, values.len()), (LZ4_COMPRESSION, 2));
        let scan = scan("000030.blob", &data);
        assert_eq!(hit(&scan, "private-one", Kind::Blob), 1);
        // The second value is not an LZ4 value.
        assert_eq!(unscanned(&scan, Kind::Blob), 1);
        let plain = blob_file(NO_COMPRESSION, &[text(CONTROL)]);
        let scan = self::scan("000031.blob", &plain);
        assert_eq!(hit(&scan, "control-one", Kind::Blob), 1);
        assert_eq!(unscanned(&scan, Kind::Blob), 0);
        let scan = self::scan("000032.blob", b"not a blob file at all");
        assert_eq!(unscanned(&scan, Kind::Blob), 1);
    }

    #[test]
    fn the_report_counts_files_by_kind_and_label() {
        let mut scan = RawScan::default();
        let decoder = Decoder::new().unwrap();
        let markers = markers();
        scan.add(&decoder, &markers, "000001.sst", &text(CONTROL));
        scan.add(&decoder, &markers, "000002.sst", &text(CONTROL));
        scan.add(&decoder, &markers, "CURRENT", b"MANIFEST-000005\n");
        let report = scan.render();
        assert_eq!(
            report,
            format!(
                "{RAW_FORMAT}\n\
                 kind name=sst files=2 bytes={} frames=0 lz4=0 unscanned=0\n\
                 kind name=other files=1 bytes=16 frames=0 lz4=0 unscanned=0\n\
                 hit label=control-one kind=sst files=2\n\
                 end files=3 bytes={} unscanned=0\n",
                2 * text(CONTROL).len(),
                2 * text(CONTROL).len() + 16
            )
        );
        assert!(!report.contains(CONTROL));
    }
}
