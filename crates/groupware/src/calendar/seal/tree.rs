/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! Per-component removal bundles (spec 6, 7.1).
//!
//! Every property and parameter the policy does not list as visible is moved
//! out of its component into one encrypted bundle, carried as the
//! component's last entry (`X-ZA-SEALED`). Unsealing puts every removed item
//! back at its original index.

use super::policy::{POLICY_VERSION, is_visible_entry, is_visible_parameter};
use base64::{Engine, engine::general_purpose::STANDARD};
use calcard::icalendar::{
    ICalendar, ICalendarComponent, ICalendarEntry, ICalendarParameter, ICalendarProperty,
    ICalendarValue,
};
use std::borrow::Cow;
use vault::keys::{
    PUBLIC_KEY_LEN, Secret, WRAP_LEN, aad, open, pk_unwrap, pk_wrap, seal, unwrap_key, wrap_key,
};
use zeroize::{Zeroize, Zeroizing};

pub const SEALED_PROP: &str = "X-ZA-SEALED";
pub const KEY_PROP: &str = "X-ZA-KEY";
pub const EXTRA_PROP: &str = "X-ZA-EXTRA";
pub const FORMAT_V1: u8 = 1;
/// Format of an `X-ZA-EXTRA` bundle that carries token pairs (invitations
/// spec 9). Its associated data ends with `|` and this byte, so a flipped
/// format byte fails authentication instead of decoding one plaintext
/// struct as the other.
pub(crate) const FORMAT_V2: u8 = 2;
/// Wrap type `mk` (spec 7.1): the DEK wrapped under one of the account's
/// wrapping keys (the event wrapping key, or the mail wrapping key of mail
/// spec 3.2).
pub const WRAP_MK: u8 = 1;
/// Wrap type `pk` (invitations spec 3.1): the DEK wrapped to a recipient's
/// X25519 public key. Opened by the drain and by a mail session holding the
/// owner's keys (invariant 11 as amended by the mail spec, section 12).
pub const WRAP_PK: u8 = 2;
pub const PAD: usize = 256;

/// One component's removals. Entry indices refer to the original entry list;
/// parameter indices to the original parameter list of that entry.
#[derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize, Debug, Clone, PartialEq)]
pub struct Removals {
    pub entries: Vec<RemovedEntry>,
    pub params: Vec<RemovedParam>,
}

#[derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize, Debug, Clone, PartialEq)]
pub struct RemovedEntry {
    pub index: u32,
    pub entry: ICalendarEntry,
}

#[derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize, Debug, Clone, PartialEq)]
pub struct RemovedParam {
    pub entry_index: u32,
    pub param_index: u32,
    pub param: ICalendarParameter,
}

/// Carries no content, key or ciphertext: safe to log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SealError {
    /// No key envelope on an object that must have one.
    NotSealed,
    /// Already sealed where plaintext was expected, or an unexpected layout.
    Structure(&'static str),
    Format,
    Decode,
    Aead,
    Policy(u8),
}

impl std::fmt::Display for SealError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SealError::NotSealed => f.write_str("object is not sealed"),
            SealError::Structure(what) => write!(f, "unexpected structure: {what}"),
            SealError::Format => f.write_str("invalid bundle format"),
            SealError::Decode => f.write_str("invalid bundle encoding"),
            SealError::Aead => f.write_str("bundle authentication failed"),
            SealError::Policy(v) => write!(f, "unknown policy version {v}"),
        }
    }
}

impl std::error::Error for SealError {}

/// Spec 10: a logged error naming the object, never its content.
pub fn seal_error(err: SealError, account_id: u32, document_id: u32) -> trc::Error {
    trc::StoreEvent::DataCorruption
        .into_err()
        .details(format!("zero-access sealing error: {err}"))
        .account_id(account_id)
        .document_id(document_id)
        .caused_by(trc::location!())
}

/// `za/v1|tree|<account>|<scope>|<component index>|<policy>`
pub fn tree_aad(account_id: u32, scope: &str, component_index: usize) -> Vec<u8> {
    let mut out = aad("tree", account_id);
    out.push(b'|');
    out.extend_from_slice(scope.as_bytes());
    out.push(b'|');
    out.extend_from_slice(&(component_index as u32).to_be_bytes());
    out.push(b'|');
    out.push(POLICY_VERSION);
    out
}

pub fn is_carrier(entry: &ICalendarEntry, name: &str) -> bool {
    matches!(&entry.name, ICalendarProperty::Other(n) if n.eq_ignore_ascii_case(name))
}

pub fn text_entry(name: &str, text: String) -> ICalendarEntry {
    ICalendarEntry {
        name: ICalendarProperty::Other(name.to_string()),
        params: Vec::new(),
        values: [ICalendarValue::Text(text)].into(),
    }
}

pub fn entry_text(entry: &ICalendarEntry) -> Option<&str> {
    match entry.values.first() {
        Some(ICalendarValue::Text(text)) => Some(text.as_str()),
        _ => None,
    }
}

/// True if any component carries an `X-ZA-*` property, ours or a client's.
pub fn tree_has_carriers(ical: &ICalendar) -> bool {
    ical.components
        .iter()
        .any(|c| c.entries.iter().any(is_za_entry))
}

fn is_za_entry(entry: &ICalendarEntry) -> bool {
    matches!(&entry.name, ICalendarProperty::Other(n)
        if n.len() > 5 && n.as_bytes()[..5].eq_ignore_ascii_case(b"X-ZA-"))
}

/// No `X-ZA-*` name is visible under the policy, so once a caller has removed
/// its own envelope carriers (an event root's key envelope and extra bundle),
/// the only `X-ZA-*` entry a sealed tree may hold is each component's
/// trailing `X-ZA-SEALED`. Anything else is a moved or reordered carrier.
pub(super) fn has_stray_carriers(ical: &ICalendar) -> bool {
    ical.components.iter().any(|component| {
        let entries = match component.entries.split_last() {
            Some((last, rest)) if is_carrier(last, SEALED_PROP) => rest,
            _ => component.entries.as_slice(),
        };
        entries.iter().any(is_za_entry)
    })
}

/// Structural validation only; authentication remains mandatory when opening.
pub(super) fn validate_bundle_carrier(
    entry: &ICalendarEntry,
    formats: &[u8],
) -> Result<(), SealError> {
    let [ICalendarValue::Text(text)] = entry.values.as_slice() else {
        return Err(SealError::Format);
    };
    if !entry.params.is_empty() {
        return Err(SealError::Format);
    }
    let raw = STANDARD.decode(text).map_err(|_| SealError::Decode)?;
    if raw.len() < 1 + 24 + 16 + PAD
        || !formats.contains(&raw[0])
        || (raw.len() - 1 - 24 - 16) % PAD != 0
    {
        return Err(SealError::Format);
    }
    Ok(())
}

/// A key envelope: `policy version || wrap type || wrapped DEK`, the DEK
/// wrapped under `wrapping`, the account's event wrapping key (spec 7.1,
/// 7.2) or its mail wrapping key (mail spec 3.2).
pub fn seal_key_envelope(dek: &Secret, wrapping: &Secret, aad: &[u8]) -> Vec<u8> {
    let mut envelope = vec![POLICY_VERSION, WRAP_MK];
    envelope.extend_from_slice(&wrap_key(dek, wrapping, aad));
    envelope
}

/// Opens a key envelope written by `seal_key_envelope`.
pub fn open_key_envelope(
    envelope: &[u8],
    wrapping: &Secret,
    aad: &[u8],
) -> Result<Secret, SealError> {
    match envelope {
        [POLICY_VERSION, WRAP_MK, wrapped @ ..] => {
            unwrap_key(wrapped, wrapping, aad).map_err(|_| SealError::Aead)
        }
        [version, ..] if *version != POLICY_VERSION => Err(SealError::Policy(*version)),
        _ => Err(SealError::Format),
    }
}

/// A `pk` key envelope: `policy version || 0x02 || E (32) || wrapped DEK
/// (72)` (invitations spec 3.1, 9).
pub fn seal_pk_envelope(
    dek: &Secret,
    recipient_public: &[u8; PUBLIC_KEY_LEN],
    aad: &[u8],
) -> Result<Vec<u8>, SealError> {
    let (ephemeral, wrapped) = pk_wrap(dek, recipient_public, aad)
        .map_err(|_| SealError::Structure("recipient public key"))?;
    let mut envelope = Vec::with_capacity(2 + PUBLIC_KEY_LEN + WRAP_LEN);
    envelope.extend_from_slice(&[POLICY_VERSION, WRAP_PK]);
    envelope.extend_from_slice(&ephemeral);
    envelope.extend_from_slice(&wrapped);
    Ok(envelope)
}

/// Opens a `seal_pk_envelope` with the recipient's private key.
pub fn open_pk_envelope(
    envelope: &[u8],
    private_key: &Secret,
    aad: &[u8],
) -> Result<Secret, SealError> {
    match envelope {
        [POLICY_VERSION, WRAP_PK, rest @ ..] if rest.len() == PUBLIC_KEY_LEN + WRAP_LEN => {
            let (ephemeral, wrapped) = rest.split_at(PUBLIC_KEY_LEN);
            let ephemeral: [u8; PUBLIC_KEY_LEN] =
                ephemeral.try_into().map_err(|_| SealError::Format)?;
            pk_unwrap(&ephemeral, wrapped, private_key, aad).map_err(|_| SealError::Aead)
        }
        [version, ..] if *version != POLICY_VERSION => Err(SealError::Policy(*version)),
        _ => Err(SealError::Format),
    }
}

/// The associated data a bundle of `format` is sealed under.
fn format_aad(format: u8, aad: &[u8]) -> Cow<'_, [u8]> {
    if format == FORMAT_V1 {
        Cow::Borrowed(aad)
    } else {
        // The `|<format>` suffix follows the unescaped UID field, so a format 1
        // AAD for UID `X|\x02` equals a format 2 AAD for UID `X`; harmless, because
        // the DEK is reachable only through the UID-bound key envelope, which
        // carries no such suffix.
        let mut out = Vec::with_capacity(aad.len() + 2);
        out.extend_from_slice(aad);
        out.push(b'|');
        out.push(format);
        Cow::Owned(out)
    }
}

/// Length prefix, zero padding to 256 bytes, XChaCha20-Poly1305, base64 of
/// `format || nonce || ciphertext`.
pub fn seal_bytes(dek: &Secret, aad: &[u8], plaintext: &[u8]) -> String {
    seal_bytes_as(FORMAT_V1, dek, aad, plaintext)
}

/// `seal_bytes` with an explicit format byte (`FORMAT_V1` or `FORMAT_V2`).
pub(super) fn seal_bytes_as(format: u8, dek: &Secret, aad: &[u8], plaintext: &[u8]) -> String {
    let sealed = seal_padded(dek, &format_aad(format, aad), plaintext);
    let mut out = Vec::with_capacity(1 + sealed.len());
    out.push(format);
    out.extend_from_slice(&sealed);
    STANDARD.encode(out)
}

/// The raw core of `seal_bytes`: u32 LE length prefix, the plaintext, zero
/// padding to a multiple of `PAD`, then `seal` (`nonce || ciphertext`). No
/// format byte, no base64.
pub fn seal_padded(dek: &Secret, aad: &[u8], plaintext: &[u8]) -> Vec<u8> {
    // Capacity covers the padding, so `resize` never reallocates a copy.
    let mut padded = Zeroizing::new(Vec::with_capacity(4 + plaintext.len() + PAD));
    padded.extend_from_slice(&(plaintext.len() as u32).to_le_bytes());
    padded.extend_from_slice(plaintext);
    let target = padded.len().div_ceil(PAD) * PAD;
    padded.resize(target, 0);
    seal(dek, aad, &padded)
}

/// Opens a `seal_padded` buffer: `SealError::Aead` when it does not
/// authenticate, `SealError::Format` when the length prefix is missing or
/// longer than what follows it.
pub fn open_padded(
    dek: &Secret,
    aad: &[u8],
    sealed: &[u8],
) -> Result<Zeroizing<Vec<u8>>, SealError> {
    let padded = open(dek, aad, sealed).map_err(|_| SealError::Aead)?;
    let len = padded
        .get(..4)
        .and_then(|b| <[u8; 4]>::try_from(b).ok())
        .map(|b| u32::from_le_bytes(b) as usize)
        .ok_or(SealError::Format)?;
    padded
        .get(4..)
        .and_then(|rest| rest.get(..len))
        .map(|s| Zeroizing::new(s.to_vec()))
        .ok_or(SealError::Format)
}

/// Opens a format 1 bundle.
pub fn open_bytes(dek: &Secret, aad: &[u8], text: &str) -> Result<Zeroizing<Vec<u8>>, SealError> {
    open_bytes_as(&[FORMAT_V1], dek, aad, text).map(|(_, plain)| plain)
}

/// Opens a bundle whose format byte is one of `formats`; returns that byte
/// and the plaintext.
pub(super) fn open_bytes_as(
    formats: &[u8],
    dek: &Secret,
    aad: &[u8],
    text: &str,
) -> Result<(u8, Zeroizing<Vec<u8>>), SealError> {
    let raw = STANDARD
        .decode(text.trim())
        .map_err(|_| SealError::Decode)?;
    let Some((&format, sealed)) = raw
        .split_first()
        .filter(|(format, _)| formats.contains(*format))
    else {
        return Err(SealError::Format);
    };
    open_padded(dek, &format_aad(format, aad), sealed).map(|plain| (format, plain))
}

/// A checked rkyv decode of opened plaintext. rkyv validates alignment and
/// decrypted bytes carry no guarantee, so they are copied into an aligned
/// buffer first; the copy is zeroed after decoding.
pub fn decode_archive<T>(plain: &[u8]) -> Result<T, SealError>
where
    T: rkyv::Archive,
    T::Archived: for<'a> rkyv::bytecheck::CheckBytes<rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>>
        + rkyv::Deserialize<T, rkyv::api::high::HighDeserializer<rkyv::rancor::Error>>,
{
    let mut aligned = rkyv::util::AlignedVec::<16>::with_capacity(plain.len());
    aligned.extend_from_slice(plain);
    let decoded =
        rkyv::from_bytes::<T, rkyv::rancor::Error>(&aligned).map_err(|_| SealError::Format);
    aligned.as_mut_slice().zeroize();
    decoded
}

/// `open_bytes`, then `decode_archive`.
pub(super) fn open_archive<T>(dek: &Secret, aad: &[u8], text: &str) -> Result<T, SealError>
where
    T: rkyv::Archive,
    T::Archived: for<'a> rkyv::bytecheck::CheckBytes<rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>>
        + rkyv::Deserialize<T, rkyv::api::high::HighDeserializer<rkyv::rancor::Error>>,
{
    decode_archive(&open_bytes(dek, aad, text)?)
}

fn seal_component(component: &mut ICalendarComponent, dek: &Secret, aad: &[u8]) -> bool {
    let mut removals = Removals {
        entries: Vec::new(),
        params: Vec::new(),
    };
    let original = std::mem::take(&mut component.entries);
    let mut kept = Vec::with_capacity(original.len());
    for (index, entry) in original.into_iter().enumerate() {
        if !is_visible_entry(&component.component_type, &entry) {
            removals.entries.push(RemovedEntry {
                index: index as u32,
                entry,
            });
            continue;
        }
        let mut visible = ICalendarEntry {
            name: entry.name,
            params: Vec::with_capacity(entry.params.len()),
            values: entry.values,
        };
        for (param_index, param) in entry.params.into_iter().enumerate() {
            if is_visible_parameter(&param.name) {
                visible.params.push(param);
            } else {
                removals.params.push(RemovedParam {
                    entry_index: index as u32,
                    param_index: param_index as u32,
                    param,
                });
            }
        }
        kept.push(visible);
    }
    component.entries = kept;
    if removals.entries.is_empty() && removals.params.is_empty() {
        return false;
    }
    let plain = rkyv::to_bytes::<rkyv::rancor::Error>(&removals)
        .expect("rkyv serialization of in-memory removals cannot fail");
    component
        .entries
        .push(text_entry(SEALED_PROP, seal_bytes(dek, aad, &plain)));
    true
}

/// Seals every component in place. Components, their order and
/// `component_ids` are untouched (invariant 2). Returns true if any
/// property or parameter was sealed.
pub fn seal_tree(ical: &mut ICalendar, dek: &Secret, account_id: u32, scope: &str) -> bool {
    let mut any = false;
    for (index, component) in ical.components.iter_mut().enumerate() {
        any |= seal_component(component, dek, &tree_aad(account_id, scope, index));
    }
    any
}

fn unseal_component(
    component: &mut ICalendarComponent,
    dek: &Secret,
    aad: &[u8],
) -> Result<(), SealError> {
    let Some(carrier) = component.entries.pop_if(|e| is_carrier(e, SEALED_PROP)) else {
        return Ok(());
    };
    let text = entry_text(&carrier).ok_or(SealError::Format)?;
    let mut removals = open_archive::<Removals>(dek, aad, text)?;
    // Entries first, ascending: each index refers to the original list, so
    // inserting in ascending order restores every original position.
    removals.entries.sort_by_key(|r| r.index);
    for removed in removals.entries {
        let index = removed.index as usize;
        if index > component.entries.len() {
            return Err(SealError::Structure("entry index"));
        }
        component.entries.insert(index, removed.entry);
    }
    removals
        .params
        .sort_by_key(|r| (r.entry_index, r.param_index));
    for removed in removals.params {
        let entry = component
            .entries
            .get_mut(removed.entry_index as usize)
            .ok_or(SealError::Structure("parameter entry index"))?;
        let index = removed.param_index as usize;
        if index > entry.params.len() {
            return Err(SealError::Structure("parameter index"));
        }
        entry.params.insert(index, removed.param);
    }
    Ok(())
}

/// Restores every component sealed by `seal_tree`. On error the tree is in
/// an undefined state and must be discarded.
pub fn unseal_tree(
    ical: &mut ICalendar,
    dek: &Secret,
    account_id: u32,
    scope: &str,
) -> Result<(), SealError> {
    for (index, component) in ical.components.iter_mut().enumerate() {
        unseal_component(component, dek, &tree_aad(account_id, scope, index))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use calcard::{Entry, Parser};
    use vault::keys::{NONCE_LEN, Secret, TAG_LEN};

    fn parse(text: &str) -> ICalendar {
        match Parser::new(text).entry() {
            Entry::ICalendar(ical) => ical,
            other => panic!("not an icalendar: {other:?}"),
        }
    }

    /// Every seal error names its kind only; `entry_text` reads a text
    /// value and nothing else; a carrier of two values or with a parameter is
    /// not a bundle.
    #[test]
    fn errors_entries_and_carriers_of_other_shapes() {
        for (error, text) in [
            (SealError::NotSealed, "object is not sealed"),
            (SealError::Structure("x"), "unexpected structure: x"),
            (SealError::Format, "invalid bundle format"),
            (SealError::Decode, "invalid bundle encoding"),
            (SealError::Aead, "bundle authentication failed"),
            (SealError::Policy(7), "unknown policy version 7"),
        ] {
            assert_eq!(error.to_string(), text);
        }
        let ical = parse(concat!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//za//EN\r\nBEGIN:VEVENT\r\n",
            "UID:tree-unit\r\nDTSTART:20990301T100000Z\r\nSEQUENCE:3\r\n",
            "END:VEVENT\r\nEND:VCALENDAR\r\n"
        ));
        let entry = |name: ICalendarProperty| {
            ical.components[1]
                .entries
                .iter()
                .find(|entry| entry.name == name)
                .unwrap()
        };
        assert_eq!(entry_text(entry(ICalendarProperty::Uid)), Some("tree-unit"));
        assert_eq!(entry_text(entry(ICalendarProperty::Sequence)), None);
        let mut carrier = text_entry(SEALED_PROP, "AAAA".into());
        carrier.values.push(ICalendarValue::Text("BBBB".into()));
        assert_eq!(
            validate_bundle_carrier(&carrier, &[1]),
            Err(SealError::Format)
        );
        let mut carrier = text_entry(SEALED_PROP, "AAAA".into());
        carrier.params.push(ICalendarParameter::partstat(
            calcard::icalendar::ICalendarParticipationStatus::Declined,
        ));
        assert_eq!(
            validate_bundle_carrier(&carrier, &[1]),
            Err(SealError::Format)
        );
    }

    /// A public-key envelope of another policy version names it; one of the
    /// right version but the wrong length, or an empty one, is not a bundle.
    #[test]
    fn pk_envelopes_of_other_shapes() {
        let key = Secret::random();
        assert_eq!(
            open_pk_envelope(&[POLICY_VERSION + 1, WRAP_PK], &key, b"aad").err(),
            Some(SealError::Policy(POLICY_VERSION + 1))
        );
        for envelope in [&[POLICY_VERSION, WRAP_PK, 0][..], &[][..]] {
            assert_eq!(
                open_pk_envelope(envelope, &key, b"aad").err(),
                Some(SealError::Format)
            );
        }
    }

    fn visible_only(ical: &ICalendar) -> bool {
        ical.components.iter().all(|c| {
            c.entries.iter().all(|e| {
                is_carrier(e, SEALED_PROP)
                    || (is_visible_entry(&c.component_type, e)
                        && e.params.iter().all(|p| is_visible_parameter(&p.name)))
            })
        })
    }

    fn round_trip(text: &str) -> ICalendar {
        let original = parse(text);
        let mut sealed = original.clone();
        let dek = Secret::random();
        seal_tree(&mut sealed, &dek, 7, "uid-1");
        assert!(visible_only(&sealed), "{}", sealed.to_string());
        assert_eq!(sealed.components.len(), original.components.len());
        for (a, b) in sealed.components.iter().zip(original.components.iter()) {
            assert_eq!(a.component_ids, b.component_ids);
            assert_eq!(a.component_type, b.component_type);
            if let Some(last) = a.entries.last().filter(|e| is_carrier(e, SEALED_PROP)) {
                let raw = base64::engine::general_purpose::STANDARD
                    .decode(entry_text(last).unwrap())
                    .unwrap();
                // format byte + nonce + (padded plaintext + tag): padded part is a multiple of 256
                assert_eq!(
                    (raw.len() - 1 - 24 - 16) % 256,
                    0,
                    "bundle sizes are on 256-byte boundaries"
                );
            }
        }
        let mut unsealed = sealed.clone();
        unseal_tree(&mut unsealed, &dek, 7, "uid-1").unwrap();
        assert_eq!(unsealed, original, "entry-for-entry, in order");
        assert_eq!(unsealed.to_string(), original.to_string());
        sealed
    }

    const APPLE: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Apple Inc.//macOS 14.0//EN\r\nCALSCALE:GREGORIAN\r\nBEGIN:VTIMEZONE\r\nTZID:Europe/Berlin\r\nBEGIN:DAYLIGHT\r\nTZOFFSETFROM:+0100\r\nRRULE:FREQ=YEARLY;BYMONTH=3;BYDAY=-1SU\r\nDTSTART:19810329T020000\r\nTZNAME:CEST-canary\r\nTZOFFSETTO:+0200\r\nEND:DAYLIGHT\r\nBEGIN:STANDARD\r\nTZOFFSETFROM:+0200\r\nRRULE:FREQ=YEARLY;BYMONTH=10;BYDAY=-1SU\r\nDTSTART:19961027T030000\r\nTZNAME:CET-canary\r\nTZOFFSETTO:+0100\r\nEND:STANDARD\r\nEND:VTIMEZONE\r\nBEGIN:VEVENT\r\nCREATED:20240101T100000Z\r\nUID:1A2B3C4D-APPLE\r\nDTEND;TZID=Europe/Berlin:20240115T110000\r\nTRANSP:OPAQUE\r\nX-APPLE-TRAVEL-ADVISORY-BEHAVIOR:AUTOMATIC\r\nSUMMARY:Dentist canary-apple\r\nLAST-MODIFIED:20240101T100000Z\r\nDTSTAMP:20240101T100000Z\r\nDTSTART;TZID=Europe/Berlin:20240115T100000\r\nLOCATION:Hauptstrasse 1\\, Berlin\r\nX-APPLE-STRUCTURED-LOCATION;VALUE=URI;X-APPLE-RADIUS=70;X-TITLE=Hauptstrasse 1:geo:52.52,13.40\r\nSEQUENCE:1\r\nBEGIN:VALARM\r\nX-WR-ALARMUID:9F8E7D6C\r\nUID:9F8E7D6C\r\nTRIGGER:-PT15M\r\nDESCRIPTION:Event reminder\r\nACTION:DISPLAY\r\nEND:VALARM\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

    const THUNDERBIRD: &str = "BEGIN:VCALENDAR\r\nPRODID:-//Mozilla.org/NONSGML Mozilla Calendar V1.1//EN\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nCREATED:20240201T090000Z\r\nLAST-MODIFIED:20240201T091500Z\r\nDTSTAMP:20240201T091500Z\r\nUID:tb-5e6f7a8b\r\nSUMMARY:Team sync canary-tb\r\nCATEGORIES:Work,Meetings\r\nSTATUS:CONFIRMED\r\nORGANIZER;CN=Jane:mailto:jane@example.com\r\nATTENDEE;CN=John;PARTSTAT=ACCEPTED;ROLE=REQ-PARTICIPANT;RSVP=TRUE:mailto:john@example.com\r\nRRULE:FREQ=WEEKLY;BYDAY=MO\r\nEXDATE:20240219T100000Z\r\nDTSTART:20240205T100000Z\r\nDTEND:20240205T103000Z\r\nTRANSP:OPAQUE\r\nX-MOZ-GENERATION:3\r\nX-MOZ-LASTACK:20240201T091500Z\r\nDESCRIPTION:Weekly\\nAgenda canary-tb-desc\r\nBEGIN:VALARM\r\nACTION:EMAIL\r\nTRIGGER;VALUE=DURATION;RELATED=END:-PT5M\r\nDESCRIPTION:Default Mozilla Description\r\nSUMMARY:Default Mozilla Summary\r\nATTENDEE:mailto:john@example.com\r\nEND:VALARM\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

    const GOOGLE: &str = "BEGIN:VCALENDAR\r\nPRODID:-//Google Inc//Google Calendar 70.9054//EN\r\nVERSION:2.0\r\nCALSCALE:GREGORIAN\r\nMETHOD:PUBLISH\r\nX-WR-CALNAME:canary-calname\r\nX-WR-TIMEZONE:America/New_York\r\nBEGIN:VEVENT\r\nDTSTART;VALUE=DATE:20240301\r\nDTEND;VALUE=DATE:20240302\r\nDTSTAMP:20240210T120000Z\r\nUID:google-abc123@google.com\r\nCREATED:20240210T120000Z\r\nDESCRIPTION:All day canary-google\r\nLAST-MODIFIED:20240210T120000Z\r\nSEQUENCE:0\r\nSTATUS:CONFIRMED\r\nSUMMARY:Holiday\r\nTRANSP:TRANSPARENT\r\nATTACH;FMTTYPE=application/pdf;X-GOOGLE-ID=1:https://drive.google.com/file/d/x\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

    const DAVX5: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:+//IDN bitfire.at//DAVx5/4.3.9 ical4j/3.2.14\r\nBEGIN:VEVENT\r\nDTSTAMP:20240305T080000Z\r\nUID:davx5-77\r\nSEQUENCE:2\r\nSUMMARY:Run canary-davx5\r\nDTSTART;TZID=Europe/Vienna:20240306T070000\r\nDURATION:PT1H\r\nRDATE;VALUE=PERIOD;TZID=Europe/Vienna:20240308T070000/PT30M\r\nRECURRENCE-ID;RANGE=THISANDFUTURE;TZID=Europe/Vienna:20240306T070000\r\nCLASS:PRIVATE\r\nPRIORITY:5\r\nGEO:48.2082;16.3738\r\nURL:https://example.com/run\r\nCOLOR:tomato\r\nCONFERENCE;VALUE=URI;FEATURE=AUDIO,VIDEO;LABEL=Call:https://meet.example.com/run\r\nX-RADICALE-NAME:run.ics\r\nBEGIN:VALARM\r\nTRIGGER;RELATED=START:-PT10M\r\nACTION:AUDIO\r\nREPEAT:2\r\nDURATION:PT1M\r\nATTACH;VALUE=URI:Basso\r\nEND:VALARM\r\nEND:VEVENT\r\nBEGIN:VTIMEZONE\r\nTZID:Europe/Vienna\r\nX-LIC-LOCATION:Europe/Vienna\r\nLAST-MODIFIED:20230101T000000Z\r\nTZURL:http://tzurl.org/zoneinfo/Europe/Vienna\r\nBEGIN:STANDARD\r\nTZNAME:CET-canary\r\nTZOFFSETFROM:+0200\r\nTZOFFSETTO:+0100\r\nDTSTART:19701025T030000\r\nRRULE:FREQ=YEARLY;BYMONTH=10;BYDAY=-1SU\r\nCOMMENT:canary-tz-comment\r\nEND:STANDARD\r\nEND:VTIMEZONE\r\nEND:VCALENDAR\r\n";

    const SYNTHETIC_INTERLEAVED: &str = "BEGIN:VCALENDAR\r\nX-FIRST:1\r\nVERSION:2.0\r\nX-SECOND:2\r\nPRODID:-//x//EN\r\nNAME:canary-name\r\nBEGIN:VEVENT\r\nSUMMARY:a\r\nUID:u\r\nSUMMARY:b\r\nDTSTART;X-ORIGIN=canary-param;TZID=UTC;X-OTHER=2:20240101T000000\r\nDESCRIPTION:c\r\nDTEND;VALUE=DATE-TIME;X-TAIL=1:20240101T010000\r\nCATEGORIES:x,y\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

    const REPEATED_PARAMETERS: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:rp\r\nDTSTART;TZID=UTC:20240101T000000\r\nATTENDEE;MEMBER=\"mailto:a@x\";MEMBER=\"mailto:b@x\";CN=Zed;DELEGATED-FROM=\"mailto:c@x\";DELEGATED-FROM=\"mailto:d@x\":mailto:z@x\r\nRDATE;VALUE=DATE;X-ONE=1;X-ONE=2:20240102,20240103\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

    #[test]
    fn seal_padded_is_the_inside_of_seal_bytes() {
        let (dek, aad) = (Secret::random(), b"za/v1|t|x".to_vec());
        let raw = seal_padded(&dek, &aad, b"hello");
        assert_eq!(raw.len(), NONCE_LEN + 256 + TAG_LEN);
        assert_eq!(open_padded(&dek, &aad, &raw).unwrap().as_slice(), b"hello");
        let big = vec![7u8; 300];
        assert_eq!(
            seal_padded(&dek, &aad, &big).len(),
            NONCE_LEN + 512 + TAG_LEN
        );
        assert!(matches!(
            open_padded(&dek, b"other", &raw),
            Err(SealError::Aead)
        ));
        assert!(matches!(
            open_padded(&dek, &aad, &raw[..raw.len() - 1]),
            Err(SealError::Aead)
        ));
        // Authentic plaintext whose length prefix overruns what follows it,
        // and one too short to hold the prefix.
        for plain in [&[0xff, 0xff, 0, 0, 1, 2][..], &[1, 2, 3][..]] {
            assert!(matches!(
                open_padded(&dek, &aad, &seal(&dek, &aad, plain)),
                Err(SealError::Format)
            ));
        }
        // The base64 wrapper still round-trips through the core.
        assert_eq!(
            open_bytes(&dek, &aad, &seal_bytes(&dek, &aad, b"hello"))
                .unwrap()
                .as_slice(),
            b"hello"
        );
    }

    #[test]
    fn corpus_round_trips() {
        for text in [APPLE, THUNDERBIRD, GOOGLE, DAVX5, SYNTHETIC_INTERLEAVED] {
            let sealed = round_trip(text);
            let dump = sealed.to_string();
            for canary in [
                "canary-",
                "Dentist",
                "Hauptstrasse",
                "Team sync",
                "jane@example.com",
                "Holiday",
                "tomato",
                "Basso",
                "CET-canary",
                "CEST-canary",
            ] {
                assert!(!dump.contains(canary), "{canary} leaked in {dump}");
            }
        }
        // Policy exception: calcard resolves a VTIMEZONE by X-LIC-LOCATION,
        // so it stays visible after sealing.
        assert!(
            round_trip(DAVX5)
                .to_string()
                .contains("X-LIC-LOCATION:Europe/Vienna")
        );
    }

    #[test]
    fn repeated_parameters() {
        let sealed = round_trip(REPEATED_PARAMETERS);
        assert!(!sealed.to_string().contains("MEMBER"));
    }

    #[test]
    fn nothing_to_seal_adds_no_carrier() {
        let mut ical = parse(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:u\r\nDTSTART;TZID=UTC:20240101T000000\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
        );
        let original = ical.clone();
        assert!(!seal_tree(&mut ical, &Secret::random(), 1, "u"));
        assert_eq!(ical, original);
        assert!(!tree_has_carriers(&ical));
    }

    #[test]
    fn client_supplied_carriers_round_trip_and_garbage_fails() {
        // Client carriers that are not in the carrier position are ordinary
        // sealed X- properties and come back unchanged at their indices.
        let text = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nX-ZA-KEY:AQE=\r\nBEGIN:VEVENT\r\nUID:u\r\nX-ZA-SEALED:not-ours\r\nDTSTART;TZID=UTC:20240101T000000\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let sealed = round_trip(text);
        // Our carrier is the last entry; the client's are inside the bundle.
        for component in &sealed.components {
            assert_eq!(
                component
                    .entries
                    .iter()
                    .filter(|e| is_carrier(e, SEALED_PROP))
                    .count(),
                1
            );
            assert!(is_carrier(component.entries.last().unwrap(), SEALED_PROP));
            assert!(!component.entries.iter().any(|e| is_carrier(e, KEY_PROP)));
        }

        // Client garbage in the carrier position (the component's last
        // entry): an error, never a panic and never partial data.
        for (value, expected) in [
            // Not base64.
            ("not-ours", SealError::Decode),
            // Base64 of "not-ours": wrong format byte.
            ("bm90LW91cnM=", SealError::Format),
            // Right format byte, nothing to authenticate.
            ("AQ==", SealError::Aead),
            // Right format byte, a nonce and a tag that do not authenticate.
            (
                "AQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==",
                SealError::Aead,
            ),
        ] {
            // Variant 1: the VEVENT's last entry is a client X-ZA-SEALED.
            // Variant 2: additionally, the root's last entry is a client
            // X-ZA-KEY (not a tree carrier; unseal_event consumes it).
            for root_tail in ["", "X-ZA-KEY:garbage\r\n"] {
                let garbage_text = format!(
                    "BEGIN:VCALENDAR\r\nVERSION:2.0\r\n{root_tail}BEGIN:VEVENT\r\nUID:u\r\nDTSTART;TZID=UTC:20240101T000000\r\nX-ZA-SEALED:{value}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
                );
                let mut garbage = parse(&garbage_text);
                let event = &garbage.components[1];
                assert!(is_carrier(event.entries.last().unwrap(), SEALED_PROP));
                if !root_tail.is_empty() {
                    assert!(is_carrier(
                        garbage.components[0].entries.last().unwrap(),
                        KEY_PROP
                    ));
                }
                assert_eq!(
                    unseal_tree(&mut garbage, &Secret::random(), 1, "u"),
                    Err(expected.clone()),
                    "{garbage_text}"
                );
            }
        }
    }

    #[test]
    fn tampering_is_an_error_not_a_panic() {
        let dek = Secret::random();
        let mut sealed = parse(THUNDERBIRD);
        seal_tree(&mut sealed, &dek, 7, "uid-1");
        // Wrong account, wrong scope, wrong key.
        for (account, scope, key) in [
            (8u32, "uid-1", dek.clone()),
            (7, "uid-2", dek.clone()),
            (7, "uid-1", Secret::random()),
        ] {
            let mut t = sealed.clone();
            assert_eq!(
                unseal_tree(&mut t, &key, account, scope),
                Err(SealError::Aead)
            );
        }
        // The VCALENDAR root has nothing to seal here; move the event's
        // bundle onto the alarm (component index 1 -> 2).
        let mut moved = sealed.clone();
        let event_carrier = moved.components[1].entries.pop().unwrap();
        moved.components[2].entries.pop();
        moved.components[2].entries.push(event_carrier);
        assert!(matches!(
            unseal_tree(&mut moved, &dek, 7, "uid-1"),
            Err(SealError::Aead)
        ));
        // Truncated and corrupted base64.
        let mut truncated = sealed.clone();
        if let Some(ICalendarValue::Text(t)) = truncated.components[1]
            .entries
            .last_mut()
            .unwrap()
            .values
            .first_mut()
        {
            t.truncate(10);
        }
        assert!(matches!(
            unseal_tree(&mut truncated, &dek, 7, "uid-1"),
            Err(SealError::Decode | SealError::Format | SealError::Aead)
        ));
        let mut flipped = sealed.clone();
        if let Some(ICalendarValue::Text(t)) = flipped.components[1]
            .entries
            .last_mut()
            .unwrap()
            .values
            .first_mut()
        {
            let mut bytes = base64::engine::general_purpose::STANDARD
                .decode(t.as_str())
                .unwrap();
            bytes[40] ^= 1;
            *t = base64::engine::general_purpose::STANDARD.encode(bytes);
        }
        assert_eq!(
            unseal_tree(&mut flipped, &dek, 7, "uid-1"),
            Err(SealError::Aead)
        );
    }

    const RELEASED_DEK: [u8; 32] = [0x6B; 32];

    /// The 1.2.3 upgrade's persisted-encoding check of the calcard archived
    /// entry and parameter types inside a sealed bundle: the Apple event as the
    /// released fork (fork-v0.4.0-beta.1, `adb417777`) sealed it (captured by
    /// running the released code; the nonces are random) unseals at HEAD to the
    /// original tree, and each bundle's plaintext (the `Removals` archive) is
    /// byte for byte what HEAD archives for the same removals.
    #[test]
    fn released_sealed_tree_unseals() {
        let dek = Secret::from_bytes(RELEASED_DEK);
        let released = parse(RELEASED_SEALED_APPLE);
        let mut fresh = parse(APPLE);
        seal_tree(&mut fresh, &dek, 7, "uid-1");
        let mut bundles = 0;
        for (index, (old, new)) in released
            .components
            .iter()
            .zip(fresh.components.iter())
            .enumerate()
        {
            let carrier = |component: &ICalendarComponent| {
                component
                    .entries
                    .last()
                    .filter(|entry| is_carrier(entry, SEALED_PROP))
                    .and_then(entry_text)
                    .map(str::to_string)
            };
            let (Some(old), Some(new)) = (carrier(old), carrier(new)) else {
                assert_eq!(carrier(old).is_some(), carrier(new).is_some(), "{index}");
                continue;
            };
            let aad = tree_aad(7, "uid-1", index);
            let old = open_bytes(&dek, &aad, &old).unwrap();
            let new = open_bytes(&dek, &aad, &new).unwrap();
            assert_eq!(old.as_slice(), new.as_slice(), "component {index}");
            let removals = decode_archive::<Removals>(&old).unwrap();
            assert!(!removals.entries.is_empty() || !removals.params.is_empty());
            bundles += 1;
        }
        assert!(bundles >= 2, "the event and its alarm carry bundles");
        let mut unsealed = released.clone();
        unseal_tree(&mut unsealed, &dek, 7, "uid-1").unwrap();
        assert_eq!(unsealed, parse(APPLE));
        assert_eq!(unsealed.to_string(), parse(APPLE).to_string());
    }

    const RELEASED_SEALED_APPLE: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Apple Inc.//macOS 14.0//EN\r\nCALSCALE:GREGORIAN\r\nBEGIN:VTIMEZONE\r\nTZID:Europe/Berlin\r\nBEGIN:DAYLIGHT\r\nTZOFFSETFROM:+0100\r\nRRULE:FREQ=YEARLY;BYDAY=-1SU;BYMONTH=3\r\nDTSTART:19810329T020000\r\nTZOFFSETTO:+0200\r\nX-ZA-SEALED:ASOI8uNK0Wk5KTKin4Ao7YcLc8O+gkQIGrRv546C6bhDvIsLcdParpIMygXVY0W\r\n cGdvzqIJnEX7h5fNW6J5Y2FUWhpXsztT1vP84rt+DOHL8zSVQEUAFI4FOSctlWNYWy2MzHpFL4\r\n jxow5EzkSiht15Eakps6yXq63nygK1D1tYZwKEcu5H4eKRIc28jpB30EAG8LNthMVU2yg7JnGu\r\n JVrXvy/0Fmme1U7wjctcqvaqmvyxxkHkWbGnt76jPbgD4MI7X34UHd8Jaw9KYlJvTYxyJyIpQf\r\n ysrHET1FLDe9n1tbc3Apju7eoSfnyaR9pOVX4dWg9VFaAMlmhOZ6AjD9HszO4iDwk7qJdxwGR4\r\n AwsAGtPa60xh6S5XetHd4VTw2HFp1ASttohdv\r\nEND:DAYLIGHT\r\nBEGIN:STANDARD\r\nTZOFFSETFROM:+0200\r\nRRULE:FREQ=YEARLY;BYDAY=-1SU;BYMONTH=10\r\nDTSTART:19961027T030000\r\nTZOFFSETTO:+0100\r\nX-ZA-SEALED:AQlUR7x91sEpvkVP0V16PhjczEGaOwVsbU3IvHNJjpMkzsxKYs4GIwWGGc8UJQC\r\n KqN0Bk0cGAQ70/X4mhoiAk4IHeypagNKc3swg7AJy3RQE2imx1mowpeFULrpPEM/BrZo0Q6HyC\r\n f1om9SiaI9R0pIY97WpuzxNBZ7HDgkNEtUGpXRZawAnkth2nx1q4tyDenhDuUcHRuVmx+PBBis\r\n 8qgYhpxL9beqLmq2UVJXwxqvTypASsFA59iztD+OtXuBcg7LDdKypqdweehbDJGczUrTIL585f\r\n BKOCVYQxFildWux9hLEj4W2eO8IYOnEb6gidrzRVf5nUECkPdHju5hsBgbn5M9tIxM4+1HEFJx\r\n w3g8wiL3XS7tUK4c6RON/xIz/KrW4R5Hn6DZC\r\nEND:STANDARD\r\nEND:VTIMEZONE\r\nBEGIN:VEVENT\r\nCREATED:20240101T100000Z\r\nUID:1A2B3C4D-APPLE\r\nDTEND;TZID=Europe/Berlin:20240115T110000\r\nTRANSP:OPAQUE\r\nLAST-MODIFIED:20240101T100000Z\r\nDTSTAMP:20240101T100000Z\r\nDTSTART;TZID=Europe/Berlin:20240115T100000\r\nSEQUENCE:1\r\nX-ZA-SEALED:AblIkNLFDbZUEkN/bJFcuMFpAwS2YFLj61pYqtTqyIL802EPRV6SWFhAVe4C8gQ\r\n iRaGwk7uJ+tgTveztK/D1Vj2lb7BlWSoLSfaRK2s4qqFFoIyS5TGPhamglmP+h0TjNOtYr0zSq\r\n U4MEc2WAX+dcdvVwVudd69Xw+B/UoORSYRRdWKprDNAdkwwlsokZ7R31AUnG+PblP3NxqA+yVS\r\n 104FOrqcZ4pZEmDay6iyLTadZTzkdlzROEsLlRa1vwbV1I9kZ8WyzQk1OA3iyjrUqXuZ/3EDyX\r\n 8lf3K2X7rKX5ohrN1J4imuB0NqJ4q3uwAoJbJsRXTTHMlv4nHNDk9MkXo8NKX0PmZJd43AoELy\r\n xLcNnVb+qcMKHznRGw/jAfq4GzIf2Cwl0o/6jxE4TYh68Js23mmhPCV76QxzJ6CPtlGyoM5KqH\r\n fsi59yPcoqTAzcbkcQN7dlCXDwbpEwP4WMXTs7SQLIOOo3x0pBCOrVRaHtPB2hp8R+CpTrXReb\r\n OeDzn9Sykwsq2hJNf80BUrCREXRLj5fE1nSll/e1X99ciilbwe4XXiTdP5NPbnJ71k6kg9MZxw\r\n sXuT9yvOOPK04duR4wfBDl6oht9V3qPYMkONyosuMd8meGzKZ8WxMix/p1H0omWxhwDzBfS9A5\r\n KwrR2gzQx8rxRyxbwgBM/VZ4jWSMQBbbbvBR8zaMnzvojz1ByXhpNZXgcE6SwrGCZ+uSwfHkqh\r\n RMUsSGl/TuS/GA4PNhmScwn80YucIbWSoa/Yi3aI3ymzeqGG4Fm7taEnKRRbg+lxy421Stlrgz\r\n WDWGSLk+iKgGVEXgpWe/d3hFRe6SfrcziWaouQbdRD39CgEh1W/UjykKvUp1INqWRpb3n5yzWu\r\n DY7iKT67asf2ca8Ykth8bNvW3kwXBHZx/svgU1SfyOGTWuVTgdQSln+YwwhihqqYHPVU+OeUdC\r\n BRWdQ4v6L9NMdUdVXRk1loduFOIRiiH/lBgiEzHZPLiJOTeTubAagyOKY49cPxmuYWh7EtW1gY\r\n mFEI6/DLgBRG0GJj1LSYYYDoO7NKjA1Ywji2gnmJEDjVxiBDpgLeM4=\r\nBEGIN:VALARM\r\nUID:9F8E7D6C\r\nTRIGGER:-PT15M\r\nACTION:DISPLAY\r\nX-ZA-SEALED:AaXk6drQ7EJpJaquZ/AFYi1oA6CNyzmWQountCZ43ib6DFitI7Tfuu2pi6JNK+p\r\n sZqHjjkH1Yv5m0wy/+Xh6YsninYmqYs4/VDyS4Ux0J9ngVOOu3K2h5uExXf8MfuXRHmsfY6oPG\r\n FKG2Lra0AXGp4uJ6hansfqQZlAOj8vwJDyHA1P3gG6r+DCa4KkdssRcFmSP2UANYVjzZYJBZpr\r\n wpX42M5epZCsyjuiPhXboaPqHLnO0IXdidp9ok/Bke1+aXC60pUxT04FFiApvFtMOkKbe4niI4\r\n +Zo4AFOArNdx3QOSraMf2IROO7xKlsOAwK2Z0huU6Wyben/laospc1mp7OVoyj1yDBs6YZyW4g\r\n l102b3kg7KLHjIe1pxlrfRywlmx9owN7w4aAJ\r\nEND:VALARM\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
}
