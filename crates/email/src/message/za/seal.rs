/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! A key account's message at rest (mail spec 5.1-5.3): the sealed blob
//! `0x01 || envelope || seal(DEK, aad_blob, raw)` and the stub, a metadata
//! row (`MetadataRow`) whose header section carries
//! `0x01 || envelope || seal_padded(DEK, aad_meta, full metadata row)` and
//! whose structure names nothing but the sealed blob (`stub_structure`).

use super::{AAD_MAIL_BLOB, AAD_MAIL_KEY, AAD_MAIL_META, MAIL_FORMAT_V1};
use crate::message::metadata::{
    MessageMetadata, MetadataRow, MetadataStructure, NewMetadata, PartEntry, PartFlags, PartInfo,
    PartKind, TransferEncoding,
};
use groupware::calendar::seal::{
    SealError, WRAP_MK, WRAP_PK, open_key_envelope, open_padded, open_pk_envelope,
    policy::POLICY_VERSION, seal_key_envelope, seal_padded, seal_pk_envelope,
};
use store::Deserialize;
use types::blob_hash::BlobHash;
use vault::{
    keys::{PUBLIC_KEY_LEN, Secret, WRAP_LEN, aad, open, seal},
    session::SessionKeys,
};
use zeroize::Zeroizing;

/// `za/v1|mail-key|<account id>`: the envelope.
pub fn mail_key_aad(account_id: u32) -> Vec<u8> {
    aad(AAD_MAIL_KEY, account_id)
}

/// `za/v1|mail-blob|<account id>`: the blob's body.
pub fn mail_blob_aad(account_id: u32) -> Vec<u8> {
    aad(AAD_MAIL_BLOB, account_id)
}

/// `za/v1|mail-meta|<account id>|<blob hash>`: the stub's bundle, bound to
/// the blob so a stub cannot be moved onto another message's blob.
pub fn mail_meta_aad(account_id: u32, blob_hash: &BlobHash) -> Vec<u8> {
    let mut out = aad(AAD_MAIL_META, account_id);
    out.push(b'|');
    out.extend_from_slice(blob_hash.as_slice());
    out
}

/// What a message's DEK is wrapped to (mail spec 3.2).
#[derive(Clone, Copy)]
pub enum MailWrap<'a> {
    /// `mk`: under the session's mail wrapping key (writes in a session).
    Session(&'a SessionKeys),
    /// `pk`: to the account's public key (delivery).
    Public(&'a [u8; PUBLIC_KEY_LEN]),
}

/// A fresh per-message DEK.
pub fn new_dek() -> Secret {
    Secret::random()
}

/// The envelope of mail spec 3.2: `mk` under the MWK, `pk` to the public key.
pub fn seal_mail_envelope(
    dek: &Secret,
    wrap: MailWrap<'_>,
    account_id: u32,
) -> Result<Vec<u8>, SealError> {
    let aad = mail_key_aad(account_id);
    match wrap {
        MailWrap::Session(keys) => Ok(seal_key_envelope(dek, keys.mwk(), &aad)),
        MailWrap::Public(public) => seal_pk_envelope(dek, public, &aad),
    }
}

/// The length of the envelope at the head of `bytes` (which starts at the
/// policy byte). A reader refuses any policy byte other than 1 and any wrap
/// byte other than 1 or 2 (mail spec 3.2).
pub fn envelope_len(bytes: &[u8]) -> Result<usize, SealError> {
    let len = match bytes {
        [POLICY_VERSION, WRAP_MK, ..] => 2 + WRAP_LEN,
        [POLICY_VERSION, WRAP_PK, ..] => 2 + PUBLIC_KEY_LEN + WRAP_LEN,
        [version, ..] if *version != POLICY_VERSION => return Err(SealError::Policy(*version)),
        _ => return Err(SealError::Format),
    };
    if bytes.len() < len {
        Err(SealError::Format)
    } else {
        Ok(len)
    }
}

/// Whether the envelope at the head of `bytes` is a `pk` wrap, opened with
/// the account's private key.
pub fn envelope_needs_private_key(bytes: &[u8]) -> Result<bool, SealError> {
    envelope_len(bytes).map(|_| matches!(bytes, [_, WRAP_PK, ..]))
}

/// Opens an envelope: `mk` with the session's MWK, `pk` with the account's
/// private key, which the caller unwraps only when this envelope needs it.
pub fn open_mail_envelope(
    envelope: &[u8],
    keys: &SessionKeys,
    private_key: Option<&Secret>,
    account_id: u32,
) -> Result<Secret, SealError> {
    let aad = mail_key_aad(account_id);
    if envelope_needs_private_key(envelope)? {
        let private_key = private_key.ok_or(SealError::Structure("private key"))?;
        open_pk_envelope(envelope, private_key, &aad)
    } else {
        open_key_envelope(envelope, keys.mwk(), &aad)
    }
}

/// The sealed blob (mail spec 5.1): `0x01 || envelope || seal(DEK,
/// aad_blob, raw)`. Nothing is padded.
pub fn seal_mail_blob(dek: &Secret, envelope: &[u8], account_id: u32, raw: &[u8]) -> Vec<u8> {
    let sealed = seal(dek, &mail_blob_aad(account_id), raw);
    let mut out = Vec::with_capacity(1 + envelope.len() + sealed.len());
    out.push(MAIL_FORMAT_V1);
    out.extend_from_slice(envelope);
    out.extend_from_slice(&sealed);
    out
}

/// Splits a sealed blob or a stub's bundle into its envelope and its sealed
/// part.
pub fn split_sealed(bytes: &[u8]) -> Result<(&[u8], &[u8]), SealError> {
    match bytes.split_first() {
        None => Err(SealError::NotSealed),
        Some((&MAIL_FORMAT_V1, rest)) => envelope_len(rest).map(|len| rest.split_at(len)),
        Some(_) => Err(SealError::Format),
    }
}

/// Opens a sealed blob into the raw message.
pub fn open_mail_blob(
    sealed: &[u8],
    keys: &SessionKeys,
    private_key: Option<&Secret>,
    account_id: u32,
) -> Result<Zeroizing<Vec<u8>>, SealError> {
    let (envelope, sealed) = split_sealed(sealed)?;
    let dek = open_mail_envelope(envelope, keys, private_key, account_id)?;
    open(&dek, &mail_blob_aad(account_id), sealed).map_err(|_| SealError::Aead)
}

/// The stub's structure (mail spec 5.2): the sealed blob's hash and one
/// opaque binary root part whose header block is the bundle (`bundle_len`
/// bytes, the row's header section) and whose body is the sealed blob
/// (`sealed_len` bytes). So upstream's size readers see the stored sizes
/// (`headers_len` is the bundle's, `blob_size` the sealed blob's), and the
/// row keeps upstream's invariant that the root part's body starts where
/// the header section ends. Nothing else: no envelope, header, address,
/// text, parameter, preview or string; the arrival time, the size and the
/// keywords live in `MessageData`, and the attachment keywords are not set
/// for a key account's message.
pub fn stub_structure(
    blob_hash: BlobHash,
    bundle_len: usize,
    sealed_len: usize,
) -> MessageMetadata {
    let offset_body = u32::try_from(bundle_len).unwrap_or(u32::MAX);
    let offset_end = u32::try_from(bundle_len.saturating_add(sealed_len)).unwrap_or(u32::MAX);
    MessageMetadata {
        blob_hash,
        blob_body_offset: 0,
        parts: vec![PartEntry {
            offset_header: 0,
            offset_body,
            offset_end,
            info: PartInfo::new(PartKind::Binary, TransferEncoding::None, PartFlags(0)),
            ..PartEntry::EMPTY
        }],
        ..Default::default()
    }
}

/// Seals the full metadata row of a message into a stub row (mail spec 5.2).
/// `full.metadata.blob_hash` is the sealed blob's hash, which the bundle's
/// associated data binds; `sealed_len` is the sealed blob's length. The
/// plaintext row is held in a `Zeroizing` buffer while it is sealed.
pub fn seal_stub(
    full: NewMetadata,
    dek: &Secret,
    envelope: &[u8],
    account_id: u32,
    sealed_len: usize,
) -> Result<Vec<u8>, SealError> {
    let blob_hash = full.metadata.blob_hash.clone();
    let plain = Zeroizing::new(full.encode().map_err(|_| SealError::Format)?);
    let sealed = seal_padded(dek, &mail_meta_aad(account_id, &blob_hash), &plain);
    let mut bundle = Vec::with_capacity(1 + envelope.len() + sealed.len());
    bundle.push(MAIL_FORMAT_V1);
    bundle.extend_from_slice(envelope);
    bundle.extend_from_slice(&sealed);
    MetadataRow::encode(stub_structure(blob_hash, bundle.len(), sealed_len), &bundle)
        .map_err(|_| SealError::Format)
}

/// Whether a row's header section is a stub's bundle: the format byte at its
/// head (mail spec 5.2). A reader applies it to a key account's rows only
/// (ruling R29): an ordinary message's header block can start with any byte.
pub fn is_stub_headers(raw_headers: &[u8]) -> bool {
    raw_headers.first() == Some(&MAIL_FORMAT_V1)
}

/// A stored row is a stub when its header section is a bundle
/// (`is_stub_headers`). The error is the row's own, which quotes nothing.
pub fn is_stub(row: &MetadataRow) -> trc::Result<bool> {
    row.raw_headers().map(|headers| is_stub_headers(&headers))
}

/// Opens a stub into the full metadata row. The opened row is decoded with
/// a checked access before it is used (a `pk` envelope can be sealed by
/// anyone holding the public key), and its blob hash must be the stub's.
/// Errors are `SealError`s, which quote nothing.
pub fn open_stub(
    stub: &MetadataRow,
    keys: &SessionKeys,
    private_key: Option<&Secret>,
    account_id: u32,
) -> Result<MetadataRow, SealError> {
    let headers = stub.raw_headers().map_err(|_| SealError::Format)?;
    if !is_stub_headers(&headers) {
        return Err(SealError::NotSealed);
    }
    let (envelope, bundle) = split_sealed(&headers)?;
    let dek = open_mail_envelope(envelope, keys, private_key, account_id)?;
    let blob_hash = stub.unarchive().map_err(|_| SealError::Format)?.blob_hash();
    let plain = open_padded(&dek, &mail_meta_aad(account_id, &blob_hash), bundle)?;
    let row = decode_row(&plain)?;
    if row.unarchive().map_err(|_| SealError::Format)?.blob_hash() != blob_hash {
        return Err(SealError::Format);
    }
    Ok(row)
}

/// A checked decode of an opened row: the structure is validated with
/// rkyv's checked access before the row (read unchecked from then on) is
/// built, and its header section must decode. Errors carry no bytes.
fn decode_row(plain: &[u8]) -> Result<MetadataRow, SealError> {
    MetadataStructure::deserialize(plain)
        .map_err(|_| SealError::Format)?
        .archive()
        .unarchive_untrusted::<MessageMetadata>()
        .map_err(|_| SealError::Format)?;
    let row = MetadataRow::deserialize(plain).map_err(|_| SealError::Format)?;
    row.raw_headers().map_err(|_| SealError::Format)?;
    Ok(row)
}

/// Whether a stub's envelope is a `pk` wrap. `SealError::NotSealed` for a
/// plaintext row, as `open_stub` reports it.
pub fn stub_needs_private_key(stub: &MetadataRow) -> Result<bool, SealError> {
    let headers = stub.raw_headers().map_err(|_| SealError::Format)?;
    if !is_stub_headers(&headers) {
        return Err(SealError::NotSealed);
    }
    split_sealed(&headers).and_then(|(envelope, _)| envelope_needs_private_key(envelope))
}

/// Whether a sealed blob's envelope is a `pk` wrap.
pub fn blob_needs_private_key(sealed: &[u8]) -> Result<bool, SealError> {
    split_sealed(sealed).and_then(|(envelope, _)| envelope_needs_private_key(envelope))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::metadata::{ExtraHeaders, HeaderId};
    use groupware::calendar::seal::PAD;
    use mail_parser::MessageParser;
    use vault::keys::{NONCE_LEN, TAG_LEN, generate_keypair};

    const SAMPLE: &[u8] = b"From: alice@example.com\r\nSubject: x\r\nContent-Type: multipart/mixed; boundary=\"b\"\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\nbody canary\r\n--b\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"a.bin\"\r\n\r\nattachment canary\r\n--b--\r\n";
    const SEALED_LEN: usize = 1000;

    /// The full metadata of a delivery of `SAMPLE`: a root multipart holding
    /// a text part and a binary attachment part, `Delivered-To` prepended.
    fn sample_metadata(blob_hash: BlobHash) -> NewMetadata {
        let message = MessageParser::new().parse(SAMPLE).unwrap();
        let mut extra = ExtraHeaders::default();
        extra.push(HeaderId::DELIVERED_TO, "x@example.com");
        let full = MessageMetadata::build(&message, &extra, blob_hash);
        assert_eq!(full.metadata.parts.len(), 3);
        assert!(full.has_attachments);
        full
    }

    /// The structure and the header section of a row, compared exactly.
    fn row_contents(row: &MetadataRow) -> (String, Vec<u8>) {
        let structure =
            rkyv::deserialize::<MessageMetadata, rkyv::rancor::Error>(row.unarchive().unwrap())
                .unwrap();
        (
            format!("{structure:?}"),
            row.raw_headers().unwrap().into_owned(),
        )
    }

    fn row(bytes: &[u8]) -> MetadataRow {
        MetadataRow::deserialize(bytes).unwrap()
    }

    /// A stub of `SAMPLE` under `wrap`, with its envelope length.
    fn sample_stub(wrap: MailWrap<'_>, hash: BlobHash) -> (Vec<u8>, usize) {
        let dek = new_dek();
        let envelope = seal_mail_envelope(&dek, wrap, 7).unwrap();
        (
            seal_stub(sample_metadata(hash), &dek, &envelope, 7, SEALED_LEN).unwrap(),
            envelope.len(),
        )
    }

    /// The stub's bundle moved under another structure (as a stored row).
    fn restructured(stub: &[u8], hash: BlobHash) -> Vec<u8> {
        let bundle = row(stub).raw_headers().unwrap().into_owned();
        MetadataRow::encode(stub_structure(hash, bundle.len(), SEALED_LEN), &bundle).unwrap()
    }

    /// A stub whose bundle is `bundle` (a crafted or tampered one).
    fn with_bundle(bundle: &[u8]) -> Vec<u8> {
        MetadataRow::encode(
            stub_structure(BlobHash::generate(b"a"), bundle.len(), SEALED_LEN),
            bundle,
        )
        .unwrap()
    }

    #[test]
    fn a_blob_round_trips_under_both_wraps_and_binds_the_account() {
        let keys = SessionKeys::new(7, 1, Secret::random());
        let (public, private) = generate_keypair();
        for wrap in [MailWrap::Session(&keys), MailWrap::Public(&public)] {
            let dek = new_dek();
            let envelope = seal_mail_envelope(&dek, wrap, 7).unwrap();
            let sealed = seal_mail_blob(&dek, &envelope, 7, b"raw message");
            assert_eq!(sealed[0], MAIL_FORMAT_V1);
            assert_eq!(envelope_len(&sealed[1..]).unwrap(), envelope.len());
            let opened = open_mail_blob(&sealed, &keys, Some(&private), 7).unwrap();
            assert_eq!(opened.as_slice(), b"raw message");
            assert!(matches!(
                open_mail_blob(&sealed, &keys, Some(&private), 8),
                Err(SealError::Aead)
            ));
            let mut tampered = sealed.clone();
            *tampered.last_mut().unwrap() ^= 1;
            assert!(matches!(
                open_mail_blob(&tampered, &keys, Some(&private), 7),
                Err(SealError::Aead)
            ));
        }
        let dek = new_dek();
        let pk_sealed = seal_mail_blob(
            &dek,
            &seal_mail_envelope(&dek, MailWrap::Public(&public), 7).unwrap(),
            7,
            b"x",
        );
        assert!(blob_needs_private_key(&pk_sealed).unwrap());
        assert!(matches!(
            open_mail_blob(&pk_sealed, &keys, None, 7),
            Err(SealError::Structure("private key"))
        ));
        let other = SessionKeys::new(7, 1, Secret::random());
        let mk_sealed = seal_mail_blob(
            &dek,
            &seal_mail_envelope(&dek, MailWrap::Session(&keys), 7).unwrap(),
            7,
            b"x",
        );
        assert!(!blob_needs_private_key(&mk_sealed).unwrap());
        assert!(matches!(
            open_mail_blob(&mk_sealed, &other, None, 7),
            Err(SealError::Aead)
        ));
    }

    #[test]
    fn a_stub_carries_only_the_visible_fields_and_round_trips() {
        let keys = SessionKeys::new(7, 1, Secret::random());
        let hash = BlobHash::generate(b"sealed bytes");
        let (stub, envelope_len) = sample_stub(MailWrap::Session(&keys), hash.clone());
        let stored = row(&stub);
        assert!(is_stub(&stored).unwrap());

        // The structure names the sealed blob and nothing else.
        let structure = stored.unarchive().unwrap();
        let bundle = stored.raw_headers().unwrap().into_owned();
        assert_eq!(bundle[0], MAIL_FORMAT_V1);
        assert_eq!(structure.blob_hash(), hash);
        assert_eq!(structure.blob_body_offset(), 0);
        assert_eq!(structure.headers_len(), bundle.len());
        assert_eq!(structure.blob_size(), SEALED_LEN);
        assert_eq!(structure.size(), bundle.len() + SEALED_LEN);
        assert!(structure.stored_preview().is_none());
        assert!(structure.messages.is_empty());
        assert_eq!(structure.parts.len(), 1);
        assert_eq!(structure.parts().next().unwrap().kind(), PartKind::Binary);
        assert!(
            structure.headers.is_empty()
                && structure.ids.is_empty()
                && structure.addresses.is_empty()
                && structure.texts.is_empty()
                && structure.params.is_empty()
                && structure.strings.is_empty()
        );
        assert!(structure.root().envelope().subject().is_none());
        // The bundle is padded.
        assert_eq!(
            (bundle.len() - 1 - envelope_len - NONCE_LEN - TAG_LEN) % PAD,
            0
        );

        // Opened, it is the full row: the same structure and header section.
        let full = sample_metadata(hash);
        let full = row(&full.encode().unwrap());
        assert!(!is_stub(&full).unwrap());
        let opened = open_stub(&stored, &keys, None, 7).unwrap();
        assert_eq!(row_contents(&opened), row_contents(&full));
        assert!(!is_stub(&opened).unwrap());
    }

    #[test]
    fn a_stub_sealed_to_the_public_key_needs_the_private_key() {
        let keys = SessionKeys::new(7, 1, Secret::random());
        let (public, private) = generate_keypair();
        let hash = BlobHash::generate(b"sealed bytes");
        let (stub, _) = sample_stub(MailWrap::Public(&public), hash.clone());
        let stub = row(&stub);
        assert!(stub_needs_private_key(&stub).unwrap());
        assert!(matches!(
            open_stub(&stub, &keys, None, 7),
            Err(SealError::Structure("private key"))
        ));
        let opened = open_stub(&stub, &keys, Some(&private), 7).unwrap();
        assert_eq!(
            row_contents(&opened),
            row_contents(&row(&sample_metadata(hash.clone()).encode().unwrap()))
        );
        let (stub, _) = sample_stub(MailWrap::Session(&keys), hash);
        assert!(!stub_needs_private_key(&row(&stub)).unwrap());
    }

    #[test]
    fn a_stub_refuses_a_moved_bundle_a_bad_policy_and_an_unknown_wrap() {
        let keys = SessionKeys::new(7, 1, Secret::random());
        let (stub, _) = sample_stub(MailWrap::Session(&keys), BlobHash::generate(b"a"));
        assert!(
            matches!(
                open_stub(
                    &row(&restructured(&stub, BlobHash::generate(b"b"))),
                    &keys,
                    None,
                    7
                ),
                Err(SealError::Aead)
            ),
            "a bundle moved to another blob"
        );
        assert!(
            matches!(open_stub(&row(&stub), &keys, None, 8), Err(SealError::Aead)),
            "an envelope moved to another account"
        );
        let bundle = row(&stub).raw_headers().unwrap().into_owned();
        let mut tampered = bundle.clone();
        *tampered.last_mut().unwrap() ^= 1;
        assert!(matches!(
            open_stub(&row(&restructured_bundle(&tampered)), &keys, None, 7),
            Err(SealError::Aead)
        ));
        let mut policy = bundle.clone();
        policy[1] = 2;
        assert!(matches!(
            open_stub(&row(&restructured_bundle(&policy)), &keys, None, 7),
            Err(SealError::Policy(2))
        ));
        let mut wrap = bundle;
        wrap[2] = 9;
        assert!(matches!(
            open_stub(&row(&restructured_bundle(&wrap)), &keys, None, 7),
            Err(SealError::Format)
        ));
    }

    /// `bundle` under the structure of a stub of blob `a` (as the stubs of
    /// these tests are sealed).
    fn restructured_bundle(bundle: &[u8]) -> Vec<u8> {
        MetadataRow::encode(
            stub_structure(BlobHash::generate(b"a"), bundle.len(), SEALED_LEN),
            bundle,
        )
        .unwrap()
    }

    #[test]
    fn a_plaintext_row_is_not_a_stub() {
        let keys = SessionKeys::new(7, 1, Secret::random());
        let full = row(&sample_metadata(BlobHash::generate(b"a")).encode().unwrap());
        assert!(!is_stub(&full).unwrap());
        assert!(matches!(
            open_stub(&full, &keys, None, 7),
            Err(SealError::NotSealed)
        ));
        assert!(matches!(
            stub_needs_private_key(&full),
            Err(SealError::NotSealed)
        ));
        let crafted = row(&with_bundle(&[MAIL_FORMAT_V1, 1, 1]));
        assert!(
            is_stub(&crafted).unwrap(),
            "a header section starting with the format byte reads as a stub"
        );
        assert!(matches!(
            open_stub(&crafted, &keys, None, 7),
            Err(SealError::Format)
        ));
        // A `pk` envelope one byte short of its length.
        let mut truncated = vec![MAIL_FORMAT_V1, POLICY_VERSION, WRAP_PK];
        truncated.resize(truncated.len() + PUBLIC_KEY_LEN + WRAP_LEN - 1, 0);
        assert!(matches!(
            open_stub(&row(&with_bundle(&truncated)), &keys, None, 7),
            Err(SealError::Format)
        ));
    }

    /// An opened bundle is decoded with a checked access: a `pk` envelope
    /// can be sealed by anyone holding the public key, so the plaintext it
    /// carries is not trusted.
    #[test]
    fn a_forged_bundle_does_not_open_as_a_row() {
        let keys = SessionKeys::new(7, 1, Secret::random());
        let (public, private) = generate_keypair();
        let hash = BlobHash::generate(b"a");
        let dek = new_dek();
        let envelope = seal_mail_envelope(&dek, MailWrap::Public(&public), 7).unwrap();
        for plain in [
            b"not a row".to_vec(),
            // A structure whose trailer claims more bytes than it holds.
            [vec![0u8; 8], 64u32.to_le_bytes().to_vec(), vec![0x80]].concat(),
        ] {
            let sealed = seal_padded(&dek, &mail_meta_aad(7, &hash), &plain);
            let bundle = [vec![MAIL_FORMAT_V1], envelope.clone(), sealed].concat();
            let stub = MetadataRow::encode(stub_structure(hash.clone(), bundle.len(), 1), &bundle)
                .unwrap();
            assert!(matches!(
                open_stub(&row(&stub), &keys, Some(&private), 7),
                Err(SealError::Format)
            ));
        }
        // A well-formed row of another blob.
        let other = sample_metadata(BlobHash::generate(b"b")).encode().unwrap();
        let sealed = seal_padded(&dek, &mail_meta_aad(7, &hash), &other);
        let bundle = [vec![MAIL_FORMAT_V1], envelope, sealed].concat();
        let stub = MetadataRow::encode(stub_structure(hash, bundle.len(), 1), &bundle).unwrap();
        assert!(matches!(
            open_stub(&row(&stub), &keys, Some(&private), 7),
            Err(SealError::Format)
        ));
    }

    /// The 1.2.3 upgrade's persisted-encoding check: a stub and a sealed blob
    /// of `SAMPLE` as the released fork (fork-v0.4.0-beta.1, `adb417777`)
    /// stored them (captured by running the released code), under the session key of a fixed MK, open at HEAD to the
    /// full row and the raw message. The stub's header section is compressed
    /// with zstd, so the check decodes the released bytes and does not
    /// re-encode them.
    #[test]
    fn released_stub_and_blob_open() {
        fn unhex(text: &str) -> Vec<u8> {
            (0..text.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
                .collect()
        }
        let keys = SessionKeys::new(7, 1, Secret::from_bytes([0x4D; 32]));
        let hash = BlobHash::generate(b"released sealed bytes");
        let stored = row(&unhex(RELEASED_STUB));
        assert!(is_stub(&stored).unwrap());
        let opened = open_stub(&stored, &keys, None, 7).unwrap();
        let full = row(&sample_metadata(hash).encode().unwrap());
        assert_eq!(row_contents(&opened), row_contents(&full));
        let blob = open_mail_blob(&unhex(RELEASED_BLOB), &keys, None, 7).unwrap();
        assert_eq!(blob.as_slice(), SAMPLE);
        // Another account's key does not open either.
        assert!(open_stub(&stored, &keys, None, 8).is_err());
    }

    const RELEASED_STUB: &str = concat!(
        "00000000730400005b08000000000000000000000000000000000000000000000000000000000000ffff00000000ffff",
        "00000000000000000000ffff00000000ffff00000000000000000000ffff00000000ffff00000000ffff00000000ffff",
        "00000000ffffffffffff000000023484624486298d67b34cfcdb2ac6122f144bb987ca76464dd1958807cbe7bfce0000",
        "000000000000ffff68ffffff0000000060ffffff01000000c6ffffff00000000beffffff00000000b6ffffff00000000",
        "aeffffff00000000a6ffffff00000000ffffffffffffffffea57c453a00101013c3166d12099059dcdffae6704825a12",
        "30ac6e915dbe7ccc6d9b4fb2ff5309c4ff089377ca8bb6f3e0b54d38cef49e5ec675683082880a586e8cbe981e3b870d",
        "b06b7ac9bf9c07f46644b61371947402e7b7a25091ee626bfae84c9bcd1653011b78639431ddcd1b3e815607fd890d30",
        "fa4bf73c8fd40cea5f6af8dd6ed852da1aaba77b4f911bbc540b8109b89f3f561e06ffa197fe6de4edb64d55402cbc18",
        "e597eee90a13b58a6fe5b6f78ac731736774a394306422e7b94afa7b8d2a6c585a6bc6b9bca4ca78d9ba58587d63a880",
        "6ed894ab117c47e76a745721618647fefef65712bbb367d4e51fef1344a9160dea68f9d074dae02f2e0d1cfa5da1edfa",
        "d53bee07312bdd7cabaf516b39dc60615ebdffbf903a78cc1bf05443235518c985cb8895e1933867a446c5f02f7353a7",
        "11cdd7ceccc9c92ea503edb6cc5f39206d52b21ca0e825c37eb38e5e11128eb5e5e79279750b43a07de2d96b0d7cda96",
        "b5a023a2f9954fe201a98767d752f912e1604f34287ce0c31995de744439dbfb1701091149009494b15defd30deeca9d",
        "ebfe30dfd0de9cca5b336fd4e04d165e628f4511f5b36b16ede63717f8cefb195919c246c4bbfa1862dec7883f67b94a",
        "af98449765c24567ce7f0aa9a4b0486a307fb542678075299ab23d1fbbbcc55d42d76e5cdc7245b2728edd727ea1f656",
        "2e3f58189446a46b59f9c3f5aa9fb94b3f4bb58b98b57577c58a83080d487aa8199b1fa5a7e1df753be1441a119d8d1f",
        "b6c1170354696fb849fbd301f838d6afc3cc6ad34162fc58c3084fb0d5fa377000978a37c57c9753402bef33a2c7f62f",
        "14ee7adfabd3dd5ebd7a943e1a4a1685502f88bedff2c70aceb1b9b6221b48ed99aa76a041fb2609f47309abe4c96832",
        "f55c960a9714f3badfe62d9d44f5f7fabfebfc2d0f20362710c1797040088fe29fed3a72c1aeb205fcd419a7d5d588c6",
        "47850d91bded02cdf3a9d8e57c98466530d671d3b79efad9058046cd88474d3ebddbb07404bf97acf02197e104fd725d",
        "04e136118d9f4a0fa37ea1694ef050f15f9607b778da1dbe9fa3e51af6aefb38832a01d82bb54587e32c18eefd5c6903",
        "86f763f8edb02a24f59c10b6293ba879db2055930aae344b32e5662083ef53a3067d29164017c3e7dc23b757f6327c11",
        "0ba6ec117459fc81cf3895c097226286ba1cfddd91007b506b1aff07989741e50b9099f6c29ad50115f39100687d3d36",
        "2175a5f83b773a0eb7681f17624c2797302d082855250dd3e0fc73d1eada0d400e10389c3576589b6201a946cb05adbf",
        "4d9d4084b7667b105b57ed01ec3aed22fc3b7ecf00242253346ffc99c5b88c42e9dda17ab894dda2e0ea74ece9a29a48",
        "e37d5ecb28dd5e8422af5296b6016cf267909c80a432707b57db9d90ce91948f1d4b9875c289693ea09bc329dd52abfc",
        "3c0afa96dd8a7516a05dd4fe34bc8f700fa2429035d2e86cd89a526dbde9d119aa3d2a933154a500587b331733770192",
        "dad775a71b1b3cfca60ebd2d6377b259d6c58c94045e4c71463129e11095c6f878f9831fd51054d665c21a181912715a",
        "111da0946151d2a61cfc458ec76d85a2dd00000080",
    );
    const RELEASED_BLOB: &str = concat!(
        "0101013c3166d12099059dcdffae6704825a1230ac6e915dbe7ccc6d9b4fb2ff5309c4ff089377ca8bb6f3e0b54d38ce",
        "f49e5ec675683082880a586e8cbe981e3b870db06b7ac9bf9c07f482ee7e2fe3e496c26aea9adabacd3d61cd2cb21b07",
        "3c43657f12ac1006cfbb1edde7efe5403257de7060a4e0e1b420416c044f306bdc8ad72aae2e1beaef460e6039116dd7",
        "8128c5fd85a30b553ee972f5e4c0079a6cd9a903b3728bbcb5031da8a16fe5c7da69ccb5bc013abf01e69a58fe2ca258",
        "133b3a9f1fb1b2c54d6284d6d855044cb70035da44fe2222f261a10b7b8e85b9ebc45cb3d6a0071f53ce6ae6820f94ac",
        "51992cb88da498c710f8d7870fdaba0ddb25eef3ad5789fbe8b1ecf24453ef565430d5a40fcfc810cf147cf38baf8914",
        "02b047dd06fecc9297c4a41055d471d414aa3fd2d807015f27948497343c74f1deee65959930c7e713e21f9c91ed708b",
        "e037c4071c07c93d53916a7ba717e1e0b72c5e6f6bb98fc94ddacd6007a8523169",
    );
}
