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
//!   by its decoded form. The probe does not walk the block index, so a file whose table
//!   properties (`rocksdb.compression`) name a codec other than LZ4 or none, or whose footer or
//!   properties do not parse, is unscanned (`sst-compression`, `sst-format`).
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
//! A zstd frame magic whose frame does not decode is unscanned when its frame header is
//! plausible (`Decoder::plausible_frame`: the reserved bit clear, the dictionary id absent or
//! one the server ships), unless it lies in the stored
//! bytes of a span a confirmed block or a parsed log covers (the decoded form holds it), or in
//! a form that was decoded opportunistically: an unconfirmed LZ4 block or a size-prefixed LZ4
//! body found by probing. Those probes decode random bytes now and then, and what they decode
//! is searched for markers, but a truncated frame in it proves nothing. The gate fails on any
//! unscanned count. Random bytes outside a covered span hold the four-byte magic with a
//! probability of about 2^-32 per offset, and about one in eight of those has a plausible
//! header, which the gate then reports as unscanned. A frame that decodes at the depth limit
//! and holds a plausible frame of its own is unscanned (`depth`).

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
/// A block-based table's footer (`FooterBuilder::Build`, `table/format.cc`): checksum type,
/// a 40-byte part 2, format version (`u32`) and magic (`u64`), little-endian.
const FOOTER_LEN: usize = 53;
const BLOCK_BASED_MAGIC: u64 = 0x88e2_41b7_85f4_cff7;
/// Part 2's first bytes from format version 6 (`kExtendedMagic`).
const EXTENDED_MAGIC: [u8; 4] = [0x3e, 0x00, 0x7a, 0x00];
/// A block's trailer: compression type and checksum.
const BLOCK_TRAILER: usize = 5;
/// A block footer's restart count, its hash-index bit (31) masked; any other bit above it is a
/// format this reader does not know (`DataBlockFooter`, `table/block_based/data_block_footer.cc`).
const HASH_INDEX_BIT: u32 = 1 << 31;
const MAX_RESTARTS: u32 = (1 << 28) - 1;
const PROPERTIES_BLOCK: &[u8] = b"rocksdb.properties";
const COMPRESSION_PROPERTY: &[u8] = b"rocksdb.compression";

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
    // The header (`BlobLogHeader::EncodeTo`, `db/blob/blob_log_format.cc`): magic, version
    // and column family id (`u32` each), then the flags byte (offset 12, `has_ttl`), then the
    // compression byte (offset 13), then the expiration range.
    let compression = data[13];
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

fn varint64(src: &[u8], at: usize) -> Option<(u64, usize)> {
    let mut value = 0u64;
    for (shift, index) in (at..at + 10).enumerate() {
        let byte = *src.get(index)?;
        value |= ((byte & 0x7f) as u64) << (7 * shift);
        if byte & 0x80 == 0 {
            return Some((value, index + 1));
        }
    }
    None
}

/// The entries of an uncompressed block (`BlockBuilder`): key (prefix-shared with the one
/// before) and value, then the restart offsets and their count.
fn block_entries(block: &[u8]) -> Option<Vec<(Vec<u8>, &[u8])>> {
    let packed = u32::from_le_bytes(block.get(block.len().checked_sub(4)?..)?.try_into().ok()?)
        & !HASH_INDEX_BIT;
    if packed == 0 || packed > MAX_RESTARTS {
        return None;
    }
    let restarts = block.len().checked_sub(4 + 4 * packed as usize)?;
    let (mut entries, mut key, mut at) = (Vec::new(), Vec::new(), 0);
    while at < restarts {
        let (shared, next) = varint32(block, at)?;
        let (unshared, next) = varint32(block, next)?;
        let (length, next) = varint32(block, next)?;
        let delta = next.checked_add(unshared)?;
        let end = delta.checked_add(length)?;
        if shared > key.len() || end > restarts {
            return None;
        }
        key.truncate(shared);
        key.extend_from_slice(&block[next..delta]);
        entries.push((key.clone(), &block[delta..end]));
        at = end;
    }
    Some(entries)
}

/// The uncompressed block a handle (`varint64` offset and size) names, its trailer's type
/// byte checked.
fn uncompressed_block(data: &[u8], offset: usize, size: usize) -> Option<&[u8]> {
    let end = offset.checked_add(size)?;
    (*data.get(end)? == NO_COMPRESSION && end + BLOCK_TRAILER <= data.len())
        .then(|| &data[offset..end])
}

/// Whether every block of an SST is compressed with a codec the probe reads, from its table
/// properties: `Ok` when the `rocksdb.compression` property names LZ4 or no compression only.
/// From format version 7 the property is `<compression manager>;<types>;...`, the types used
/// (no compression left out) as two uppercase hex digits each (`PostPopulateCompressionProperties`,
/// `table/block_based/block_based_table_builder.cc`); before it, a legacy name. `sst-format` when
/// the footer, the metaindex or the properties block does not parse, `sst-compression` when
/// another codec is named or none is.
pub fn sst_compression(data: &[u8]) -> Result<(), &'static str> {
    let format = "sst-format";
    let footer = data.len().checked_sub(FOOTER_LEN).ok_or(format)?;
    let magic = u64::from_le_bytes(data[data.len() - 8..].try_into().unwrap());
    let version = u32::from_le_bytes(data[data.len() - 12..data.len() - 8].try_into().unwrap());
    if magic != BLOCK_BASED_MAGIC {
        return Err(format);
    }
    let metaindex = if version >= 6 {
        if data[footer + 1..footer + 5] != EXTENDED_MAGIC {
            return Err(format);
        }
        let size = u32::from_le_bytes(data[footer + 13..footer + 17].try_into().unwrap()) as usize;
        let offset = footer
            .checked_sub(BLOCK_TRAILER)
            .and_then(|end| end.checked_sub(size))
            .ok_or(format)?;
        uncompressed_block(data, offset, size)
    } else {
        varint64(data, footer + 1).and_then(|(offset, next)| {
            let (size, _) = varint64(data, next)?;
            uncompressed_block(data, offset as usize, size as usize)
        })
    }
    .ok_or(format)?;
    let handle = block_entries(metaindex)
        .ok_or(format)?
        .into_iter()
        .find(|(key, _)| key == PROPERTIES_BLOCK)
        .ok_or(format)?
        .1;
    let (offset, next) = varint64(handle, 0).ok_or(format)?;
    let (size, _) = varint64(handle, next).ok_or(format)?;
    let properties = uncompressed_block(data, offset as usize, size as usize).ok_or(format)?;
    let entries = block_entries(properties).ok_or(format)?;
    let value = entries
        .iter()
        .find(|(key, _)| key == COMPRESSION_PROPERTY)
        .ok_or("sst-compression")?
        .1;
    let value = std::str::from_utf8(value).map_err(|_| "sst-compression")?;
    let readable = if version >= 7 {
        let mut fields = value.split(';');
        let (_, types) = (fields.next(), fields.next().ok_or("sst-compression")?);
        types.len() % 2 == 0
            && types
                .as_bytes()
                .chunks(2)
                .all(|pair| pair == b"04" || pair == b"00")
    } else {
        value == "LZ4" || value == "NoCompression"
    };
    readable.then_some(()).ok_or("sst-compression")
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
                    } else if counts && self.decoder.holds_frame(&decoded) {
                        *self.unscanned.entry("depth").or_default() += 1;
                    }
                    at = start + size;
                }
                Err(_) => {
                    if counts && !covered(start) && self.decoder.plausible_frame(&view[start..]) {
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
            Kind::Sst => {
                if let Err(class) = sst_compression(data) {
                    *visit.unscanned.entry(class).or_default() += 1;
                }
                covered = visit.blocks(data, true);
            }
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

    /// A block-based table's tail as RocksDB 11.8 writes it at format version 7: a properties
    /// block holding `rocksdb.compression`, the metaindex naming it, and the footer.
    fn table(mut data: Vec<u8>, compression: &str) -> Vec<u8> {
        fn block(entries: &[(&[u8], Vec<u8>)]) -> Vec<u8> {
            let mut out = Vec::new();
            for (key, value) in entries {
                out.push(0);
                out.extend_from_slice(&varint(key.len()));
                out.extend_from_slice(&varint(value.len()));
                out.extend_from_slice(key);
                out.extend_from_slice(value);
            }
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&1u32.to_le_bytes());
            out
        }
        let properties = block(&[(COMPRESSION_PROPERTY, compression.as_bytes().to_vec())]);
        let mut handle = varint(data.len());
        handle.extend_from_slice(&varint(properties.len()));
        data.extend_from_slice(&properties);
        data.extend_from_slice(&[0; BLOCK_TRAILER]);
        let metaindex = block(&[(PROPERTIES_BLOCK, handle)]);
        data.extend_from_slice(&metaindex);
        data.extend_from_slice(&[0; BLOCK_TRAILER]);
        data.push(1);
        data.extend_from_slice(&EXTENDED_MAGIC);
        data.extend_from_slice(&[0; 8]);
        data.extend_from_slice(&(metaindex.len() as u32).to_le_bytes());
        data.extend_from_slice(&[0; 24]);
        data.extend_from_slice(&7u32.to_le_bytes());
        data.extend_from_slice(&BLOCK_BASED_MAGIC.to_le_bytes());
        data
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
        let scan = scan("000012.sst", &table(data, ";04;"));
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
        let scan = scan("000013.sst", &table(data, ";04;"));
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
        let scan = scan("000014.sst", &table(data, ";04;"));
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
        let scan = scan("000015.sst", &table(data, ";04;"));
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

    /// The files of a store the `rocksdb` crate wrote with `configure`, holding `values`,
    /// flushed: each file's name and bytes.
    fn real_files(
        name: &str,
        configure: impl FnOnce(&mut rocksdb::Options),
        values: &[Vec<u8>],
    ) -> Vec<(String, Vec<u8>)> {
        let dir = std::env::temp_dir().join(format!(
            "upgrade-store-inspector-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        {
            let mut options = rocksdb::Options::default();
            options.create_if_missing(true);
            configure(&mut options);
            let db = rocksdb::DB::open(&options, &dir).unwrap();
            for (index, value) in values.iter().enumerate() {
                db.put(format!("key-{index:04}"), value).unwrap();
            }
            db.flush().unwrap();
        }
        let mut files = Vec::new();
        for entry in std::fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().into_string().unwrap();
            files.push((name, std::fs::read(entry.path()).unwrap()));
        }
        std::fs::remove_dir_all(&dir).unwrap();
        files.sort();
        files
    }

    /// A value whose LZ4 form cannot hold `marker` whole: the marker's prefix occurs first, so
    /// the compressor encodes the marker's own occurrence as a match.
    fn split_text(marker: &str) -> Vec<u8> {
        let mut value = marker.as_bytes()[..marker.len() - 4].to_vec();
        value.extend_from_slice(b"|");
        value.extend_from_slice(&text(marker));
        value
    }

    fn of_kind(files: &[(String, Vec<u8>)], kind: Kind) -> Vec<&(String, Vec<u8>)> {
        files
            .iter()
            .filter(|(name, _)| Kind::of(name) == kind)
            .collect()
    }

    #[test]
    fn blob_files_written_by_rocksdb_are_decoded() {
        use rocksdb::DBCompressionType;
        for (name, compression, code) in [
            ("blob-lz4", DBCompressionType::Lz4, LZ4_COMPRESSION),
            ("blob-none", DBCompressionType::None, NO_COMPRESSION),
        ] {
            let files = real_files(
                name,
                |options| {
                    options.set_enable_blob_files(true);
                    options.set_min_blob_size(0);
                    options.set_blob_compression_type(compression);
                },
                &[split_text(PRIVATE), split_text(CONTROL)],
            );
            let blobs = of_kind(&files, Kind::Blob);
            assert_eq!(blobs.len(), 1, "{name}");
            let (file, data) = blobs[0];
            let (read, values) = blob_values(data).unwrap();
            assert_eq!((read, values.len()), (code, 2), "{name}");
            if code == LZ4_COMPRESSION {
                assert!(
                    find(data, PRIVATE.as_bytes()).is_none(),
                    "{name}: stored whole"
                );
            }
            let scan = scan(file, data);
            assert_eq!(hit(&scan, "private-one", Kind::Blob), 1, "{name}");
            assert_eq!(hit(&scan, "control-one", Kind::Blob), 1, "{name}");
            assert_eq!(unscanned(&scan, Kind::Blob), 0, "{name}");
            if code == LZ4_COMPRESSION {
                // A value whose decoded size no longer matches its body is unscanned.
                let mut broken = data.clone();
                broken[values[0].0] ^= 0x01;
                let scan = self::scan(file, &broken);
                assert_eq!(
                    scan.kinds[&Kind::Blob].unscanned.get("blob-lz4"),
                    Some(&1),
                    "{name}"
                );
            }
        }
        let scan = scan("000032.blob", b"not a blob file at all");
        assert_eq!(unscanned(&scan, Kind::Blob), 1);
    }

    #[test]
    fn sst_files_are_unscanned_unless_their_compression_is_read() {
        use rocksdb::DBCompressionType;
        for (name, compression, readable) in [
            ("sst-lz4", DBCompressionType::Lz4, true),
            ("sst-none", DBCompressionType::None, true),
            ("sst-zstd", DBCompressionType::Zstd, false),
            ("sst-snappy", DBCompressionType::Snappy, false),
        ] {
            let values: Vec<Vec<u8>> = (0..64)
                .map(|index| {
                    let mut value = split_text(if index == 7 { PRIVATE } else { CONTROL });
                    value.extend_from_slice(format!("{index}").as_bytes());
                    value
                })
                .collect();
            let files = real_files(
                name,
                |options| options.set_compression_type(compression),
                &values,
            );
            let ssts = of_kind(&files, Kind::Sst);
            assert_eq!(ssts.len(), 1, "{name}");
            let (file, data) = ssts[0];
            assert_eq!(
                sst_compression(data),
                if readable {
                    Ok(())
                } else {
                    Err("sst-compression")
                },
                "{name}"
            );
            let scan = scan(file, data);
            if readable {
                assert_eq!(unscanned(&scan, Kind::Sst), 0, "{name}");
                assert_eq!(hit(&scan, "private-one", Kind::Sst), 1, "{name}");
            } else {
                assert_eq!(
                    scan.kinds[&Kind::Sst].unscanned.get("sst-compression"),
                    Some(&1),
                    "{name}"
                );
            }
        }
        assert_eq!(sst_compression(b"not an sst file"), Err("sst-format"));
    }

    #[test]
    fn a_stray_magic_outside_a_covered_span_needs_a_plausible_header() {
        for (descriptor, expected) in [(0x20u8, 1u64), (0x28, 0)] {
            let mut data = b"random bytes of a sealed value ".to_vec();
            data.extend_from_slice(&ZSTD_MAGIC);
            data.push(descriptor);
            data.extend_from_slice(&[0x5a; 24]);
            let scan = scan("000040.other", &data);
            assert_eq!(unscanned(&scan, Kind::Other), expected, "{descriptor:02x}");
        }
    }

    #[test]
    fn a_frame_past_the_depth_limit_is_unscanned() {
        let mut data = text(PRIVATE);
        for _ in 0..5 {
            data = frame(&data);
        }
        // zstd may keep the marker as a raw literal at every level, so only the count tells.
        let scan = scan("000041.other", &data);
        assert_eq!(scan.kinds[&Kind::Other].unscanned.get("depth"), Some(&1));
        let mut data = text(PRIVATE);
        for _ in 0..4 {
            data = frame(&data);
        }
        assert_eq!(
            unscanned(&self::scan("000042.other", &data), Kind::Other),
            0
        );
    }

    #[test]
    fn the_report_counts_files_by_kind_and_label() {
        let mut scan = RawScan::default();
        let decoder = Decoder::new().unwrap();
        let markers = markers();
        let sst = table(text(CONTROL), ";04;");
        scan.add(&decoder, &markers, "000001.sst", &sst);
        scan.add(&decoder, &markers, "000002.sst", &sst);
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
                2 * sst.len(),
                2 * sst.len() + 16
            )
        );
        assert!(!report.contains(CONTROL));
    }
}
