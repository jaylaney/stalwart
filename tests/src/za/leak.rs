/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! Spec 11: decodes every stored record and asserts the sealing boundary.
//! A regression test, not a proof.
//!
//! At 1.0 the walk is keyed on the `Subspace` enum (`Subspace::ALL`), never
//! on subspace bytes: `m`, `y` and `u` changed meaning between 0.16 and 1.0
//! (Task 6). Each subspace that can hold a key account's data has a stated
//! rule for what the account may hold there in the clear; every record of
//! every subspace is also searched for the canaries, raw and decoded:
//!
//! - `Property` (`p`): the calendar, event and inbox-item records (the
//!   structural checks below), and the object-metadata containers
//!   (`Collection::Metadata`): no `Private` container (ruling 66), on the
//!   account's objects or of the account on another owner's (the walk reads
//!   every owner's `Private` records whose viewer is the account); a
//!   calendar's or event's `Shared` container is a sealed wrapper
//!   (`is_sealed_container`; rulings 16, 23 and 29); an address book's,
//!   card's or file's `Shared` container holds DAV dead properties, which
//!   DAV keeps in the clear for contacts and files (design, "Other object
//!   kinds"); any other `Shared` container (a mailbox's, message's or Sieve
//!   script's, a server-level IMAP annotation) is object metadata, refused
//!   for a key account (ruling 66); the `Viewer` and `Owner` counters are
//!   well formed (an 11-byte key naming a collection, a 12-byte value that
//!   decodes as a `ViewerState`: a change id and a container count,
//!   `merge_viewer_state`) and count no container. Names are never in
//!   metadata keys, so the rule reads the class byte, not a name.
//! - `Immutable` (`c`): a message's metadata row is a stub (mail spec 5.2),
//!   exactly the row `seal_stub` writes for its bundle and blob; its sort
//!   keys are the empty ones `za_ingest` writes (`MessageSortKeys::default`);
//!   nothing else of the account is stored there (`ValueClass::Immutable`
//!   holds only `EmailField::Metadata` and `SortKeys`).
//! - `IndexProperty` (`v`): no threading hash (mail spec 5.4); a mailbox's
//!   name index (its parent and lower-cased name: visible by structure, mail
//!   spec 5.6, reported in `Scan::found`), a Sieve script's seen-id hashes
//!   (keyed hashes of an id, `SeenIdHash`) and a submission's integer
//!   indexes (send time, queue id; values hold ids and the undo status, and
//!   the delivery results' recipients and replies) are permitted; any other
//!   index property of the account is unclassified and flagged (the
//!   writers are `email` and `merge_threads` only, by source).
//! - `SearchTerm` (`z`) and `SearchDocument` (`m`), in the internal search
//!   store: no Calendar entry of the account (calendar spec 9); no Email
//!   term, and every Email document holds its ids only (ruling 64:
//!   `IDS_ONLY_DOCUMENT`; 1.0's Email index has no arrival-time or size
//!   field); Contacts and File entries are permitted (ruling 65: their
//!   builders index plaintext for every account, as at 0.16).
//! - `SearchQueue` (`y`, in the data store): the account's queue entries
//!   carry ids only (the key: index, account, document, creation id; the
//!   value: one action byte, 0 or 1); a partition's queued-work marker is
//!   empty and its status key decodes as a `SearchIndexStatus` (a retry
//!   time, an attempt count and an error reason, searched for canaries).
//! - `System` (`u`): the schema version (`0x00`), the node-id leases
//!   (`0x01 || node id`) and the UID leases (`ZA_UID_LEASE_PREFIX ||
//!   account || SHA-256 of the UID`, ruling 24) only; any other record is
//!   unclassified and flagged. None names content.
//! - `BlobLink`, `Blobs`, `SpamSamples`: as at 0.16 (no temporary link held
//!   once delivery completes, every blob searched decoded, no spam sample
//!   of the account).

use super::{
    STRONG,
    dav_seal::{CANARIES, EVENT, mkcalendar_body, raw_event, raw_event_records},
    fanout::{NO_REPLY, Party, stored_pairs, uid_copies},
    imip::{deliver, event as imip_event, itip_mail},
    jmap_calendar::{finish, pair, share},
    mail::{
        Traced, TracedEvent, key_mail_account, message_ids, stored_hash, stored_metadata_bytes,
    },
    pinning::{ALICE, drop_entries, forget, parties, refuse_once_at},
    raw_input::{SUBMISSION_PORT, strings},
    uid_lease::put,
    user_permissions,
};
use crate::{
    system::oidc::LoginResponseTest,
    utils::{
        account::Account,
        http::HttpRequest,
        imap::{ImapConnection, Type},
        jmap::JmapResponse,
        pop3::{Pop3Connection, ResponseType as Pop3Reply},
        server::TestServer,
        smtp::SmtpConnection,
        smtp_sink::sink,
        webdav::DummyWebDavClient,
        za::{
            CALENDAR_JMAP_USING, Conn, IDS_ONLY_DOCUMENT, InboxItem, PlantedItem, ZaClientKind,
            assert_search_publication, copy_href, current_mailbox_ids, destroy_inbox_item,
            email_log_tip, envelope_wrap, expire_and_purge_blobs, handoff_exists,
            hold_index_partition, hold_task_consumer, inbox_ids, inbox_items, internal_search,
            itip_tasks_for, mail_borne_items, manifest_bytes, new_inbox_items,
            open_pending_item_as, pending_ids, pin_record, plain_dav_container, plant_container,
            plant_event, plant_inbox_item, plant_plain_message, plant_sealed_event,
            queued_recipients, raw_token_record, release_index_partition, set_raw_token_record,
            substitute_public_key, trigger_drain, wait_for_delivery, wait_for_index_queue,
            wait_for_queue, write_manifest_bytes, za_authorize, za_bearer_jmap,
            za_drop_oauth_client, za_exchange, za_oauth_client, za_post, za_refresh,
            za_revoke_grant, za_revoke_token, za_split_token, za_unlock,
        },
    },
    za::drain::{DrainOn, body, set_partstat},
};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE_NO_PAD},
};
use calcard::icalendar::{ICalendar, ICalendarEntry, ICalendarProperty};
use common::storage::search::SearchIndexStatus;
use email::message::{
    metadata::MetadataRow,
    sortkeys::MessageSortKeys,
    za::{MAIL_FORMAT_V1, is_stub, stub_structure},
};
use groupware::cache::GroupwareCache;
use groupware::calendar::{
    Calendar, CalendarEvent, CalendarEventContent, CalendarEventNotification,
    CalendarEventNotificationContent, ChangedBy, EVENT_NOTIFICATION_ZA_PENDING, Timezone,
    seal::{
        TokenPairs, ZaEvent,
        collection::COLLECTION_MARKER,
        event_token_pairs, is_sealed_container,
        item::{
            RSVP_TOKEN_PROP, SENDER_PROP, item_message, seal_drained_item, seal_pending_item,
            sealed_item_record,
        },
        policy::{is_visible_entry, is_visible_parameter},
        tree::{EXTRA_PROP, FORMAT_V1, KEY_PROP, PAD, SEALED_PROP, text_entry},
    },
};
use http::auth::oauth::TokenResponse;
use hyper::{Method, StatusCode};
use imap_proto::ResponseType;
use mail_parser::{DateTime, MessageParser};
use registry::{
    pickle::{Pickle, PickledStream},
    schema::{
        enums::{CompressionAlgo, SymmetricCipher, TaskBlobRecodeCompression},
        prelude::{ObjectType, Property},
        structs::{
            CalendarScheduling, Email, SecretKey, SecretKeyValue, SpamTrainingSample, SymmetricKey,
            Task, TaskBlobRecode, TaskBlobRecodeEncryption, TaskStatus,
        },
    },
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;
use store::{
    BlobStore, Deserialize as _, IterateParams, Serialize as _, Subspace, U32_LEN, U64_LEN,
    ValueKey, ZA_UID_LEASE_PREFIX,
    write::{
        AnyKey, Archive, ArchiveBytes, Archiver, BatchBuilder, BlobLink, BlobOp,
        IndexPropertyClass, QueueDocumentId, SearchIndex, SearchIndexClass, ValueClass,
        blob::BlobLinkValue,
        blob_codec::BlobFormat,
        metadata::{MetadataClass, ViewerState},
        serialize::RawValue,
    },
    za_search::{BlobKind, SEARCH_FORMAT_V1, manifest::ManifestValue},
};
use trc::EventType;
use types::{
    blob_hash::{BLOB_HASH_LEN, BlobHash},
    collection::{Collection, SyncCollection},
    field::{
        CalendarEventField, CalendarNotificationField, EmailField, EmailSubmissionField, Field,
        MailboxField, PrincipalField, SieveField,
    },
    id::Id,
};
use utils::{cheeky_hash::CheekyHash, hash128::Hash128};
use vault::{
    keys::{NONCE_LEN, Secret, TAG_LEN, WRAP_LEN, generate_keypair},
    session::SessionKeys,
    tokens::{
        CODE_LEN, MAX_ACCESS_ENTRIES, MAX_KEYED_GRANTS, MAX_REFRESH_ENTRIES, SECRET_TEXT_LEN,
        TOKEN_RECORD_VERSION,
    },
};

const CONTENT_TYPE: (&str, &str) = ("content-type", "text/calendar; charset=utf-8");
const EVENT_PATH: &str = "/dav/cal/key2%40example.com/leak/e.ics";

/// Canaries written by this module, on top of `dav_seal::CANARIES` (which
/// `EVENT` carries).
const EXTRA_CANARIES: &[&str] = &[
    "shared-owner-name-canary",
    "shared-grantee-name-canary",
    // The shared calendar's Apple colour as v1.2.3 stores it (a live
    // preference, sealed in the calendar's bundle).
    "#c0105a",
    "leakcal-canary",
    "leakdesc-canary",
    "leakcolor-canary",
    "leaktz-canary",
    "leaktzcomment-canary",
    "leakevtname-canary",
    "leakdead-canary",
    "alarm-event-canary",
    "alarm-summary-canary",
    "alarm-description-canary",
    "alarm-location-canary",
    "alarm-attendee-canary",
    "todo-canary",
    "todo-description-canary",
    "negative-canary",
    "sched-canary",
    "itip-request-canary",
    "itip-reply-canary",
    "itip-drained-canary",
    "itip-pair-canary",
    "itip-neg-item-canary",
    "fanoutsum-canary",
    "fanoutloc-canary",
    "fanoutdesc-canary",
    "fanoutcn-canary",
    "fanoutaddr-canary",
    "fanoutextcn-canary",
    "draintitle-canary",
    "drainloc-canary",
    "draindesc-canary",
    "draincn-canary",
    "drainaddr-canary",
    "pinaddr-canary",
    // Mail spec 11: `test_mail`'s messages. `mail-sub` is the subject's
    // first word (`mail-sub canary`, 15 bytes, the length a verbatim index
    // key would hold whole).
    "mail-sub",
    "mailfrom-canary",
    "mailname-canary",
    "mailrcpt-canary",
    "mailmsgid-canary",
    "mailbody-canary",
    "mailattach-canary",
    "mailattname-canary",
    "mailhdrname-canary",
    "mailhdrval-canary",
    "mailpreview-canary",
    // Release 5 (iMIP spec 8.4): `test_imip`'s inbound invitation (the
    // summary, location, description, the attendees' names and address, the
    // outside organizer's address, which is also the From header's display
    // name) and its key organizer's invitation to an outside attendee.
    "imipleak-sum-canary",
    "imipleak-loc-canary",
    "imipleak-desc-canary",
    "imipleak-cn-canary",
    "imipleak-addr-canary",
    "imipleak-sender-canary",
    "imipleak-out-sum-canary",
    "imipleak-out-att-canary",
    // Release 6 (spec 9.5): `test_jmap_calendars`' JMAP writes: an event's
    // title, description, location, a participant's name, the outside
    // participant's address, a keyword, an override's title, a task's title,
    // the grantee's event title, the calendar's name and description, and
    // the grantee's own name of the shared calendar.
    "jmapleak-title-canary",
    "jmapleak-desc-canary",
    "jmapleak-loc-canary",
    "jmapleak-part-canary",
    "jmapcal-leak-addr-canary",
    "jmapleak-kw-canary",
    "jmapleak-ovr-canary",
    "jmapleak-task-canary",
    "jmapleak-grantee-canary",
    "jmapleak-calname-canary",
    "jmapleak-caldesc-canary",
    "jmapleak-ownname-canary",
];

/// Mail spec 5.6: a key account's keyword and mailbox names are visible by
/// structure. The scan reports them in `Scan::found`, not as violations: the
/// positive controls of `test_mail`.
const VISIBLE_CANARIES: &[&str] = &["mailkw-canary", "mailbox-canary"];

/// Plan 10: key1's invitation to key2 with every canary the drain handles,
/// plus an external attendee whose address is a canary.
const DRAIN_EVENT: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//za//EN\r\nBEGIN:VEVENT\r\nUID:leak-drain\r\nDTSTAMP:20240101T000000Z\r\nDTSTART:20990105T090000Z\r\nDTEND:20990105T100000Z\r\nSEQUENCE:0\r\nSUMMARY:draintitle-canary\r\nLOCATION:drainloc-canary\r\nDESCRIPTION:draindesc-canary\r\nORGANIZER:mailto:key1@example.com\r\nATTENDEE;CN=draincn-canary;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:key2@example.com\r\nATTENDEE:mailto:drainaddr-canary@remote.test\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

/// A future invitation organized by the key account to a local non-key
/// account, stored sealed. The attendee is `SCHEDULE-AGENT=CLIENT` (iMIP
/// spec question 7): plain is of iMIP's mail class, and a mailed invitation
/// would put `sched-canary` in plain's mailbox, calendar and search index in
/// the clear (exposure the spec accepts for a plain local recipient), where
/// the whole-store scan reports it; with the client scheduling, upstream's
/// builder makes no message for it, so nothing is sent and the event still
/// tests the organizer's sealed copy.
const SCHED_EVENT: &str = concat!(
    "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//t//EN\r\nBEGIN:VEVENT\r\n",
    "UID:leak-sched\r\nDTSTAMP:20240101T000000Z\r\nDTSTART:20990102T090000Z\r\n",
    "DTEND:20990102T100000Z\r\nSUMMARY:sched-canary\r\n",
    "ORGANIZER:mailto:key2@example.com\r\n",
    "ATTENDEE;PARTSTAT=NEEDS-ACTION;RSVP=TRUE;SCHEDULE-AGENT=CLIENT:mailto:plain@example.com\r\n",
    "END:VEVENT\r\nEND:VCALENDAR\r\n"
);

/// A key organizer's invitation to the module's key account (plan 9's
/// fan-out): canaries in the title, location, description, the attendees'
/// display names and an external attendee's address (status 5.3, nothing
/// sent).
const FANOUT_EVENT: &str = concat!(
    "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//t//EN\r\nBEGIN:VEVENT\r\n",
    "UID:leak-fanout\r\nDTSTAMP:20240101T000000Z\r\nDTSTART:20990104T090000Z\r\n",
    "DTEND:20990104T100000Z\r\nSUMMARY:fanoutsum-canary\r\n",
    "LOCATION:fanoutloc-canary\r\nDESCRIPTION:fanoutdesc-canary\r\n",
    "ORGANIZER:mailto:key1@example.com\r\n",
    "ATTENDEE;CN=fanoutcn-canary;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:key2@example.com\r\n",
    // Under 75 octets, so no fold can split the address canary in a text form.
    "ATTENDEE;CN=fanoutextcn-canary:mailto:fanoutaddr-canary@remote.test\r\n",
    "END:VEVENT\r\nEND:VCALENDAR\r\n"
);

/// Inbox items planted for the scan (invitations spec 11): a pending REQUEST
/// to key2 with key2's pair, key2's pending REPLY from plain, a drained item.
const ITIP_REQUEST: &str = concat!(
    "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//t//EN\r\nMETHOD:REQUEST\r\nBEGIN:VEVENT\r\n",
    "UID:leak-itip-request\r\nDTSTAMP:20240101T000000Z\r\nDTSTART:20990102T090000Z\r\n",
    "DTEND:20990102T100000Z\r\nSEQUENCE:0\r\nSUMMARY:itip-request-canary\r\n",
    "ORGANIZER:mailto:plain@example.com\r\n",
    "ATTENDEE;CN=itip-request-canary:mailto:key2@example.com\r\n",
    "END:VEVENT\r\nEND:VCALENDAR\r\n"
);
const ITIP_REPLY: &str = concat!(
    "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//t//EN\r\nMETHOD:REPLY\r\nBEGIN:VEVENT\r\n",
    "UID:leak-sched\r\nDTSTAMP:20240101T000000Z\r\nDTSTART:20990102T090000Z\r\n",
    "SEQUENCE:0\r\nORGANIZER:mailto:key2@example.com\r\n",
    "ATTENDEE;PARTSTAT=ACCEPTED:mailto:plain@example.com\r\n",
    "COMMENT:itip-reply-canary\r\n",
    "END:VEVENT\r\nEND:VCALENDAR\r\n"
);
const ITIP_DRAINED: &str = concat!(
    "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//t//EN\r\nMETHOD:REQUEST\r\nBEGIN:VEVENT\r\n",
    "UID:leak-itip-drained\r\nDTSTAMP:20240101T000000Z\r\nDTSTART:20990103T090000Z\r\n",
    "DTEND:20990103T100000Z\r\nSEQUENCE:0\r\nSUMMARY:itip-drained-canary\r\n",
    "ORGANIZER:mailto:plain@example.com\r\n",
    "ATTENDEE:mailto:key2@example.com\r\n",
    "END:VEVENT\r\nEND:VCALENDAR\r\n"
);
/// Tokens planted with them (16 ASCII bytes each).
const TOKEN_REQUEST: [u8; 16] = *b"za-tok-request-1";
const TOKEN_REPLY: [u8; 16] = *b"za-tok-reply-002";
const TOKEN_EVENT_A: [u8; 16] = *b"za-tok-event-a03";
const TOKEN_EVENT_B: [u8; 16] = *b"za-tok-event-b04";

/// Archive marker bits (`store/src/write/serialize.rs`, private there).
const ARCHIVE_MAGIC_MARKER: u8 = 1 << 7;
const ARCHIVE_LZ4_COMPRESSED: u8 = 1 << 4;
/// Largest decompressed size the scanner accepts for a value that merely
/// looks like an LZ4 archive, so arbitrary bytes cannot ask for gigabytes.
const MAX_DECODED_LEN: usize = 64 * 1024 * 1024;

/// `MetadataClass::Shared` and `Private`'s key bytes (`store/src/write/
/// metadata.rs`, crate-private there); `VIEWER` and `OWNER` are public.
const METADATA_SHARED: u8 = 0;
const METADATA_PRIVATE: u8 = 1;
/// The length of a `Viewer` or `Owner` counter (`ViewerState`: a change id
/// and a container count).
const METADATA_COUNTER_LEN: usize = U64_LEN + U32_LEN;

/// The `System` subspace's kinds (`SystemKind`, `store/src/write/key.rs`).
const SYSTEM_SCHEMA_VERSION: u8 = 0x00;
const SYSTEM_NODE_ID: u8 = 0x01;
/// A UID lease's key length (`common::za::lease::LEASE_KEY_LEN`).
const LEASE_KEY_LEN: usize = 1 + U32_LEN + 32;

/// A search-queue entry's key length: the index byte, the partition and the
/// document id (u32 BE) and the creation id (u64 BE).
const QUEUE_ENTRY_LEN: usize = 1 + U32_LEN * 2 + U64_LEN;

/// What one scan saw. The counters let the caller prove the scanner was
/// not blind: a wrong key layout would decode nothing and find nothing.
#[derive(Debug, Default)]
pub struct Scan {
    pub violations: Vec<String>,
    pub records: usize,
    pub archives: usize,
    pub blobs: usize,
    pub index_blobs: usize,
    pub manifests: usize,
    /// The account's token records (release 6, field 153).
    pub token_records: usize,
    /// Records of the internal search store's `SearchTerm` and
    /// `SearchDocument` subspaces, and those of the account.
    pub search_records: usize,
    pub search_account_records: usize,
    /// The account's search-queue entries, markers and status keys.
    pub queue_records: usize,
    /// The account's object-metadata records (containers and counters).
    pub metadata_records: usize,
    /// The account's `IndexProperty` and `Immutable` records.
    pub index_properties: usize,
    pub immutables: usize,
    pub events: usize,
    pub calendars: usize,
    pub items: usize,
    pub item_keys: usize,
    pub item_extras: usize,
    /// Pending items whose root ends `X-ZA-SENDER` then `X-ZA-KEY`
    /// (release 5: mail-borne items).
    pub item_senders: usize,
    pub emails: usize,
    /// Message metadata rows of the account that are stubs.
    pub stubs: usize,
    /// Hits of `VISIBLE_CANARIES`, which are not violations.
    pub found: Vec<String>,
    /// Temporary blob links held by the account and queued messages for it
    /// (mail spec 11: no staged blob, sample hold or queue blob once
    /// delivery completes). Violations only once the caller has waited for
    /// delivery (`wait_for_delivery`), which the scan cannot know: a scan
    /// taken while mail is in flight sees them legitimately.
    pub undelivered: Vec<String>,
}

fn all_canaries() -> Vec<&'static str> {
    CANARIES
        .iter()
        .chain(EXTRA_CANARIES.iter())
        .copied()
        .collect()
}

fn find_canaries(bytes: &[u8], what: &str, how: &str, scan: &mut Scan) {
    check_canaries(bytes, what, how, false, scan);
}

fn check_canaries(bytes: &[u8], what: &str, how: &str, private: bool, scan: &mut Scan) {
    let text = String::from_utf8_lossy(bytes);
    for canary in all_canaries() {
        if text.contains(canary) {
            scan.violations
                .push(format!("{what}: {how} contains {canary}"));
        }
    }
    for canary in VISIBLE_CANARIES {
        if text.contains(canary) {
            let hits = if private {
                &mut scan.violations
            } else {
                &mut scan.found
            };
            hits.push(format!("{what}: {how} contains {canary}"));
        }
    }
}

/// A subspace's character in a violation's text (`'p'`, `'c'`, ...).
fn subspace_char(subspace: Subspace) -> char {
    char::from(subspace.byte())
}

/// The key of a per-document value of the account (`Property`,
/// `Immutable`): account id (u32 BE) | collection | field | document id
/// (u32 BE).
pub fn document_key(
    account_id: u32,
    collection: Collection,
    field: u8,
    document_id: u32,
) -> Vec<u8> {
    let mut key = account_id.to_be_bytes().to_vec();
    key.push(collection as u8);
    key.push(field);
    key.extend_from_slice(&document_id.to_be_bytes());
    key
}

/// The `Property` key of an archive (`Field::ARCHIVE`).
fn archive_key(account_id: u32, collection: Collection, document_id: u32) -> Vec<u8> {
    document_key(
        account_id,
        collection,
        u8::from(Field::ARCHIVE),
        document_id,
    )
}

/// The `Immutable` key of a message's metadata row (`EmailField::Metadata`).
fn metadata_row_key(account_id: u32, document_id: u32) -> Vec<u8> {
    document_key(
        account_id,
        Collection::Email,
        u8::from(EmailField::Metadata),
        document_id,
    )
}

/// Mail spec 5.2 and 6.1: the metadata row (`EmailField::Metadata`, in the
/// immutable class at 1.0) of a key account's message is a stub: its header
/// section is the sealed bundle (the format byte first) and its structure is
/// exactly `stub_structure` for that bundle and the sealed blob, the row
/// `seal_stub` writes: one binary root part, no preview, no attachment, no
/// header entry. Counts the stubs.
fn check_email(value: &[u8], what: &str, violations: &mut Vec<String>, stubs: &mut usize) {
    let row = match MetadataRow::deserialize(value) {
        Ok(row) => row,
        Err(err) => {
            violations.push(format!("{what}: metadata row does not decode: {err:?}"));
            return;
        }
    };
    if !is_stub(&row).unwrap_or(false) {
        violations.push(format!("{what}: plaintext metadata row"));
        return;
    }
    *stubs += 1;
    let rebuilt =
        row.raw_headers()
            .ok()
            .zip(row.unarchive().ok())
            .and_then(|(bundle, metadata)| {
                MetadataRow::encode(
                    stub_structure(metadata.blob_hash(), bundle.len(), metadata.blob_size()),
                    &bundle,
                )
                .ok()
            });
    if rebuilt.as_deref() != Some(value) {
        violations.push(format!(
            "{what}: stub whose structure is not the sealed stub's"
        ));
    }
}

/// Mail spec 5.4 and the `IndexProperty` rule (module documentation): the
/// account's index properties, keyed account id | collection | property |
/// kind | ... (`store/src/write/key.rs`).
fn check_index_property(key: &[u8], what: &str, violations: &mut Vec<String>) {
    let collection = key.get(U32_LEN).copied().map(Collection::from);
    let property = key.get(U32_LEN + 1).copied();
    let kind = key.get(U32_LEN + 2).copied();
    let hash = Some(IndexPropertyClass::KIND_HASH);
    let integer = Some(IndexPropertyClass::KIND_INTEGER);
    match (collection, property, kind) {
        (Some(Collection::Email), Some(p), k)
            if p == u8::from(EmailField::Threading) && k == hash =>
        {
            violations.push(format!("{what}: threading key of the account"))
        }
        (Some(Collection::Mailbox), Some(p), k)
            if p == u8::from(MailboxField::Name) && k == hash => {}
        (Some(Collection::SieveScript), Some(p), k)
            if p == u8::from(SieveField::SeenId) && k == hash => {}
        (Some(Collection::EmailSubmission), Some(p), k)
            if (p == u8::from(EmailSubmissionField::Metadata)
                || p == u8::from(EmailSubmissionField::DeliveryResult))
                && k == integer => {}
        _ => violations.push(format!(
            "{what}: unclassified index property of the account"
        )),
    }
}

/// The `Immutable` rule: the account's message rows are stubs and its sort
/// keys empty; nothing else of the account is immutable.
fn check_immutable(key: &[u8], value: &[u8], what: &str, scan: &mut Scan) {
    let is_email = key.get(U32_LEN) == Some(&(Collection::Email as u8));
    let field = key.get(U32_LEN + 1).copied();
    if is_email && field == Some(u8::from(EmailField::Metadata)) {
        check_email(value, what, &mut scan.violations, &mut scan.stubs);
    } else if is_email && field == Some(u8::from(EmailField::SortKeys)) {
        if value != MessageSortKeys::default().serialize().as_slice() {
            scan.violations
                .push(format!("{what}: sort keys with content"));
        }
    } else {
        scan.violations.push(format!(
            "{what}: unclassified immutable record of the account"
        ));
    }
}

/// The search store's rules (module documentation). A key of an
/// account-partitioned index starts with the index byte and the account id
/// (u32 BE); a `Document` key then holds the document id, a `Term` key the
/// term group, the term, its length, the field and the block id. Tracing
/// keys are global and carry no account.
fn check_search(
    subspace: Subspace,
    key: &[u8],
    value: &[u8],
    account_id: u32,
    what: &str,
    scan: &mut Scan,
) {
    scan.search_records += 1;
    let Some(index) = key.first().copied().and_then(SearchIndex::try_from_u8) else {
        scan.violations
            .push(format!("{what}: search record of an unknown index"));
        return;
    };
    if index == SearchIndex::Tracing
        || key.get(1..1 + U32_LEN) != Some(account_id.to_be_bytes().as_slice())
    {
        return;
    }
    scan.search_account_records += 1;
    match (index, subspace) {
        (SearchIndex::Calendar, _) => scan.violations.push(format!(
            "{what}: calendar search index entry of the account"
        )),
        (SearchIndex::Email, Subspace::SearchTerm) => scan
            .violations
            .push(format!("{what}: search term of the account")),
        (SearchIndex::Email, _) => {
            if key.len() != 1 + U32_LEN * 2 {
                scan.violations
                    .push(format!("{what}: search document key shape"));
            } else if value != IDS_ONLY_DOCUMENT {
                scan.violations
                    .push(format!("{what}: search document with terms"));
            }
        }
        // Ruling 65: the Contacts and File builders index plaintext for
        // every account, as at 0.16.
        _ => {}
    }
}

/// The `SearchQueue` rule (module documentation): an entry's key is the
/// index byte, the partition, the document id and the creation id, and its
/// value the action; a control key is `QUEUE_CONTROL`, the index byte, the
/// partition and the kind.
fn check_search_queue(key: &[u8], value: &[u8], account_id: u32, what: &str, scan: &mut Scan) {
    let account = account_id.to_be_bytes();
    if key.first() == Some(&SearchIndexClass::QUEUE_CONTROL) {
        let index = key.get(1).copied().and_then(SearchIndex::try_from_u8);
        if index.is_none_or(|index| index == SearchIndex::Tracing)
            || key.get(2..2 + U32_LEN) != Some(account.as_slice())
        {
            return;
        }
        scan.queue_records += 1;
        match key.get(2 + U32_LEN).copied() {
            Some(SearchIndexClass::CONTROL_INDEX) if key.len() == U32_LEN + 3 => {
                if !value.is_empty() {
                    scan.violations
                        .push(format!("{what}: queue marker with a value"));
                }
            }
            Some(SearchIndexClass::CONTROL_STATUS) if key.len() == U32_LEN + 3 => {
                if SearchIndexStatus::deserialize(value).is_err() {
                    scan.violations
                        .push(format!("{what}: queue status does not decode"));
                }
            }
            _ => scan
                .violations
                .push(format!("{what}: unclassified queue control key")),
        }
        return;
    }
    let index = key.first().copied().and_then(SearchIndex::try_from_u8);
    if index.is_none_or(|index| index == SearchIndex::Tracing)
        || key.get(1..1 + U32_LEN) != Some(account.as_slice())
    {
        return;
    }
    scan.queue_records += 1;
    if key.len() != QUEUE_ENTRY_LEN {
        scan.violations
            .push(format!("{what}: queue entry key shape"));
    }
    if !matches!(value, [0] | [1]) {
        scan.violations
            .push(format!("{what}: queue entry carries more than its action"));
    }
}

/// The `System` rule (module documentation).
fn check_system(key: &[u8], what: &str, violations: &mut Vec<String>) {
    match key.first().copied() {
        Some(SYSTEM_SCHEMA_VERSION) | Some(SYSTEM_NODE_ID) => {}
        Some(ZA_UID_LEASE_PREFIX) if key.len() == LEASE_KEY_LEN => {}
        _ => violations.push(format!("{what}: unclassified system record")),
    }
}

/// An object-metadata record of the account (`Collection::Metadata` in the
/// `Property` subspace): account id | `Collection::Metadata` | class byte,
/// then for `Shared` the collection and the document id, for `Private` the
/// viewer, the collection and the document id, for `Viewer` the collection
/// and the viewer, for `Owner` the owner and the collection.
struct MetadataRecord {
    what: String,
    key: Vec<u8>,
    value: Vec<u8>,
    /// A `Private` record of another owner whose viewer is the account.
    foreign: bool,
}

/// A metadata key's length for `Shared`, `Viewer` and `Owner` records
/// (account | `Collection::Metadata` | class | collection and document,
/// collection and viewer, or owner and collection).
const METADATA_KEY_LEN: usize = U32_LEN + 3 + U32_LEN;
/// A `Private` record's key length (owner | `Collection::Metadata` | class
/// | viewer | collection | document).
const METADATA_PRIVATE_KEY_LEN: usize = U32_LEN * 3 + 3;

/// Whether `key` (a `Property` record) is another owner's `Private`
/// container whose viewer is `account_id`.
fn is_foreign_private(key: &[u8], account_id: u32) -> bool {
    key.len() == METADATA_PRIVATE_KEY_LEN
        && key.get(U32_LEN) == Some(&(Collection::Metadata as u8))
        && key.get(U32_LEN + 1) == Some(&METADATA_PRIVATE)
        && key.get(U32_LEN + 2..U32_LEN * 2 + 2) == Some(account_id.to_be_bytes().as_slice())
}

/// The object-metadata rule (module documentation). A `Shared` container is
/// read through the server's container reader, which decompresses it.
async fn check_metadata(
    test: &TestServer,
    account_id: u32,
    record: &MetadataRecord,
    scan: &mut Scan,
) {
    let what = record.what.as_str();
    let key = record.key.as_slice();
    scan.metadata_records += 1;
    if record.foreign {
        scan.violations.push(format!(
            "{what}: private metadata container of a key account on another account's object"
        ));
        return;
    }
    match key.get(U32_LEN + 1).copied() {
        Some(METADATA_SHARED) if key.len() == U32_LEN + 3 + U32_LEN => {
            let collection = Collection::from(key[U32_LEN + 2]);
            let document_id = u32::from_be_bytes(key[U32_LEN + 3..].try_into().unwrap());
            match collection {
                Collection::Calendar | Collection::CalendarEvent => {
                    match test
                        .server
                        .metadata_container(account_id, collection, document_id)
                        .await
                    {
                        Ok(Some(container)) => {
                            let bytes = container.view().as_bytes().to_vec();
                            find_canaries(&bytes, what, "decoded container", scan);
                            if !is_sealed_container(&bytes) {
                                scan.violations
                                    .push(format!("{what}: unsealed shared container"));
                            }
                        }
                        Ok(None) => {}
                        Err(err) => scan
                            .violations
                            .push(format!("{what}: shared container does not decode: {err:?}")),
                    }
                }
                // DAV dead properties of contacts and files, in the clear.
                Collection::AddressBook | Collection::ContactCard | Collection::FileNode => {}
                // A mailbox's, message's or Sieve script's container, a
                // server-level IMAP annotation (`Collection::Principal`) or
                // any other: object metadata, refused for a key account.
                _ => scan
                    .violations
                    .push(format!("{what}: object metadata of a key account")),
            }
        }
        Some(METADATA_PRIVATE) => scan.violations.push(format!(
            "{what}: private metadata container of a key account"
        )),
        Some(class @ (MetadataClass::VIEWER | MetadataClass::OWNER)) => {
            // `Viewer`: collection | viewer; `Owner`: owner | collection.
            let collection = match class {
                MetadataClass::VIEWER => key.get(U32_LEN + 2),
                _ => key.get(U32_LEN * 2 + 2),
            }
            .map(|collection| Collection::from(*collection));
            let state = (record.value.len() == METADATA_COUNTER_LEN)
                .then(|| ViewerState::deserialize(&record.value).ok())
                .flatten();
            match (key.len(), collection, state) {
                (METADATA_KEY_LEN, Some(collection), Some(state))
                    if !matches!(collection, Collection::None | Collection::Metadata) =>
                {
                    if state.containers > 0 {
                        scan.violations.push(format!(
                            "{what}: metadata counter of private containers ({} counted)",
                            state.containers
                        ));
                    }
                }
                _ => scan
                    .violations
                    .push(format!("{what}: metadata counter shape")),
            }
        }
        _ => scan
            .violations
            .push(format!("{what}: unclassified metadata record")),
    }
}

/// Which of the fork's carriers `entry` is, if any. `X-ZA-SENDER` (release 5,
/// iMIP spec 4.2) is a pending inbox item's carrier: `check_tree` reports it
/// anywhere else (an event, a timezone, a component other than the root) as
/// misplaced, as it reports `X-ZA-EXTRA` there.
fn carrier_kind(entry: &ICalendarEntry) -> Option<&'static str> {
    match &entry.name {
        ICalendarProperty::Other(n) => [SEALED_PROP, KEY_PROP, EXTRA_PROP, SENDER_PROP]
            .into_iter()
            .find(|c| n.eq_ignore_ascii_case(c)),
        _ => None,
    }
}

/// Visibility of every non-carrier entry and parameter, and the carrier
/// layout the sealer writes: no parameters on a carrier, `X-ZA-SEALED` only
/// as the last entry of its component, and (events) the root ending with
/// `X-ZA-EXTRA` (if any) then `X-ZA-KEY`. A custom timezone has no
/// `X-ZA-KEY` or `X-ZA-EXTRA`.
fn check_tree(tree: &ICalendar, what: &str, is_event: bool, violations: &mut Vec<String>) {
    if is_event && tree.components.is_empty() {
        violations.push(format!("{what}: missing {KEY_PROP}"));
    }
    for (index, component) in tree.components.iter().enumerate() {
        let mut body = component.entries.as_slice();
        if is_event && index == 0 {
            match body.split_last() {
                Some((last, rest)) if carrier_kind(last) == Some(KEY_PROP) => {
                    body = rest;
                    if let Some((last, rest)) = body.split_last()
                        && carrier_kind(last) == Some(EXTRA_PROP)
                    {
                        body = rest;
                    }
                }
                _ => violations.push(format!("{what}: missing {KEY_PROP}")),
            }
        }
        for (position, entry) in body.iter().enumerate() {
            match carrier_kind(entry) {
                Some(SEALED_PROP) if position + 1 == body.len() => {}
                Some(kind) => violations.push(format!(
                    "{what}: component {index} has misplaced carrier {kind} at entry {position}"
                )),
                None => {
                    // Field policy 2 (upgrade design, "Privacy flags"): the
                    // predicate takes the entry, since CLASS is visible only
                    // with a standard value on VEVENT, VTODO and VJOURNAL.
                    if !is_visible_entry(&component.component_type, entry) {
                        violations.push(format!(
                            "{what}: component {index} ({:?}) has sealed-class property {:?}",
                            component.component_type, entry.name
                        ));
                    }
                    // The scanner's own CLASS rule, independent of the
                    // product's predicate: a visible CLASS holds exactly one
                    // standard classification, on an event, task or journal.
                    if entry.name == calcard::icalendar::ICalendarProperty::Class
                        && !(matches!(
                            component.component_type,
                            calcard::icalendar::ICalendarComponentType::VEvent
                                | calcard::icalendar::ICalendarComponentType::VTodo
                                | calcard::icalendar::ICalendarComponentType::VJournal
                        ) && matches!(
                            entry.values.as_slice(),
                            [calcard::icalendar::ICalendarValue::Classification(
                                calcard::icalendar::ICalendarClassification::Public
                                    | calcard::icalendar::ICalendarClassification::Private
                                    | calcard::icalendar::ICalendarClassification::Confidential
                            )]
                        ))
                    {
                        violations.push(format!(
                            "{what}: component {index} has a visible non-standard CLASS {:?}",
                            entry.values
                        ));
                    }
                    for param in entry.params.iter() {
                        if !is_visible_parameter(&param.name) {
                            violations.push(format!(
                                "{what}: component {index} {:?} has sealed-class parameter {:?}",
                                entry.name, param.name
                            ));
                        }
                    }
                }
            }
        }
        for entry in component.entries.iter() {
            if let Some(kind) = carrier_kind(entry)
                && !entry.params.is_empty()
            {
                violations.push(format!(
                    "{what}: component {index} carrier {kind} has parameters"
                ));
            }
        }
    }
}

/// An event of a key account at 1.0 (Task 6: the 1.0 event pair,
/// `ZaEvent`): the row holds no display name (it rides in the sealed
/// bundle), the content no per-account preference (decision 7, part 4c),
/// and the content's tree is sealed. Dead properties left the records at
/// 1.0; the object-metadata rule checks their containers.
fn check_event(event: &ZaEvent, what: &str, violations: &mut Vec<String>) {
    if event.meta.display_name.is_some() {
        violations.push(format!("{what}: display_name not empty"));
    }
    if !event.content.preferences.is_empty() {
        violations.push(format!("{what}: event preferences not empty"));
    }
    check_tree(&event.content.data.event, what, true, violations);
}

/// Whether the root's last two entries are `X-ZA-EXTRA` then `X-ZA-KEY`.
/// Events keep this form (`X-ZA-SENDER` on an event is a stray carrier):
/// `ends_carrier_then_key` is its general form, for an item's one carrier.
fn ends_extra_then_key(tree: &ICalendar) -> bool {
    ends_carrier_then_key(tree, EXTRA_PROP)
}

/// Whether the root's last two entries are `carrier` then `X-ZA-KEY`.
fn ends_carrier_then_key(tree: &ICalendar, carrier: &str) -> bool {
    tree.components.first().is_some_and(|root| {
        matches!(
            root.entries.as_slice(),
            [.., entry, key]
                if carrier_kind(entry) == Some(carrier) && carrier_kind(key) == Some(KEY_PROP)
        )
    })
}

/// A mail-borne item's `X-ZA-SENDER` bundle (iMIP spec 4.2): one format 1
/// bundle, `format || nonce || ciphertext || tag` over the sender's address
/// padded to one 256-byte unit (`seal_bytes`), so every sender's carrier has
/// the same length and the carrier reveals nothing of the address. A sender
/// of more than 252 bytes would take a second unit; no address the suite
/// delivers does.
const SENDER_BUNDLE_LEN: usize = 1 + NONCE_LEN + TAG_LEN + PAD;

/// The carrier's shape: one text value of the standard base64 of a
/// `SENDER_BUNDLE_LEN` bundle in format 1.
fn check_sender_carrier(entry: &ICalendarEntry, what: &str, violations: &mut Vec<String>) {
    let bundle = match entry.values.as_slice() {
        [value] => value
            .as_text()
            .and_then(|text| STANDARD.decode(text.trim()).ok()),
        _ => None,
    };
    match bundle {
        Some(bundle) if bundle.len() == SENDER_BUNDLE_LEN && bundle[0] == FORMAT_V1 => {}
        Some(bundle) => violations.push(format!(
            "{what}: {SENDER_PROP} bundle is not one format 1 padding unit ({} bytes, format {:?})",
            bundle.len(),
            bundle.first()
        )),
        None => violations.push(format!("{what}: {SENDER_PROP} is not one base64 value")),
    }
}

/// An inbox item (invitations spec 9) at 1.0: a row and a content record
/// (ruling 13). The content is `Itip` with no plaintext snapshot
/// (`item_message`), and its message tree ends with `X-ZA-KEY` and, before
/// it, at most one of `X-ZA-RSVP-TOKEN` (visible, a pending reply),
/// `X-ZA-EXTRA` or `X-ZA-SENDER` (release 5, a mail-borne item's sealed
/// sender, one padding unit), and none once drained (pending bit clear); the
/// rest as `check_tree` checks any component. The row names no address
/// (iMIP spec 4.2, D4): `CalendarAddress("")` is a mail-borne item, and a
/// pending one carries `X-ZA-SENDER` exactly when its row says so. Returns
/// whether the item carries its key envelope.
fn check_item(
    item: &CalendarEventNotification,
    content: &CalendarEventNotificationContent,
    what: &str,
    violations: &mut Vec<String>,
) -> bool {
    let Some(message) = item_message(content) else {
        violations.push(format!(
            "{what}: inbox item with a plaintext snapshot or upstream content"
        ));
        return false;
    };
    let mut tree = message.clone();
    let pending = item.flags & EVENT_NOTIFICATION_ZA_PENDING != 0;
    // The row names no address (D4): a mail-borne item's `changed_by` is the
    // empty address, a fan-out item's a principal id.
    let mail_borne = item.changed_by == ChangedBy::CalendarAddress(String::new());
    if let ChangedBy::CalendarAddress(address) = &item.changed_by
        && !address.is_empty()
    {
        violations.push(format!("{what}: inbox row names an address"));
    }
    let has_key = tree
        .components
        .first()
        .and_then(|root| root.entries.last())
        .is_some_and(|e| carrier_kind(e) == Some(KEY_PROP));
    if !has_key {
        violations.push(format!("{what}: missing {KEY_PROP}"));
    } else {
        let expected = if pending { (2, 106) } else { (1, 74) };
        if !key_envelope(message)
            .is_some_and(|b| b.len() == expected.1 && b[..2] == [1, expected.0])
        {
            violations.push(format!("{what}: inbox envelope state mismatch"));
        }
        let root = &mut tree.components[0].entries;
        root.pop();
        let carrier = root.last().and_then(|e| match carrier_kind(e) {
            Some(carrier @ (EXTRA_PROP | SENDER_PROP)) => Some(carrier),
            _ if matches!(&e.name, ICalendarProperty::Other(n) if n.eq_ignore_ascii_case(RSVP_TOKEN_PROP)) => {
                Some(RSVP_TOKEN_PROP)
            }
            _ => None,
        });
        if let Some(carrier) = carrier {
            if !pending {
                violations.push(format!("{what}: drained item carries {carrier}"));
            }
            if carrier == SENDER_PROP {
                check_sender_carrier(root.last().unwrap(), what, violations);
            }
            root.pop();
        }
        // A pending mail-borne item carries exactly `X-ZA-SENDER`; no other
        // pending item does (only mail delivery writes it, spec 4.2).
        if pending && mail_borne != (carrier == Some(SENDER_PROP)) {
            violations.push(if mail_borne {
                format!("{what}: pending mail-borne item without {SENDER_PROP}")
            } else {
                format!("{what}: pending item with {SENDER_PROP} and a principal row")
            });
        }
    }
    check_tree(&tree, what, false, violations);
    has_key
}

/// Keyless correspondence only: this does not authenticate encrypted ring payloads,
/// the owner ledger, keys, or associated data.
type CalendarHeaders = BTreeMap<u32, Option<groupware::calendar::sharing::format::OwnerRingHeader>>;

fn key_envelope(tree: &ICalendar) -> Option<Vec<u8>> {
    let entry = tree.components.first()?.entries.last()?;
    if carrier_kind(entry) != Some(KEY_PROP) || entry.values.len() != 1 {
        return None;
    }
    STANDARD.decode(entry.values[0].as_text()?).ok()
}

fn check_event_domain(
    event: &ZaEvent,
    calendars: &CalendarHeaders,
    what: &str,
    violations: &mut Vec<String>,
) {
    let envelope = key_envelope(&event.content.data.event);
    let names = &event.meta.names;
    if names.is_empty() {
        violations.push(format!("{what}: event parent calendar missing"));
    }
    for name in names {
        let Some(header) = calendars.get(&name.parent_id) else {
            violations.push(format!("{what}: event parent calendar missing"));
            continue;
        };
        if let Some(header) = header {
            if names.len() != 1 {
                violations.push(format!("{what}: shared event must have one parent"));
            }
            match envelope.as_deref() {
                Some(bytes) if bytes.len() == 82 && bytes[..2] == [1, 3] => {
                    let calendar = u32::from_be_bytes(bytes[2..6].try_into().unwrap());
                    let generation = u32::from_be_bytes(bytes[6..10].try_into().unwrap());
                    if calendar != name.parent_id {
                        violations.push(format!("{what}: shared event calendar mismatch"));
                    }
                    if !header.generations.contains(&generation) {
                        violations.push(format!("{what}: shared event generation not listed"));
                    }
                }
                _ => violations.push(format!("{what}: shared event requires CK envelope")),
            }
        } else if !envelope
            .as_deref()
            .is_some_and(|bytes| bytes.len() == 74 && bytes[..2] == [1, 1])
        {
            violations.push(format!("{what}: unshared event requires account envelope"));
        }
    }
}

fn check_calendar(
    calendar: &Calendar,
    account_id: u32,
    calendar_id: u32,
    key_accounts: &std::collections::BTreeSet<u32>,
    what: &str,
    violations: &mut Vec<String>,
) -> Option<groupware::calendar::sharing::format::OwnerRingHeader> {
    use groupware::calendar::sharing::{
        format::{parse_grant_header, parse_owner_header},
        mutations::ZaShareLevel,
    };
    let mut principals = std::collections::BTreeSet::new();
    for p in &calendar.preferences {
        if !principals.insert(p.account_id) {
            violations.push(format!("{what}: duplicate preference principal"));
        }
    }
    let Some(pref) = calendar
        .preferences
        .iter()
        .find(|p| p.account_id == account_id)
    else {
        violations.push(format!("{what}: collection without owner preferences"));
        return None;
    };
    if !pref.name.starts_with(COLLECTION_MARKER) {
        if calendar.preferences.iter().any(|p| {
            p.description.is_some()
                || p.color.is_some()
                || matches!(p.time_zone, Timezone::Custom(_))
        }) || calendar.preferences.len() != 1
            || !calendar.acls.is_empty()
        {
            violations.push(format!("{what}: unsealed collection with user data"));
        }
        return None;
    }
    if calendar
        .preferences
        .iter()
        .any(|p| p.description.is_some() || p.color.is_some())
    {
        violations.push(format!("{what}: sealed collection with plaintext fields"));
    }
    for p in &calendar.preferences {
        if let Timezone::Custom(tz) = &p.time_zone {
            check_tree(tz, what, false, violations);
        }
    }
    let parts = pref
        .name
        .strip_prefix(COLLECTION_MARKER)
        .unwrap()
        .split('|')
        .collect::<Vec<_>>();
    let bytes = STANDARD.decode(parts[0]).unwrap_or_default();
    if parts.len() == 2 && bytes.len() == 74 && bytes[..2] == [1, 1] {
        if calendar.preferences.len() != 1 || !calendar.acls.is_empty() {
            violations.push(format!(
                "{what}: unshared collection with foreign preferences or ACL"
            ));
        }
        return None;
    }
    if parts.len() != 5 {
        violations.push(format!("{what}: owner carrier shape"));
        return None;
    }
    let header = match parse_owner_header(&bytes) {
        Ok(h) => h,
        Err(_) => {
            violations.push(format!("{what}: owner ring header malformed"));
            return None;
        }
    };
    if header.calendar_id != calendar_id {
        violations.push(format!("{what}: owner ring calendar mismatch"));
    }
    let mut acl_principals = std::collections::BTreeSet::new();
    for acl in &calendar.acls {
        if !acl_principals.insert(acl.account_id) {
            violations.push(format!("{what}: duplicate ACL principal"));
        }
        if !key_accounts.contains(&acl.account_id) {
            violations.push(format!(
                "{what}: ACL principal is not a current key account"
            ));
        }
        if acl.account_id == account_id || ZaShareLevel::from_bitmap(acl.grants).is_none() {
            violations.push(format!("{what}: shared ACL bits"));
        }
    }
    principals.remove(&account_id);
    if principals != acl_principals {
        violations.push(format!("{what}: shared preference/ACL mismatch"));
    }
    for entry in &calendar.preferences {
        let Some(text) = entry.name.strip_prefix(COLLECTION_MARKER) else {
            violations.push(format!("{what}: grant carrier shape"));
            continue;
        };
        let entry_parts = text.split('|').collect::<Vec<_>>();
        if entry.account_id != account_id {
            if entry_parts.len() != 3 {
                violations.push(format!("{what}: grant carrier shape"));
                continue;
            }
            let grant = STANDARD
                .decode(entry_parts[0])
                .ok()
                .and_then(|b| parse_grant_header(&b).ok());
            if !grant.is_some_and(|g| {
                g.calendar_id == calendar_id
                    && g.domain_id == header.domain_id
                    && g.grantee_id == entry.account_id
                    && g.generations == header.generations
                    && g.rename_change_id == header.rename_change_id
                    && (!header.boundary_pending || g.boundary_pending)
            }) {
                violations.push(format!("{what}: grant header mismatch"));
            }
        }
        for index in if entry.account_id == account_id {
            vec![1, 3]
        } else {
            vec![1]
        } {
            let envelope = entry_parts.get(index).and_then(|p| STANDARD.decode(p).ok());
            if !envelope.is_some_and(|b| {
                b.len() == 82
                    && b[..2] == [1, 3]
                    && u32::from_be_bytes(b[2..6].try_into().unwrap()) == calendar_id
                    && header
                        .generations
                        .contains(&u32::from_be_bytes(b[6..10].try_into().unwrap()))
            }) {
                violations.push(format!("{what}: shared bundle envelope mismatch"));
            }
            if !entry_parts
                .get(index + 1)
                .and_then(|p| STANDARD.decode(p).ok())
                .is_some_and(|b| b.len() >= 41 && b[0] == 1)
            {
                violations.push(format!("{what}: sealed bundle shape"));
            }
        }
    }
    Some(header)
}

/// Decodes a value as a stored archive if it carries the archive marker.
/// An LZ4 archive starts with its decompressed size (little endian u32);
/// values that only look like one and claim a huge size are skipped. At 1.0
/// the store's decoder checks every trailer length itself
/// (`validate_marker_and_contents`), so a short value is not an archive.
fn try_archive(value: &[u8]) -> Option<Archive<ArchiveBytes>> {
    let marker = *value.last()?;
    if marker & ARCHIVE_MAGIC_MARKER == 0 {
        return None;
    }
    if marker & ARCHIVE_LZ4_COMPRESSED != 0 {
        let size = u32::from_le_bytes(value.get(..U32_LEN)?.try_into().ok()?) as usize;
        if size > MAX_DECODED_LEN {
            return None;
        }
    }
    <Archive<ArchiveBytes> as store::Deserialize>::deserialize(value).ok()
}

/// Every record of `subspace`, from the store that holds it: the internal
/// search store for `SearchTerm` and `SearchDocument` (none without one),
/// the data store for every other subspace.
async fn subspace_records(test: &TestServer, subspace: Subspace) -> Vec<(Vec<u8>, Vec<u8>)> {
    let store = match subspace {
        Subspace::SearchTerm | Subspace::SearchDocument => {
            match test.server.search_store().internal_fts() {
                Some(store) => store.clone(),
                None => return Vec::new(),
            }
        }
        _ => test.server.store().clone(),
    };
    let mut records: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    store
        .iterate(
            IterateParams::new(
                AnyKey {
                    subspace,
                    key: vec![0u8],
                },
                AnyKey {
                    subspace,
                    key: vec![u8::MAX; 64],
                },
            ),
            |key, value| {
                records.push((key.to_vec(), value.to_vec()));
                Ok(true)
            },
        )
        .await
        .unwrap();
    records
}

/// Release 6 spec 4.3: field 153 of principal document 0 parses as a token
/// record of the current version, within the caps, and every wrap it holds
/// is `WRAP_LEN` bytes. The record is read through `Server::za_token_read`,
/// whose raw bytes must be the scanned value.
async fn check_token_record(
    test: &TestServer,
    account_id: u32,
    key: &[u8],
    value: &[u8],
    what: &str,
    scan: &mut Scan,
) {
    if key[U32_LEN + 2..] != 0u32.to_be_bytes() {
        scan.violations
            .push(format!("{what}: field 153 is outside principal document 0"));
    }
    let read = test.server.za_token_read(account_id).await.unwrap();
    let record = match read.record {
        Some(record) if read.raw.as_deref() == Some(value) => record,
        _ => {
            scan.violations.push(format!(
                "{what}: field 153 does not parse as a token record"
            ));
            return;
        }
    };
    if record.version != TOKEN_RECORD_VERSION {
        scan.violations
            .push(format!("{what}: field 153 has version {}", record.version));
    }
    if record.grants.len() > MAX_KEYED_GRANTS {
        scan.violations.push(format!(
            "{what}: field 153 holds {} grants",
            record.grants.len()
        ));
    }
    for grant in &record.grants {
        let id = grant.grant_id;
        if grant.refresh.len() > MAX_REFRESH_ENTRIES {
            scan.violations.push(format!(
                "{what}: field 153 grant {id} holds {} refresh entries",
                grant.refresh.len()
            ));
        }
        if grant.access.len() > MAX_ACCESS_ENTRIES {
            scan.violations.push(format!(
                "{what}: field 153 grant {id} holds {} access entries",
                grant.access.len()
            ));
        }
        // A refresh entry's sealed next secret is made by the same
        // `wrap_key` primitive, so it is `WRAP_LEN` bytes too.
        for wrap in grant
            .refresh
            .iter()
            .flat_map(|entry| std::iter::once(&entry.wrap).chain(entry.next.as_ref()))
            .chain(grant.access.iter().map(|entry| &entry.wrap))
        {
            if wrap.len() != WRAP_LEN {
                scan.violations.push(format!(
                    "{what}: field 153 grant {id} holds a wrap of {} bytes",
                    wrap.len()
                ));
            }
        }
    }
}

/// The two records of a split document (1.0: an event or an inbox item is
/// a row, `Field::ARCHIVE`, and a content archive), as the walk finds them.
#[derive(Default)]
struct SplitRecords {
    row: Option<(String, Archive<ArchiveBytes>)>,
    content: Option<(String, Archive<ArchiveBytes>)>,
}

/// Walks every subspace and the account's mail. Returns what it saw and the
/// violations found for `account_id`.
pub async fn scan(test: &TestServer, account_id: u32) -> Scan {
    let store = test.server.store().clone();
    let archive_field = u8::from(Field::ARCHIVE);
    let event_content_field = u8::from(CalendarEventField::Content);
    let item_content_field = u8::from(CalendarNotificationField::Content);
    let mut scan = Scan::default();
    let mut blob_hashes: Vec<Vec<u8>> = Vec::new();
    let mut principal_links = BTreeSet::new();
    let principal_suffix = [
        account_id.to_be_bytes().as_slice(),
        &[Collection::Principal as u8],
        &0u32.to_be_bytes(),
    ]
    .concat();
    // Build the complete owner/calendar/header map before validating any event.
    let mut calendar_records = Vec::new();
    store
        .iterate(
            IterateParams::new(
                AnyKey {
                    subspace: Subspace::Property,
                    key: archive_key(account_id, Collection::Calendar, 0),
                },
                AnyKey {
                    subspace: Subspace::Property,
                    key: archive_key(account_id, Collection::Calendar, u32::MAX),
                },
            ),
            |key, value| {
                calendar_records.push((key.to_vec(), value.to_vec()));
                Ok(true)
            },
        )
        .await
        .unwrap();
    let mut stored_calendars = Vec::new();
    for (key, value) in calendar_records {
        let id = u32::from_be_bytes(key[key.len() - U32_LEN..].try_into().unwrap());
        // A malformed archive is scanner evidence, not a reason to panic before
        // the negative-control owner can restore its exact bytes.
        let calendar = try_archive(&value)
            .and_then(|archive| archive.deserialize_untrusted::<Calendar>().ok());
        if let Some(calendar) = calendar {
            stored_calendars.push((id, calendar));
        } else {
            scan.violations.push(format!(
                "calendar {account_id}/{id}: calendar archive does not decode"
            ));
        }
    }
    let mut key_accounts = BTreeSet::new();
    for (_, calendar) in &stored_calendars {
        for acl in &calendar.acls {
            if groupware::calendar::sharing::mutations::za_share_key_account(
                &test.server,
                acl.account_id,
            )
            .await
            .unwrap()
            {
                key_accounts.insert(acl.account_id);
            }
        }
    }
    let mut calendar_headers = CalendarHeaders::new();
    for (id, calendar) in &stored_calendars {
        let what = format!("calendar {account_id}/{id}");
        calendar_headers.insert(
            *id,
            check_calendar(
                calendar,
                account_id,
                *id,
                &key_accounts,
                &what,
                &mut scan.violations,
            ),
        );
    }

    let mut events: BTreeMap<u32, SplitRecords> = BTreeMap::new();
    let mut items: BTreeMap<u32, SplitRecords> = BTreeMap::new();
    let mut metadata = Vec::new();
    for &subspace in Subspace::ALL {
        for (key, value) in subspace_records(test, subspace).await {
            scan.records += 1;
            let what = format!("subspace {:?} key {:?}", subspace_char(subspace), key);
            find_canaries(&key, &what, "key", &mut scan);
            let of_account = key.get(..U32_LEN) == Some(account_id.to_be_bytes().as_slice());
            if subspace == Subspace::Property
                && of_account
                && key.len() == U32_LEN + 2 + U32_LEN
                && key[U32_LEN] == Collection::Principal as u8
                && key[U32_LEN + 1] == PrincipalField::ZeroAccessSearch as u8
            {
                scan.manifests += 1;
                if key[U32_LEN + 2..] != 0u32.to_be_bytes() {
                    scan.violations
                        .push(format!("{what}: field 152 is outside principal document 0"));
                }
                if let Err(err) = ManifestValue::decode_unverified(&value) {
                    scan.violations.push(format!(
                        "{what}: field 152 does not parse as a manifest: {err:?}"
                    ));
                }
                check_canaries(&value, &what, "manifest", true, &mut scan);
                continue;
            }
            // Release 6 spec 4.3 and 9.5: the token record holds only what
            // 4.3 lists, read through the product's own reader (no codec of
            // the record is public).
            if subspace == Subspace::Property
                && of_account
                && key.len() == U32_LEN + 2 + U32_LEN
                && key[U32_LEN] == Collection::Principal as u8
                && key[U32_LEN + 1] == PrincipalField::ZeroAccessTokens as u8
            {
                scan.token_records += 1;
                check_token_record(test, account_id, &key, &value, &what, &mut scan).await;
                check_canaries(&value, &what, "token record", true, &mut scan);
                continue;
            }
            // The link subspace precedes raw blobs in Subspace::ALL.
            // Even a clear canary in the outer representation of a scoped
            // index blob is forbidden. The decoded scan checks it again.
            check_canaries(
                &value,
                &what,
                "raw value",
                subspace == Subspace::Blobs && principal_links.contains(&key),
                &mut scan,
            );

            match subspace {
                // Blob contents are decoded after the walk, through the
                // server's configured blob store: the data store's own blob
                // subspace, or a filesystem or S3 store whose blobs only the
                // link records name (a link key starts with the blob hash).
                Subspace::Blobs => blob_hashes.push(key.clone()),
                Subspace::BlobLink if key.len() >= BLOB_HASH_LEN => {
                    let hash = &key[..BLOB_HASH_LEN];
                    blob_hashes.push(hash.to_vec());
                    if key[BLOB_HASH_LEN..] == principal_suffix {
                        principal_links.insert(hash.to_vec());
                    }
                    // Mail spec 11: once delivery completes the account
                    // holds no temporary link (hash | account id | until):
                    // no staged blob and no training sample's hold.
                    if key.len() == BLOB_HASH_LEN + U32_LEN + U64_LEN
                        && key[BLOB_HASH_LEN..BLOB_HASH_LEN + U32_LEN] == account_id.to_be_bytes()
                    {
                        scan.undelivered
                            .push(format!("{what}: temporary blob link held by the account"));
                    }
                }
                Subspace::IndexProperty if of_account => {
                    scan.index_properties += 1;
                    check_index_property(&key, &what, &mut scan.violations);
                }
                Subspace::Immutable if of_account => {
                    scan.immutables += 1;
                    check_immutable(&key, &value, &what, &mut scan);
                }
                // Mail spec 9: no spam training sample of the account.
                Subspace::SpamSamples => {
                    match PickledStream::new(&value)
                        .and_then(|mut stream| SpamTrainingSample::unpickle(&mut stream))
                    {
                        Some(sample) if sample.account_id == Some(Id::from(account_id)) => scan
                            .violations
                            .push(format!("{what}: spam training sample of the account")),
                        Some(_) => {}
                        None => scan
                            .violations
                            .push(format!("{what}: spam training sample does not decode")),
                    }
                }
                // Term keys hold a token's `CheekyHash`, the token itself
                // for one of up to 16 bytes, so a long canary never appears
                // in them whole: the rules are structural (calendar spec 9,
                // mail spec 5.5, rulings 64 and 65). The account's Email
                // documents prove the key layout is read correctly.
                Subspace::SearchTerm | Subspace::SearchDocument => {
                    check_search(subspace, &key, &value, account_id, &what, &mut scan);
                }
                Subspace::SearchQueue => {
                    check_search_queue(&key, &value, account_id, &what, &mut scan);
                }
                Subspace::System => check_system(&key, &what, &mut scan.violations),
                Subspace::Property
                    if of_account && key.get(U32_LEN) == Some(&(Collection::Metadata as u8)) =>
                {
                    metadata.push(MetadataRecord {
                        what: what.clone(),
                        key: key.clone(),
                        value: value.clone(),
                        foreign: false,
                    });
                }
                // The account's private containers on another owner's
                // objects (ruling 66's caller rule).
                Subspace::Property if !of_account && is_foreign_private(&key, account_id) => {
                    metadata.push(MetadataRecord {
                        what: what.clone(),
                        key: key.clone(),
                        value: value.clone(),
                        foreign: true,
                    });
                }
                _ => {}
            }

            let Some(archive) = try_archive(&value) else {
                continue;
            };
            scan.archives += 1;
            find_canaries(archive.as_bytes(), &what, "decoded archive", &mut scan);

            // Property key: account_id (u32 BE) | collection | field | document_id (u32 BE).
            if subspace != Subspace::Property || key.len() != U32_LEN + 2 + U32_LEN || !of_account {
                continue;
            }
            let collection = Collection::from(key[U32_LEN]);
            let field = key[U32_LEN + 1];
            let document_id = u32::from_be_bytes(key[U32_LEN + 2..].try_into().unwrap());
            match collection {
                Collection::CalendarEvent if field == archive_field => {
                    events.entry(document_id).or_default().row = Some((what, archive));
                }
                Collection::CalendarEvent if field == event_content_field => {
                    events.entry(document_id).or_default().content = Some((what, archive));
                }
                Collection::CalendarEventNotification if field == archive_field => {
                    items.entry(document_id).or_default().row = Some((what, archive));
                }
                Collection::CalendarEventNotification if field == item_content_field => {
                    items.entry(document_id).or_default().content = Some((what, archive));
                }
                Collection::Calendar if field == archive_field => {
                    scan.calendars += 1;
                    if let Err(err) = archive.deserialize_untrusted::<Calendar>() {
                        scan.violations
                            .push(format!("{what}: calendar archive does not decode: {err:?}"));
                    }
                }
                _ => {}
            }
        }
    }

    // Events: the row and the content, checked as one `ZaEvent`.
    for (document_id, records) in events {
        scan.events += 1;
        match (records.row, records.content) {
            (Some((what, row)), Some((_, content))) => {
                match (
                    row.deserialize::<CalendarEvent>(),
                    content.deserialize::<CalendarEventContent>(),
                ) {
                    (Ok(meta), Ok(content)) => {
                        let event = ZaEvent::new(meta, content);
                        check_event(&event, &what, &mut scan.violations);
                        check_event_domain(&event, &calendar_headers, &what, &mut scan.violations);
                    }
                    (Err(err), _) | (_, Err(err)) => scan
                        .violations
                        .push(format!("{what}: event records do not decode: {err:?}")),
                }
            }
            (Some((what, _)), None) | (None, Some((what, _))) => scan.violations.push(format!(
                "{what}: event {account_id}/{document_id} has one of its two records"
            )),
            (None, None) => {}
        }
    }

    // Inbox items: the row and the content, as one item.
    for (document_id, records) in items {
        scan.items += 1;
        match (records.row, records.content) {
            (Some((what, row)), Some((_, content))) => {
                match (
                    row.deserialize::<CalendarEventNotification>(),
                    content.deserialize::<CalendarEventNotificationContent>(),
                ) {
                    (Ok(item), Ok(content)) => {
                        if check_item(&item, &content, &what, &mut scan.violations) {
                            scan.item_keys += 1;
                        }
                        if item_message(&content).is_some_and(ends_extra_then_key) {
                            scan.item_extras += 1;
                        }
                        if item_message(&content)
                            .is_some_and(|message| ends_carrier_then_key(message, SENDER_PROP))
                        {
                            scan.item_senders += 1;
                        }
                    }
                    (Err(err), _) | (_, Err(err)) => scan
                        .violations
                        .push(format!("{what}: inbox item records do not decode: {err:?}")),
                }
            }
            (Some((what, _)), None) | (None, Some((what, _))) => scan.violations.push(format!(
                "{what}: inbox item {account_id}/{document_id} has one of its two records"
            )),
            (None, None) => {}
        }
    }

    // Object metadata of the account.
    for record in &metadata {
        check_metadata(test, account_id, record, &mut scan).await;
    }

    // Blobs are stored compressed; decode them the way readers do.
    blob_hashes.sort_unstable();
    blob_hashes.dedup();
    for hash in blob_hashes {
        let what = format!("blob {hash:?}");
        // A link record can briefly outlive its blob around purge, so a
        // missing blob stays silent; a blob that fails to read or
        // decompress must not go unscanned unnoticed.
        match test.server.get_blob(&hash, 0..usize::MAX).await {
            Ok(Some(blob)) => {
                scan.blobs += 1;
                if principal_links.contains(&hash)
                    && blob.first() == Some(&SEARCH_FORMAT_V1)
                    && blob
                        .get(1)
                        .is_some_and(|kind| BlobKind::try_from(*kind).is_ok())
                {
                    scan.index_blobs += 1;
                    check_canaries(&blob, &what, "index blob", true, &mut scan);
                } else {
                    if principal_links.contains(&hash) {
                        scan.violations.push(format!(
                            "{what}: principal-linked blob is not a sealed index blob"
                        ));
                    }
                    find_canaries(&blob, &what, "decoded blob", &mut scan);
                }
            }
            Ok(None) if principal_links.contains(&hash) => {
                scan.violations
                    .push(format!("{what}: principal-linked index blob is missing"));
            }
            Ok(None) => {}
            Err(err) => scan
                .violations
                .push(format!("{what}: blob does not decode: {err:?}")),
        }
    }

    // The account's messages as stored: each one's blob, named by its
    // metadata row. A sealed blob (mail spec 5.1) is searched as the
    // ciphertext it is; a plaintext one is decoded too, as transfer
    // encodings would hide a canary from the raw search.
    for document_id in cached_message_ids(test, account_id).await {
        scan.emails += 1;
        let what = format!("email {document_id}");
        let Some(row) = test
            .server
            .store()
            .get_value::<RawValue>(ValueKey::immutable(
                account_id,
                Collection::Email,
                document_id,
                EmailField::Metadata,
            ))
            .await
            .unwrap()
            .and_then(|value| MetadataRow::deserialize(&value.0).ok())
        else {
            scan.violations
                .push(format!("{what}: message without a metadata row"));
            continue;
        };
        let Ok(metadata) = row.unarchive() else {
            continue;
        };
        let contents = match test
            .server
            .get_blob(metadata.blob_hash().as_slice(), 0..usize::MAX)
            .await
        {
            Ok(Some(contents)) => contents,
            Ok(None) => continue,
            Err(err) => {
                scan.violations
                    .push(format!("{what}: message blob does not decode: {err:?}"));
                continue;
            }
        };
        find_canaries(&contents, &what, "raw message", &mut scan);
        if contents.first() == Some(&MAIL_FORMAT_V1) {
            continue;
        }
        // Mail spec 5.1, 11: every message blob opens only with the keys.
        scan.violations
            .push(format!("{what}: plaintext message blob"));
        let parsed = MessageParser::new()
            .parse(&contents)
            .unwrap_or_else(|| panic!("{what} does not parse"));
        find_canaries(
            parsed.subject().unwrap_or_default().as_bytes(),
            &what,
            "subject",
            &mut scan,
        );
        for part in parsed.parts() {
            find_canaries(&part.decoded(), &what, "decoded part", &mut scan);
        }
    }

    // Mail spec 11: once delivery completes nothing for the account is
    // queued (a sub-address is the account's).
    if let Ok(info) = test.server.account_info(account_id).await {
        let mut addresses = info
            .addresses()
            .iter()
            .map(|address| address.to_lowercase())
            .collect::<Vec<_>>();
        addresses.push(info.name().to_lowercase());
        for recipient in queued_recipients(test).await {
            let recipient = recipient.to_lowercase();
            let base = match recipient.split_once('@') {
                Some((local, domain)) => {
                    format!("{}@{domain}", local.split('+').next().unwrap_or(local))
                }
                None => recipient.clone(),
            };
            if addresses.contains(&base) {
                scan.undelivered
                    .push(format!("queued message for the account ({recipient})"));
            }
        }
    }
    scan
}

/// The account's message document ids from the message cache, empty for an
/// account without one (a destroyed account).
async fn cached_message_ids(test: &TestServer, account_id: u32) -> Vec<u32> {
    use email::cache::MessageCacheFetch;
    match test.server.get_cached_messages(account_id).await {
        Ok(messages) => {
            let mut ids = messages.emails.document_ids().collect::<Vec<_>>();
            ids.sort_unstable();
            ids
        }
        Err(_) => Vec::new(),
    }
}

/// Where any of `tokens` appears in the clear (invitations spec 11): as raw
/// bytes, base64url without padding (the `X-ZA-RSVP-TOKEN` form), standard
/// base64 or standard base64 without padding, in a raw key, a raw value, a
/// decoded archive or a decoded blob. Returns (subspace, key, token index)
/// per hit; a blob hit carries `Subspace::Blobs` and the blob hash. A blob
/// that fails to read panics: it must not go unsearched unnoticed.
pub async fn token_hits(test: &TestServer, tokens: &[[u8; 16]]) -> Vec<(Subspace, Vec<u8>, usize)> {
    let forms: Vec<(usize, Vec<u8>)> = tokens
        .iter()
        .enumerate()
        .flat_map(|(i, token)| {
            [
                (i, token.to_vec()),
                (i, URL_SAFE_NO_PAD.encode(token).into_bytes()),
                (i, STANDARD.encode(token).into_bytes()),
                (i, STANDARD_NO_PAD.encode(token).into_bytes()),
            ]
        })
        .collect();
    let find = |bytes: &[u8]| -> Vec<usize> {
        forms
            .iter()
            .filter(|(_, form)| bytes.windows(form.len()).any(|w| w == form.as_slice()))
            .map(|(i, _)| *i)
            .collect()
    };
    let mut hits = Vec::new();
    let mut blob_hashes: Vec<Vec<u8>> = Vec::new();
    for &subspace in Subspace::ALL {
        for (key, value) in subspace_records(test, subspace).await {
            let mut found = find(&key);
            found.extend(find(&value));
            if let Some(archive) = try_archive(&value) {
                found.extend(find(archive.as_bytes()));
            }
            if subspace == Subspace::Blobs {
                blob_hashes.push(key.clone());
            } else if subspace == Subspace::BlobLink && key.len() >= BLOB_HASH_LEN {
                blob_hashes.push(key[..BLOB_HASH_LEN].to_vec());
            }
            found.sort_unstable();
            found.dedup();
            hits.extend(found.into_iter().map(|i| (subspace, key.clone(), i)));
        }
    }
    blob_hashes.sort_unstable();
    blob_hashes.dedup();
    for hash in blob_hashes {
        // A missing blob stays silent, as in `scan`.
        match test.server.get_blob(&hash, 0..usize::MAX).await {
            Ok(Some(blob)) => hits.extend(
                find(&blob)
                    .into_iter()
                    .map(|i| (Subspace::Blobs, hash.clone(), i)),
            ),
            Ok(None) => {}
            Err(err) => panic!("blob {hash:?} does not decode: {err:?}"),
        }
    }
    hits
}

/// Every form a secret of any length takes in storage (release 6 spec 9.5):
/// its bytes; base64url without padding (the token-string form); standard
/// base64 with and without padding; the standard base64 of a stream the
/// secret sits in at each of the three alignments (preceded by 0, 1 and 2
/// bytes), keeping only the characters whose 6 bits lie wholly inside the
/// secret, which do not depend on its neighbours (characters
/// `ceil(8 * lead / 6)` to `floor(8 * (lead + len) / 6)`, exclusive: 9, 8 and
/// 9 characters for a 7-byte value, 43, 42 and 43 for a 32-byte one); and
/// lower and upper hex.
fn secret_forms(secret: &[u8]) -> Vec<Vec<u8>> {
    let mut forms = vec![
        secret.to_vec(),
        URL_SAFE_NO_PAD.encode(secret).into_bytes(),
        STANDARD.encode(secret).into_bytes(),
        STANDARD_NO_PAD.encode(secret).into_bytes(),
    ];
    for lead in 0..3usize {
        let mut stream = vec![0u8; lead];
        stream.extend_from_slice(secret);
        stream.resize(stream.len().div_ceil(3) * 3, 0);
        let text = STANDARD.encode(&stream);
        let (first, last) = ((8 * lead).div_ceil(6), 8 * (lead + secret.len()) / 6);
        if last > first {
            forms.push(text.as_bytes()[first..last].to_vec());
        }
    }
    let hex: String = secret.iter().map(|b| format!("{b:02x}")).collect();
    forms.push(hex.to_uppercase().into_bytes());
    forms.push(hex.into_bytes());
    forms.retain(|form| !form.is_empty());
    forms.sort_unstable();
    forms.dedup();
    forms
}

/// `token_hits`' search over secrets of any length (release 6 spec 9.5), in
/// every form `secret_forms` lists: in a raw key, a raw value, a decoded
/// archive or a decoded blob. Returns (subspace, key, secret index) per hit;
/// a blob hit carries `Subspace::Blobs` and the blob hash. A caller that
/// reports a hit names the subspace and the secret's label, never the key
/// (it may hold the secret) nor the secret. A blob that fails to read panics.
pub async fn secret_hits(test: &TestServer, secrets: &[&[u8]]) -> Vec<(Subspace, Vec<u8>, usize)> {
    let forms: Vec<(usize, Vec<u8>)> = secrets
        .iter()
        .enumerate()
        .flat_map(|(i, secret)| secret_forms(secret).into_iter().map(move |form| (i, form)))
        .collect();
    let find = |bytes: &[u8]| -> Vec<usize> {
        forms
            .iter()
            .filter(|(_, form)| contains(bytes, form))
            .map(|(i, _)| *i)
            .collect()
    };
    let mut hits = Vec::new();
    let mut blob_hashes: Vec<Vec<u8>> = Vec::new();
    for &subspace in Subspace::ALL {
        for (key, value) in subspace_records(test, subspace).await {
            let mut found = find(&key);
            found.extend(find(&value));
            if let Some(archive) = try_archive(&value) {
                found.extend(find(archive.as_bytes()));
            }
            if subspace == Subspace::Blobs {
                blob_hashes.push(key.clone());
            } else if subspace == Subspace::BlobLink && key.len() >= BLOB_HASH_LEN {
                blob_hashes.push(key[..BLOB_HASH_LEN].to_vec());
            }
            found.sort_unstable();
            found.dedup();
            hits.extend(found.into_iter().map(|i| (subspace, key.clone(), i)));
        }
    }
    blob_hashes.sort_unstable();
    blob_hashes.dedup();
    for hash in blob_hashes {
        // A missing blob stays silent, as in `scan`.
        match test.server.get_blob(&hash, 0..usize::MAX).await {
            Ok(Some(blob)) => {
                let mut found = find(&blob);
                found.sort_unstable();
                found.dedup();
                hits.extend(
                    found
                        .into_iter()
                        .map(|i| (Subspace::Blobs, hash.clone(), i)),
                );
            }
            Ok(None) => {}
            Err(err) => panic!("blob {hash:?} does not decode: {err:?}"),
        }
    }
    hits
}

/// Spec 11, leak tests: a drained invitation, the attendee's copy and the
/// reply leave no canary and no token in the clear anywhere, in either
/// account's records; the reply's visible token is the one exception, and
/// it is gone once the organizer drains.
pub async fn test_drain(test: &mut TestServer) {
    println!("Running zero-access leak test of the drain...");
    let _drain = DrainOn::new();
    let key1 = DummyWebDavClient::new(
        test.account("key1@example.com").id().document_id(),
        "key1@example.com",
        STRONG,
        "key1@example.com",
    );
    let key1_id = key1.account_id;
    let key2_id = test.account("key2@example.com").id().document_id();
    let key2 = DummyWebDavClient::new(key2_id, "key2@example.com", STRONG, "key2@example.com");
    let key1_items = inbox_ids(test, key1_id).await;
    let key2_items = inbox_ids(test, key2_id).await;
    let held = hold_task_consumer(test).await;
    key1.request_with_headers(
        "PUT",
        "/dav/cal/key1%40example.com/default/leak-drain.ics",
        [CONTENT_TYPE],
        DRAIN_EVENT,
    )
    .await
    .with_status(StatusCode::CREATED);
    let (organizer_event, _) = raw_event(test, key1_id, "default/leak-drain.ics").await;
    let keys1 = za_unlock(test, key1_id, STRONG).await;
    let token = *event_token_pairs(&organizer_event, &keys1, key1_id)
        .unwrap()
        .expect("key1's pairs")
        .get("key2@example.com")
        .expect("key2's pair");
    assert_eq!(pending_ids(test, key2_id).await.len(), 1);

    // key2 drains: the copy and the drained item are sealed; the token is
    // in the clear nowhere; the task queue holds nothing of the invitation.
    assert_eq!(trigger_drain("key2@example.com", STRONG).await, 207);
    assert!(pending_ids(test, key2_id).await.is_empty());
    let copy = copy_href(test, key2_id, "leak-drain").await;
    let shown = body(&key2, &copy).await;
    assert!(
        shown.contains("draintitle-canary") && shown.contains("draincn-canary"),
        "{shown}"
    );
    // iMIP spec 8.5: the invitation's email to the outside attendee is sunk
    // and its queue blob purged before the scans; as the first leak module,
    // this purge also removes the queue blobs that the earlier modules'
    // outbound mail left.
    sink_and_purge_held(test).await;
    let drained = scan(test, key2_id).await;
    assert!(
        drained.violations.is_empty(),
        "leaks after the drain:\n{}",
        drained.violations.join("\n")
    );
    assert!(drained.events >= 1 && drained.items >= 1, "{drained:?}");
    assert_eq!(drained.item_keys, drained.items, "{drained:?}");
    let organizer_scan = scan(test, key1_id).await;
    assert!(
        organizer_scan.violations.is_empty(),
        "leaks in the organizer's records:\n{}",
        organizer_scan.violations.join("\n")
    );
    assert_eq!(
        itip_tasks_for(test, key1_id).await + itip_tasks_for(test, key2_id).await,
        0
    );
    assert!(
        token_hits(test, &[token]).await.is_empty(),
        "key2's token in the clear after the drain"
    );

    // key2 accepts: the pending reply in key1's inbox carries the token
    // visibly (spec 3.3), the one place it may appear; key1's drain
    // reseals the item without it.
    set_partstat(&key2, &copy, "key2@example.com", "ACCEPTED").await;
    assert_eq!(pending_ids(test, key1_id).await.len(), 1);
    assert!(
        !token_hits(test, &[token]).await.is_empty(),
        "the positive control: the pending reply's visible token"
    );
    sink_and_purge_held(test).await;
    let pending_scan = scan(test, key1_id).await;
    assert!(
        pending_scan.violations.is_empty(),
        "leaks while the reply is pending:\n{}",
        pending_scan.violations.join("\n")
    );
    assert_eq!(trigger_drain("key1@example.com", STRONG).await, 207);
    assert!(pending_ids(test, key1_id).await.is_empty());
    assert!(
        token_hits(test, &[token]).await.is_empty(),
        "the token in the clear after the organizer's drain"
    );
    sink_and_purge_held(test).await;
    let after_reply = scan(test, key1_id).await;
    assert!(
        after_reply.violations.is_empty(),
        "leaks after the reply:\n{}",
        after_reply.violations.join("\n")
    );
    assert_eq!(
        itip_tasks_for(test, key1_id).await + itip_tasks_for(test, key2_id).await,
        0,
        "the reply reached the task queue"
    );
    drop(held);
    test.wait_for_tasks().await;

    // Cleanup, as `test` does: events with `Schedule-Reply: F`, items by
    // href.
    key2.request_with_headers("DELETE", &copy, [NO_REPLY], "")
        .await
        .with_status(StatusCode::NO_CONTENT);
    key1.request_with_headers(
        "DELETE",
        "/dav/cal/key1%40example.com/default/leak-drain.ics",
        [NO_REPLY],
        "",
    )
    .await
    .with_status(StatusCode::NO_CONTENT);
    for (client, account_id, before) in
        [(&key1, key1_id, &key1_items), (&key2, key2_id, &key2_items)]
    {
        for id in inbox_ids(test, account_id).await {
            if !before.contains(&id) {
                crate::utils::za::delete_inbox_item(test, client, account_id, id).await;
            }
        }
    }
    test.wait_for_tasks().await;
}

/// Key pinning spec 9, the leak scan: a pin record holding a pin and a
/// withheld entry for a canary-bearing address leaves no canary in the
/// clear in either account's records. A key account's own address is in
/// the registry in the clear, so the canary rides in a sub-address, which
/// pins separately (spec 4.3).
pub async fn test_pins(test: &mut TestServer) {
    println!("Running zero-access leak test of the pin record...");
    const ADDRESS: &str = "key2+pinaddr-canary@example.com";
    let _drain = DrainOn::new();
    let (alice, bob, _) = parties(test);
    let (key1_id, key2_id) = (alice.id, bob.id);
    let bob_start = inbox_ids(test, key2_id).await;
    // alice invites the sub-address (a `FirstUse` pin); key2's key is
    // substituted with invalidation and alice's SUMMARY edit is refused
    // (an entry for that address).
    let (path, original, _) = refuse_once_at(test, &alice, &bob, ADDRESS, "pin-leak").await;
    let record = pin_record(test, key1_id, STRONG).await.expect("the record");
    assert!(
        record.pin(ADDRESS).is_some() && record.withheld.len() >= 1,
        "the positive control"
    );
    for account_id in [key1_id, key2_id] {
        let found = scan(test, account_id).await;
        assert!(
            found.violations.is_empty(),
            "pin record leaks:\n{}",
            found.violations.join("\n")
        );
    }

    // Cleanup: key2's key restored; the event deleted with `Schedule-Reply:
    // F`; key2's new items deleted, and its copy if the drain made one (as
    // `pinning`'s cleanup does: a sub-address invitation may leave none);
    // `pin` for the sub-address drops the entry of the deleted event, then
    // `forget` removes the pin.
    substitute_public_key(test, key2_id, &original, true).await;
    alice
        .client
        .request_with_headers("DELETE", &path, [NO_REPLY], "")
        .await
        .with_status(StatusCode::NO_CONTENT);
    if uid_copies(test, key2_id, "pin-leak").await > 0 {
        let copy = copy_href(test, key2_id, "pin-leak").await;
        bob.client
            .request_with_headers("DELETE", &copy, [NO_REPLY], "")
            .await
            .with_status(StatusCode::NO_CONTENT);
    }
    bob.delete_items_since(test, &bob_start).await;
    drop_entries(ALICE, ADDRESS).await;
    forget(ALICE, Some(ADDRESS)).await.expect(200);
    test.wait_for_tasks().await;
}

/// `test_mail`'s key account, the recipient of its submission (a key account
/// too, so the submitted copy is sealed as well), and the sub-address that
/// carries the recipient canary (the account's address is in the registry
/// in the clear, as `test_pins` notes, so the canary rides in the detail).
const MAIL_KEY: &str = "keymail12@example.com";
const MAIL_RECIPIENT: &str = "keymail13@example.com";
const MAIL_RCPT: &str = "keymail12+mailrcpt-canary@example.com";

/// A message carrying every mail canary: the sender's name and address, the
/// recipient, the subject (`mail-sub canary`, 15 bytes), the Message-ID, a
/// custom header's name and value (the name in the canary's own case: the
/// search is case-sensitive), the preview (the text's opening), the body
/// text, and a base64 attachment's name and content.
fn mail_canary_message(n: u32) -> String {
    format!(
        "From: mailname-canary <mailfrom-canary@example.com>\r\n\
         To: <{MAIL_RCPT}>\r\n\
         Subject: mail-sub canary\r\n\
         Message-ID: <mailmsgid-canary.{n}@example.com>\r\n\
         Date: Tue, 20 Oct 2026 10:00:00 +0000\r\n\
         X-mailhdrname-canary: mailhdrval-canary\r\n\
         MIME-Version: 1.0\r\n\
         Content-Type: multipart/mixed; boundary=\"za-leak\"\r\n\
         \r\n\
         --za-leak\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         \r\n\
         mailpreview-canary opens the text, which goes on to mailbody-canary.\r\n\
         --za-leak\r\n\
         Content-Type: text/plain; name=\"mailattname-canary.txt\"\r\n\
         Content-Disposition: attachment; filename=\"mailattname-canary.txt\"\r\n\
         Content-Transfer-Encoding: base64\r\n\
         \r\n\
         {}\r\n\
         --za-leak--\r\n",
        STANDARD.encode("mailattach-canary")
    )
}

/// iMIP spec 8.5: once the outbound mail is at the sink, its queue blobs
/// (which hold the canaries) are purged before a scan. While the task
/// consumer is held the scheduler's purge task cannot run, so the purge
/// runs in place. No temporary link is expired first (final review C-1): a
/// delivered queue message's blob is unlinked and goes with the purge alone,
/// while a blob held only by a temporary link stays for the scan's
/// temporary-link check (mail spec 11) and its canary search.
async fn sink_and_purge_held(test: &TestServer) {
    wait_for_queue(test).await;
    purge_blobs(test).await;
}

/// Deletes every unlinked blob, as the purge does: a delivered message's
/// queue blob is unlinked once delivery completes (mail spec 11, "no queue
/// blob linked after delivery") and stays in the blob store until then.
pub(super) async fn purge_blobs(test: &TestServer) {
    test.server
        .store()
        .purge_blobs_all_shards(test.server.blob_store().clone())
        .await
        .unwrap();
}

/// Writes `row` as the message's metadata row (field 71, immutable at 1.0).
async fn write_metadata_row(test: &TestServer, account_id: u32, document_id: u32, row: Vec<u8>) {
    let mut batch = BatchBuilder::new();
    batch
        .with_account_id(account_id)
        .with_collection(Collection::Email)
        .with_document(document_id)
        .set(EmailField::Metadata, row);
    test.server.store().write_batch(&mut batch).await.unwrap();
}

/// `test_mail`'s ordinary account, the rules' positive control.
const MAIL_PLAIN: &str = "plainmail26@example.com";

/// Every string a captured event carries, lower-cased.
fn event_text(keys: &[(trc::Key, trc::Value)]) -> String {
    let mut out = Vec::new();
    for (_, value) in keys {
        strings(value, &mut out);
    }
    out.join(" ").to_lowercase()
}

pub(super) async fn create_blob_codec_key(admin: &Account) -> Id {
    admin
        .registry_create_object(SymmetricKey {
            description: "Blob codec test key".into(),
            cipher: SymmetricCipher::Aes256Gcm,
            key: SecretKey::Value(SecretKeyValue {
                secret: STANDARD.encode(store::rand::random::<[u8; 32]>()),
            }),
            ..Default::default()
        })
        .await
}

pub(super) async fn recode_blobs(
    test: &TestServer,
    admin: &Account,
    compression: TaskBlobRecodeCompression,
    encryption: TaskBlobRecodeEncryption,
) {
    test.wait_for_tasks().await;
    admin
        .registry_create_object(Task::BlobRecode(TaskBlobRecode {
            compression,
            encryption,
            shard_index: None,
            status: TaskStatus::now(),
        }))
        .await;
    tokio::time::timeout(Duration::from_secs(120), test.wait_for_tasks())
        .await
        .expect("every blob recode shard must drain");
}

const CODEC_SETTINGS: &[Property] = &[Property::CompressionAlgorithm, Property::BlobEncryptionKey];

pub(super) async fn retire_blob_codec_key(
    test: &mut TestServer,
    admin: &Account,
    key_id: Id,
    restore_email: Option<Email>,
) {
    // The recoder never selects temporary-only links. Expire those for
    // the entire suite store and purge while the keyring still has the key.
    expire_and_purge_blobs(test, admin).await;
    assert_all_blobs_decode(test).await;
    let key = u32::try_from(key_id.id()).unwrap();
    assert!(test.server.core.blob.keys.get(key).is_some());

    // The registry refuses to destroy a referenced key. Restore the fields
    // here, keeping the running keyring loaded until the key is destroyed.
    if let Some(email) = restore_email {
        admin.registry_update_setting(email, CODEC_SETTINGS).await;
    }
    // Symmetric key destruction is excluded from the default system role.
    test.account("admin")
        .registry_destroy(ObjectType::SymmetricKey, [key_id])
        .await
        .assert_destroyed(&[key_id]);
    admin.reload_settings().await;
    test.reload_core();
    assert!(test.server.core.blob.keys.get(key).is_none());
    assert_all_blobs_decode(test).await;
}

async fn assert_all_blobs_decode(test: &TestServer) {
    let mut hashes = BTreeMap::new();
    for (key, _) in subspace_records(test, Subspace::Blobs).await {
        hashes.insert(key, true);
    }
    for (link, _) in subspace_records(test, Subspace::BlobLink).await {
        hashes
            .entry(link[..BLOB_HASH_LEN].to_vec())
            .or_insert(false);
    }
    let mut decoded = 0;
    for (hash, stored) in hashes {
        let blob = test
            .server
            .get_blob(&hash, 0..usize::MAX)
            .await
            .unwrap_or_else(|err| panic!("blob {hash:?} does not decode: {err:?}"));
        assert!(blob.is_some() || !stored, "stored blob {hash:?} is missing");
        decoded += usize::from(blob.is_some());
    }
    if matches!(test.server.blob_store(), BlobStore::Fs(_)) {
        // The FS harness stores each blob in two one-byte hex directories
        // below its temp directory. Count physical files too, so an orphan
        // with no BlobLink cannot be silently omitted from the decode pass.
        fn hex_dirs(path: &std::path::Path) -> impl Iterator<Item = std::path::PathBuf> + use<> {
            std::fs::read_dir(path).unwrap().filter_map(|entry| {
                let entry = entry.unwrap();
                let name = entry.file_name();
                (entry.file_type().unwrap().is_dir()
                    && (1..=2).contains(&name.len())
                    && name.as_encoded_bytes().iter().all(u8::is_ascii_hexdigit))
                .then(|| entry.path())
            })
        }
        let physical = hex_dirs(std::path::Path::new(test.tmp_dir()))
            .flat_map(|path| hex_dirs(&path))
            .flat_map(|path| std::fs::read_dir(path).unwrap())
            .map(Result::unwrap)
            .filter(|entry| entry.file_type().unwrap().is_file())
            .count();
        assert_eq!(
            decoded, physical,
            "a filesystem blob was missed by the decode sweep"
        );
    }
}

pub async fn test_codec(test: &mut TestServer) {
    println!("Running zero-access leak test with the encrypted blob codec...");
    const KEY: &str = "codec-leak-key@example.com";
    const PLAIN: &str = "codec-leak-plain@example.com";
    let admin = test.account("admin@example.com").clone();
    let key = admin
        .create_key_user_account(KEY, STRONG, "Codec leak", &[], user_permissions())
        .await;
    let plain = admin
        .create_user_account(PLAIN, STRONG, "Codec leak control", &[], user_permissions())
        .await;
    let (id, plain_id) = (key.id().document_id(), plain.id().document_id());

    let original = admin.registry_get::<Email>(Id::singleton()).await;
    let key_id = create_blob_codec_key(&admin).await;
    admin
        .registry_update_setting(
            Email {
                compression_algorithm: CompressionAlgo::Zstd,
                blob_encryption_key: Some(key_id),
                ..original.clone()
            },
            CODEC_SETTINGS,
        )
        .await;
    admin.reload_settings().await;
    test.reload_core();
    assert_eq!(
        test.server.core.blob.email.compression,
        CompressionAlgo::Zstd
    );
    let codec_key = u32::try_from(key_id.id()).unwrap();
    assert!(test.server.core.blob.keys.get(codec_key).is_some());

    SmtpConnection::connect()
        .await
        .ingest("sender@example.org", &[KEY], &mail_canary_message(4))
        .await;
    wait_for_delivery(test).await;
    let mut imap = ImapConnection::connect(b"_codec ").await;
    imap.authenticate(KEY, STRONG).await;
    imap.append("INBOX", &mail_canary_message(5)).await;
    imap.send_ok("LOGOUT").await;
    wait_for_index_queue(test, id, Duration::from_secs(10)).await;
    // Delivery unlinks the SMTP queue's plaintext payload. Purge it
    // before the whole-store scan, which also reads unlinked blobs.
    purge_blobs(test).await;

    let documents = message_ids(test, id).await;
    assert_eq!(documents.len(), 2, "the delivery and the APPEND");
    let mut hashes = Vec::new();
    for document in documents {
        let hash = stored_hash(test, id, document).await;
        let encoded = test
            .server
            .blob_store()
            .get_raw_blob(hash.as_slice())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(BlobFormat::of(&encoded).unwrap().key_id, Some(codec_key));
        hashes.push(hash);
    }
    let result = scan(test, id).await;
    assert!(
        result.blobs > 0 && result.violations.is_empty(),
        "{result:?}"
    );
    assert_eq!(result.stubs, 2);

    let body = "mailbody-canary in the clear. ".repeat(64);
    let planted = plant_plain_message(
        test,
        id,
        &format!("From: Planted <planted@example.org>\r\nSubject: planted codec control\r\n\r\n{body}\r\n"),
    )
    .await;
    wait_for_index_queue(test, id, Duration::from_secs(10)).await;
    let planted_hash = stored_hash(test, id, planted).await;
    let encoded = test
        .server
        .blob_store()
        .get_raw_blob(planted_hash.as_slice())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        BlobFormat::of(&encoded),
        Some(BlobFormat {
            compression: CompressionAlgo::Zstd,
            key_id: Some(codec_key)
        }),
    );
    let result = scan(test, id).await;
    assert!(
        result.violations.contains(&format!(
            "blob {:?}: decoded blob contains mailbody-canary",
            planted_hash.as_slice()
        )),
        "{result:?}"
    );
    assert!(
        result
            .violations
            .contains(&format!("email {planted}: plaintext message blob"))
    );
    hashes.push(planted_hash.clone());

    // APPEND's request hooks also publish committed Principal-linked blobs.
    // Their encrypted outer codec must be rewritten before key retirement.
    let search_links = crate::utils::za::principal_blob_links(test, id).await;
    assert!(
        !search_links.is_empty(),
        "APPEND should publish search blobs"
    );
    for (hash, _) in search_links {
        let encoded = test
            .server
            .blob_store()
            .get_raw_blob(hash.as_slice())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(BlobFormat::of(&encoded).unwrap().key_id, Some(codec_key));
        hashes.push(hash);
    }

    // The whole-store recode must leave this temporary-only blob for purge.
    let (temporary, _) = test
        .server
        .put_temporary_blob(
            plain_id,
            b"codec retirement temporary blob",
            3600,
            &test.server.core.blob.email,
        )
        .await
        .unwrap();
    wait_for_index_queue(test, plain_id, Duration::from_secs(10)).await;
    recode_blobs(
        test,
        &admin,
        TaskBlobRecodeCompression::Lz4,
        TaskBlobRecodeEncryption::Disable,
    )
    .await;
    for hash in hashes {
        let encoded = test
            .server
            .blob_store()
            .get_raw_blob(hash.as_slice())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            BlobFormat::of(&encoded).unwrap().key_id,
            None,
            "committed blob {hash:?} was not recoded",
        );
    }
    let encoded = test
        .server
        .blob_store()
        .get_raw_blob(temporary.as_slice())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(BlobFormat::of(&encoded).unwrap().key_id, Some(codec_key));

    // Retire the old codec while the recoded links are still live. The
    // keyed mailbox cleanup can publish search deltas, so run it only
    // after the original write settings are active again.
    retire_blob_codec_key(test, &admin, key_id, Some(original)).await;
    assert!(
        test.server
            .get_blob(temporary.as_slice(), 0..usize::MAX)
            .await
            .unwrap()
            .is_none()
    );
    test.destroy_all_mailboxes(&key).await;
    for account_id in [id, plain_id] {
        wait_for_index_queue(test, account_id, Duration::from_secs(10)).await;
        assert!(message_ids(test, account_id).await.is_empty());
    }
    test.wait_for_tasks().await;
    admin.destroy_account(key).await;
    admin.destroy_account(plain).await;
    test.wait_for_tasks().await;
    // This fixture's plaintext positive control was unlinked after key
    // retirement. Purge it before the next whole-store leak scan.
    purge_blobs(test).await;
    assert!(
        test.server
            .get_blob(planted_hash.as_slice(), 0..usize::MAX)
            .await
            .unwrap()
            .is_none(),
        "planted plaintext control still exists after codec fixture teardown",
    );
}

/// Mail spec 11, the leak test's mail extension: a key account receives a
/// message carrying every mail canary over LMTP and appends a second one
/// over IMAP, and a session of the account FETCHes, RETRs and submits it.
/// Then the account's records hold two stubs and no plaintext metadata
/// row, its blobs and every other record no canary, its search documents
/// their ids only (ruling 64), its sort keys none, and nothing of it is
/// threaded, queued, held or sampled; no IMAP, POP3 or SMTP event of the
/// session carries a canary. Positive controls: the keyword and the mailbox
/// name the account set are found, visible by structure; an ordinary
/// account that receives a message is flagged by every mail rule, so the
/// rules read 1.0's real records. Negative controls: a planted plaintext
/// message, and a stub rewritten with plaintext headers alone, are flagged.
pub async fn test_mail(test: &mut TestServer) {
    println!("Running zero-access leak test of mail...");
    let key = key_mail_account(test, MAIL_KEY, STRONG).await;
    let recipient = key_mail_account(test, MAIL_RECIPIENT, STRONG).await;
    let id = key.id().document_id();
    let recipient_id = recipient.id().document_id();

    // Create the visible mailbox before the publication so its property
    // change must be included alongside all default mailboxes.
    let mailbox = key
        .jmap_method_call(
            "Mailbox/set",
            json!({
                "accountId": key.id_string(),
                "create": {"m": {"name": "mailbox-canary"}}
            }),
        )
        .await;
    assert!(
        mailbox
            .pointer("/methodResponses/0/1/created/m/id")
            .is_some()
    );
    let mailboxes = current_mailbox_ids(&key).await;

    // Keep the real pass slot busy during APPEND so its opportunistic
    // hooks cannot split delivery and APPEND into two publications.
    let entry = test.server.inner.cache.za_search.entry(id);
    let pass = entry.pass_lock.lock().await;
    let before = manifest_bytes(test, id).await;
    SmtpConnection::connect()
        .await
        .ingest("sender@example.org", &[MAIL_RCPT], &mail_canary_message(1))
        .await;
    wait_for_delivery(test).await;
    let mut imap = ImapConnection::connect(b"_l ").await;
    imap.authenticate(MAIL_KEY, STRONG).await;
    imap.append("INBOX", &mail_canary_message(2)).await;
    imap.send_ok("LOGOUT").await;
    let documents = message_ids(test, id).await;
    assert_eq!(documents.len(), 2, "the delivery and the APPEND");
    let since = email_log_tip(test, &key).await;
    assert_eq!(manifest_bytes(test, id).await, before);
    drop(pass);

    let query = key
        .jmap_method_call("Email/query", json!({"accountId": key.id_string()}))
        .await;
    assert_eq!(query.name_at(0), "Email/query");
    let email_ids = query.ids().collect::<Vec<_>>();
    assert_eq!(email_ids.len(), 2);
    assert_search_publication(test, &key, since, documents[0], &mailboxes).await;
    let reply = key
        .jmap_method_call(
            "Email/set",
            json!({
                "accountId": key.id_string(),
                "update": {(email_ids[0]): {"keywords/$mailkw-canary": true}}
            }),
        )
        .await;
    assert!(
        reply
            .pointer(&format!("/methodResponses/0/1/updated/{}", email_ids[0]))
            .is_some()
    );

    // A session that FETCHes, RETRs and submits the message, its IMAP, POP3
    // and SMTP events captured.
    let types = EventType::variants()
        .iter()
        .copied()
        .filter(|typ| {
            matches!(
                typ,
                EventType::Imap(_) | EventType::Pop3(_) | EventType::Smtp(_)
            )
        })
        .collect::<Vec<_>>();
    let traced = Traced::start(&types);
    let mut imap = ImapConnection::connect(b"_l ").await;
    imap.authenticate(MAIL_KEY, STRONG).await;
    imap.send("SELECT INBOX").await;
    imap.assert_read(Type::Tagged, ResponseType::Ok).await;
    imap.send("FETCH 1:* (BODY.PEEK[])").await;
    let fetched = imap
        .assert_read(Type::Tagged, ResponseType::Ok)
        .await
        .join("\n");
    imap.send("LOGOUT").await;
    imap.assert_read(Type::Tagged, ResponseType::Ok).await;
    let mut pop3 = Pop3Connection::connect().await;
    pop3.authenticate(MAIL_KEY, STRONG).await;
    pop3.send("RETR 1").await;
    let retrieved = pop3.assert_read(Pop3Reply::Multiline).await.join("\n");
    pop3.send("QUIT").await;
    pop3.assert_read(Pop3Reply::Ok).await;
    let mut smtp = Conn::open_smtp(SUBMISSION_PORT).await;
    smtp.send("EHLO submit.test\r\n").await;
    smtp.until(&["250 "]).await;
    smtp.exchange(
        &format!(
            "AUTH PLAIN {}\r\n",
            STANDARD.encode(format!("\0{MAIL_KEY}\0{STRONG}"))
        ),
        "235",
    )
    .await;
    smtp.exchange(&format!("MAIL FROM:<{MAIL_KEY}>\r\n"), "250")
        .await;
    smtp.exchange(&format!("RCPT TO:<{MAIL_RECIPIENT}>\r\n"), "250")
        .await;
    smtp.exchange("DATA\r\n", "354").await;
    smtp.exchange(&format!("{}\r\n.\r\n", mail_canary_message(3)), "250")
        .await;
    smtp.exchange("QUIT\r\n", "221").await;
    let events = traced.finish().await;
    wait_for_delivery(test).await;
    // The client receives everything.
    for (what, answer) in [("FETCH", &fetched), ("RETR", &retrieved)] {
        for canary in ["mail-sub canary", "mailhdrval-canary", "mailbody-canary"] {
            assert!(answer.contains(canary), "the {what} answer: {answer}");
        }
    }
    for protocol in ["Imap", "Pop3", "Smtp"] {
        assert!(
            events
                .iter()
                .any(|event| format!("{:?}", event.typ).starts_with(protocol)),
            "no {protocol} event captured"
        );
    }
    for event in &events {
        let text = event_text(&event.keys);
        for canary in all_canaries() {
            assert!(
                !text.contains(canary),
                "{:?} carries {canary}: {}",
                event.typ,
                event.text
            );
        }
    }

    // The scan: two stubs, nothing in the clear, the controls found.
    purge_blobs(test).await;
    let result = scan(test, id).await;
    println!(
        "Mail leak scan: {} records, {} archives, {} blobs ({} linked search blobs), {} manifests, {} search index records ({} of the account), {} emails, {} stubs, {} visible hits",
        result.records,
        result.archives,
        result.blobs,
        result.index_blobs,
        result.manifests,
        result.search_records,
        result.search_account_records,
        result.emails,
        result.stubs,
        result.found.len()
    );
    assert!(
        result.violations.is_empty(),
        "mail leaks:\n{}",
        result.violations.join("\n")
    );
    // Delivery has completed (`wait_for_delivery` above).
    assert!(
        result.undelivered.is_empty(),
        "held or queued after delivery:\n{}",
        result.undelivered.join("\n")
    );
    assert_eq!(result.stubs, 2, "{result:?}");
    assert_eq!(result.emails, 2, "{result:?}");
    assert_eq!(result.manifests, 1);
    assert!(result.index_blobs >= 1, "{result:?}");
    assert!(
        result.search_account_records > 0,
        "no search entry of the account: {result:?}"
    );
    for canary in VISIBLE_CANARIES {
        assert!(
            result.found.iter().any(|hit| hit.ends_with(canary)),
            "the positive control {canary} was not found: {result:?}"
        );
    }
    // The submitted copy is sealed for its recipient.
    let submitted = scan(test, recipient_id).await;
    assert!(
        submitted.violations.is_empty() && submitted.undelivered.is_empty(),
        "leaks of the submitted copy:\n{}\n{}",
        submitted.violations.join("\n"),
        submitted.undelivered.join("\n")
    );
    assert_eq!(submitted.stubs, 1, "{submitted:?}");

    // Negative control: a plaintext message, as an account that held mail
    // before it became a key account holds one (spec 6.6).
    let planted = plant_plain_message(
        test,
        id,
        "From: Planted <planted@example.org>\r\nSubject: planted\r\n\r\nmailbody-canary, planted in the clear\r\n",
    )
    .await;
    test.wait_for_tasks().await;
    let found = scan(test, id).await;
    let planted_key = format!("{:?}", metadata_row_key(id, planted));
    let report = found.violations.join("\n");
    assert!(
        found
            .violations
            .iter()
            .any(|v| v.contains(&planted_key) && v.ends_with("plaintext metadata row")),
        "the scanner must flag the planted metadata row:\n{report}"
    );
    assert!(
        found
            .violations
            .iter()
            .any(|v| v.starts_with("blob ") && v.ends_with("decoded blob contains mailbody-canary")),
        "the scanner must find the planted blob's canary:\n{report}"
    );
    assert!(
        found
            .violations
            .contains(&format!("email {planted}: plaintext message blob")),
        "the scanner must flag the planted message's plaintext blob:\n{report}"
    );
    let planted_id = Id::from_parts(planted, planted).to_string();
    let reply = key
        .jmap_method_call(
            "Email/set",
            json!({ "accountId": key.id_string(), "destroy": [&planted_id] }),
        )
        .await;
    assert_eq!(
        reply.method_response()["destroyed"],
        json!([planted_id]),
        "{reply:?}"
    );
    test.wait_for_tasks().await;
    purge_blobs(test).await;

    // Negative control: a stub rewritten with a plaintext header block alone
    // (its blob still sealed) is flagged by structure.
    // At 1.0 the row is re-encoded around a plaintext header section with
    // the stub's own structure, so only the header section changes.
    let document = documents[0];
    let original = stored_metadata_bytes(test, id, document).await;
    let headers = b"Subject: rewritten\r\n\r\n";
    let rewritten = {
        let row = MetadataRow::deserialize(&original).unwrap();
        let metadata = row.unarchive().unwrap();
        MetadataRow::encode(
            stub_structure(metadata.blob_hash(), headers.len(), metadata.blob_size()),
            headers,
        )
        .unwrap()
    };
    write_metadata_row(test, id, document, rewritten).await;
    let found = scan(test, id).await;
    let rewritten_key = format!("{:?}", metadata_row_key(id, document));
    assert_eq!(
        found.violations,
        vec![format!(
            "subspace {:?} key {rewritten_key}: plaintext metadata row",
            subspace_char(Subspace::Immutable)
        )],
        "the scanner must flag the rewritten stub, and only it"
    );
    assert_eq!(found.stubs, 1);
    write_metadata_row(test, id, document, original).await;
    let restored = scan(test, id).await;
    assert!(restored.violations.is_empty(), "{:?}", restored.violations);
    assert_eq!(restored.stubs, 2);

    test_search_storage_controls(test).await;

    // Positive control: an ordinary account's message, delivered and
    // indexed by 1.0's ordinary paths, is flagged by every mail rule.
    let plain = test
        .account("admin@example.com")
        .create_user_account(
            MAIL_PLAIN,
            STRONG,
            "Plain mail",
            &[],
            super::user_permissions(),
        )
        .await;
    let plain_id = plain.id().document_id();
    SmtpConnection::connect()
        .await
        .ingest(
            "sender@example.org",
            &[MAIL_PLAIN],
            "From: Ordinary <ordinary@example.org>\r\nSubject: ordinary control\r\n\r\nordinary body text\r\n",
        )
        .await;
    wait_for_delivery(test).await;
    let ordinary = scan(test, plain_id).await;
    assert_eq!((ordinary.manifests, ordinary.index_blobs), (0, 0));
    let report = ordinary.violations.join("\n");
    for rule in [
        "plaintext metadata row",
        "sort keys with content",
        "threading key of the account",
        "search term of the account",
        "search document with terms",
        "plaintext message blob",
    ] {
        assert!(
            ordinary.violations.iter().any(|v| v.ends_with(rule)),
            "the ordinary account's records do not trip the rule {rule:?}:\n{report}"
        );
    }
    assert!(
        ordinary.search_account_records > 0 && ordinary.immutables > 0,
        "{ordinary:?}"
    );

    // Cleanup: the messages and the mailbox, and their blobs.
    for account in [&key, &recipient, &plain] {
        test.destroy_all_mailboxes(account).await;
    }
    wait_for_delivery(test).await;
    test.account("admin@example.com")
        .destroy_account(plain)
        .await;
    test.wait_for_tasks().await;
    purge_blobs(test).await;
}

async fn test_search_storage_controls(test: &TestServer) {
    println!("Mail leak scan: search storage negative controls");
    let admin = test.account("admin@example.com");
    let plain = admin
        .create_user_account(
            "plainmail59@example.com",
            STRONG,
            "Search leak control",
            &[],
            user_permissions(),
        )
        .await;
    let id = plain.id().document_id();
    let baseline = scan(test, id).await;
    assert_eq!((baseline.manifests, baseline.index_blobs), (0, 0));
    assert!(baseline.violations.is_empty(), "{:?}", baseline.violations);

    for (bytes, expected_index, expected_violations) in [
        (
            b"mailbody-canary".as_slice(),
            0,
            &[
                "principal-linked blob is not a sealed index blob",
                "decoded blob contains mailbody-canary",
            ][..],
        ),
        (
            b"\x01\x01mailbox-canary".as_slice(),
            1,
            &["index blob contains mailbox-canary"][..],
        ),
    ] {
        let server = &test.server;
        let (hash, hold) = server
            .hold_blob(
                id,
                BlobHash::generate(bytes),
                bytes,
                60,
                &server.core.blob.email,
            )
            .await
            .unwrap();
        let link = || BlobOp::Link {
            hash: hash.clone(),
            to: BlobLink::Document,
        };
        let mut batch = BatchBuilder::new();
        batch
            .with_account_id(id)
            .with_collection(Collection::Principal)
            .with_document(0)
            .set(link(), BlobLinkValue::new(bytes.len()));
        hold.release(&mut batch);
        server.commit_batch(batch).await.unwrap();
        let found = scan(test, id).await;
        assert_eq!(found.index_blobs, expected_index);
        let label = format!("blob {:?}", hash.as_slice());
        for expected in expected_violations {
            assert!(
                found.violations.contains(&format!("{label}: {expected}")),
                "{found:?}"
            );
        }
        assert!(
            !found.found.iter().any(|hit| hit.starts_with(&label)),
            "{found:?}"
        );

        let mut batch = BatchBuilder::new();
        batch
            .with_account_id(id)
            .with_collection(Collection::Principal)
            .with_document(0)
            .clear(ValueClass::Blob(link()));
        if expected_index == 1 {
            // The same payload behind an adjacent document link is still
            // scanned generically, with no scoped count or index violation.
            batch
                .with_document(1)
                .set(link(), BlobLinkValue::new(bytes.len()));
        }
        server.commit_batch(batch).await.unwrap();
        if expected_index == 1 {
            let adjacent = scan(test, id).await;
            assert_eq!(adjacent.index_blobs, 0);
            assert_eq!(adjacent.violations, baseline.violations);
            assert!(
                adjacent
                    .found
                    .contains(&format!("{label}: decoded blob contains mailbox-canary"))
            );
            let mut batch = BatchBuilder::new();
            batch
                .with_account_id(id)
                .with_collection(Collection::Principal)
                .with_document(1)
                .clear(ValueClass::Blob(link()));
            server.commit_batch(batch).await.unwrap();
        }
        purge_blobs(test).await;
        assert!(
            server
                .get_blob(hash.as_slice(), 0..usize::MAX)
                .await
                .unwrap()
                .is_none()
        );
    }

    let original = manifest_bytes(test, id).await;
    assert!(original.is_none());
    write_manifest_bytes(test, id, Some(b"mailbox-canary".to_vec())).await;
    let found = scan(test, id).await;
    let key = document_key(
        id,
        Collection::Principal,
        PrincipalField::ZeroAccessSearch as u8,
        0,
    );
    let label = format!(
        "subspace {:?} key {key:?}",
        subspace_char(Subspace::Property)
    );
    assert_eq!(found.manifests, 1);
    assert!(
        found
            .violations
            .iter()
            .any(|v| v.starts_with(&format!("{label}: field 152 does not parse as a manifest:")))
    );
    assert!(
        found
            .violations
            .contains(&format!("{label}: manifest contains mailbox-canary"))
    );
    assert!(!found.found.iter().any(|hit| hit.starts_with(&label)));
    write_manifest_bytes(test, id, original).await;
    let restored = scan(test, id).await;
    assert_eq!((restored.manifests, restored.index_blobs), (0, 0));
    assert_eq!(restored.violations, baseline.violations);
    admin.destroy_account(plain).await;
    test.wait_for_tasks().await;
}

/// Release 5, iMIP spec 8.4: `test_imip`'s two key accounts. The first
/// receives an outside organizer's invitations and organizes its own; the
/// second is an attendee of the latter.
const IMIP_KEY: &str = "imip-leak-key@example.com";
const IMIP_KEY2: &str = "imip-leak-key2@example.com";
/// The outside organizer (an address, so the canary is in the sender
/// carrier, the sink's REPLY and the envelope) and the same canary as the
/// From header's display name, so the row and blob checks keep their teeth.
const IMIP_SENDER: &str = "imipleak-sender-canary@remote.test";
const IMIP_FROM: &str = "\"imipleak-sender-canary\" <imipleak-sender-canary@remote.test>";
/// The outside attendee of the key organizer's invitation.
const IMIP_OUT_ATT: &str = "imipleak-out-att-canary@remote.test";
/// The UIDs of the inbound invitation (delivered, drained and accepted), the
/// outbound one (the key organizer's, refreshed and deleted) and the
/// inbound one left pending for the scan. None holds a canary.
const IMIP_IN: &str = "imipleak-in";
const IMIP_OUT: &str = "imipleak-out";
const IMIP_PENDING: &str = "imipleak-pending";
/// Every canary this module introduces: each must be in the scan's list and
/// in what the module sends, so a misspelled one cannot pass vacuously.
const IMIP_CANARIES: [&str; 8] = [
    "imipleak-sum-canary",
    "imipleak-loc-canary",
    "imipleak-desc-canary",
    "imipleak-cn-canary",
    "imipleak-addr-canary",
    "imipleak-sender-canary",
    "imipleak-out-sum-canary",
    "imipleak-out-att-canary",
];

/// An outside organizer's invitation to `IMIP_KEY`, with a canary in the
/// summary, location, description, the attendees' names and an attendee's
/// address, organized by the sender canary.
fn imip_invitation(uid: &str) -> String {
    format!(
        concat!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//za//imip leak//EN\r\nBEGIN:VEVENT\r\n",
            "UID:{uid}\r\nDTSTAMP:20260101T000000Z\r\nDTSTART:20990112T090000Z\r\n",
            "DTEND:20990112T100000Z\r\nSEQUENCE:0\r\nSUMMARY:imipleak-sum-canary\r\n",
            "LOCATION:imipleak-loc-canary\r\nDESCRIPTION:imipleak-desc-canary\r\n",
            "ORGANIZER;CN=imipleak-cn-canary:mailto:imipleak-sender-canary@remote.test\r\n",
            "ATTENDEE;CN=imipleak-cn-canary;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:imip-leak-key@example.com\r\n",
            "ATTENDEE;CN=imipleak-cn-canary:mailto:imipleak-addr-canary@remote.test\r\n",
            "END:VEVENT\r\nEND:VCALENDAR\r\n"
        ),
        uid = uid
    )
}

/// A key organizer's invitation to `IMIP_KEY2` and to an outside attendee
/// whose address is a canary, with a canary in the summary.
fn imip_outbound() -> String {
    imip_event(IMIP_OUT, IMIP_KEY, &[IMIP_KEY2, IMIP_OUT_ATT], 0, "").replace(
        &format!("SUMMARY:imip {IMIP_OUT}"),
        "SUMMARY:imipleak-out-sum-canary",
    )
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

/// Every form a 16-byte token takes in mail or storage (iMIP spec 8.4):
/// base64url without padding (the `X-ZA-RSVP-TOKEN` form), standard base64
/// with and without padding, the standard base64 of a stream the token sits
/// in at each of the three alignments (preceded by 0, 1 and 2 bytes: only the
/// characters of the groups of three bytes that lie wholly inside the token,
/// which do not depend on its neighbours), and lower and upper hex.
fn token_forms(tokens: &[[u8; 16]]) -> Vec<Vec<u8>> {
    let mut forms = Vec::new();
    for token in tokens {
        forms.push(URL_SAFE_NO_PAD.encode(token).into_bytes());
        forms.push(STANDARD.encode(token).into_bytes());
        forms.push(STANDARD_NO_PAD.encode(token).into_bytes());
        for lead in 0..3usize {
            let mut stream = vec![0u8; lead];
            stream.extend_from_slice(token);
            stream.resize(stream.len().div_ceil(3) * 3, 0);
            let text = STANDARD.encode(&stream);
            let (first, last) = (lead.div_ceil(3), (lead + token.len()) / 3);
            forms.push(text.as_bytes()[first * 4..last * 4].to_vec());
        }
        let hex: String = token.iter().map(|b| format!("{b:02x}")).collect();
        forms.push(hex.to_uppercase().into_bytes());
        forms.push(hex.into_bytes());
    }
    forms
}

/// `token_forms` finds a token in the standard base64 of any stream that
/// holds it, whatever precedes it, and in hex, and not another token.
fn token_form_controls() {
    let token = *b"za-imipleak-tok!";
    // Differs in every group of three bytes: the stable inner characters of a
    // token's forms are a prefix or a middle slice of its bytes, so a token
    // that shares them would match by design.
    let other = *b"QRSTUVWXYZ012345";
    let forms = token_forms(&[token]);
    for lead in 0..6usize {
        let mut stream = vec![0xC3u8; lead];
        stream.extend_from_slice(&token);
        stream.extend_from_slice(&[0xA7; 5]);
        let text = STANDARD.encode(&stream);
        assert!(
            forms.iter().any(|form| contains(text.as_bytes(), form)),
            "a token after {lead} bytes is not found in its base64"
        );
        let mut stream = vec![0xC3u8; lead];
        stream.extend_from_slice(&other);
        stream.extend_from_slice(&[0xA7; 5]);
        let text = STANDARD.encode(&stream);
        assert!(
            !forms.iter().any(|form| contains(text.as_bytes(), form)),
            "another token is found after {lead} bytes"
        );
    }
    let hex: String = token.iter().map(|b| format!("{b:02X}")).collect();
    assert!(forms.iter().any(|form| contains(hex.as_bytes(), form)));
    assert!(
        forms
            .iter()
            .any(|form| contains(URL_SAFE_NO_PAD.encode(token).as_bytes(), form))
    );
}

/// The scanner's controls for release 5's carrier (iMIP spec 4.2): items
/// built in memory and given to `check_item`. A mail-borne pending item is
/// accepted, and so are the carriers of releases 2 and 3; everything the
/// scanner refused before it still refuses (two carriers in either order, a
/// carrier out of place, a carrier on a drained item), and so does a sender
/// carrier of another size or format, or beside a row that does not say
/// "mail-borne".
fn carrier_controls() {
    const ITEM: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//t//EN\r\nMETHOD:REQUEST\r\nBEGIN:VEVENT\r\nUID:imipleak-control\r\nDTSTAMP:20240101T000000Z\r\nDTSTART:20990102T090000Z\r\nDTEND:20990102T100000Z\r\nSEQUENCE:0\r\nSUMMARY:control\r\nORGANIZER:mailto:org@remote.test\r\nATTENDEE:mailto:att@example.com\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    let plain = || {
        ICalendar::parse(ITEM)
            .ok()
            .expect("the control item parses")
    };
    let pending = |pair: Option<&TokenPairs>, token: Option<&[u8; 16]>, sender: Option<&str>| {
        let (public, _) = generate_keypair();
        let mut ical = plain();
        seal_pending_item(&mut ical, 9, &public, pair, token, sender).unwrap();
        ical
    };
    let mail_borne = || ChangedBy::CalendarAddress(String::new());
    let check = |ical: ICalendar, changed_by: ChangedBy, is_pending: bool| {
        let (row, content) = sealed_item_record(ical, changed_by, None, is_pending);
        let mut violations = Vec::new();
        assert!(check_item(&row, &content, "control", &mut violations));
        violations
    };
    let flagged = |violations: Vec<String>, needle: &str, case: &str| {
        assert!(
            violations.iter().any(|v| v.contains(needle)),
            "{case}: expected {needle:?} in {violations:?}"
        );
    };

    // Accepted: a mail-borne pending item, the carriers of the earlier
    // releases, and a drained mail-borne item (the row keeps its empty
    // address once drained, D4).
    let sender = pending(None, None, Some("imipleak-control@remote.test"));
    assert!(ends_carrier_then_key(&sender, SENDER_PROP) && !ends_extra_then_key(&sender));
    assert_eq!(
        check(sender.clone(), mail_borne(), true),
        Vec::<String>::new()
    );
    let mut pairs = TokenPairs::new();
    pairs.insert("att@example.com", [5; 16]);
    let extra = pending(Some(&pairs), None, None);
    assert!(ends_extra_then_key(&extra) && !ends_carrier_then_key(&extra, SENDER_PROP));
    assert_eq!(
        check(extra.clone(), ChangedBy::PrincipalId(3), true),
        Vec::<String>::new()
    );
    assert_eq!(
        check(
            pending(None, Some(&[6; 16]), None),
            ChangedBy::PrincipalId(3),
            true
        ),
        Vec::<String>::new()
    );
    assert_eq!(
        check(pending(None, None, None), ChangedBy::PrincipalId(3), true),
        Vec::<String>::new()
    );
    let keys = SessionKeys::new(9, 1, Secret::random());
    let mut drained = plain();
    seal_drained_item(&mut drained, &keys, 9).unwrap();
    assert_eq!(
        check(drained.clone(), mail_borne(), false),
        Vec::<String>::new()
    );

    // Refused: the row. An address in it, a principal beside the sender
    // carrier, an empty address without one.
    flagged(
        check(
            sender.clone(),
            ChangedBy::CalendarAddress(IMIP_SENDER.into()),
            true,
        ),
        "inbox row names an address",
        "an address in the row",
    );
    flagged(
        check(sender.clone(), ChangedBy::PrincipalId(3), true),
        "pending item with X-ZA-SENDER and a principal row",
        "a principal beside the sender",
    );
    flagged(
        check(pending(None, None, None), mail_borne(), true),
        "pending mail-borne item without X-ZA-SENDER",
        "a mail-borne item without its sender",
    );
    flagged(
        check(extra.clone(), mail_borne(), true),
        "pending mail-borne item without X-ZA-SENDER",
        "a mail-borne item with a pair",
    );

    // Refused: two carriers, in either order and with the reply token; a
    // carrier out of place; a carrier on a drained item.
    let sender_entry = sender.components[0].entries[sender.components[0].entries.len() - 2].clone();
    for (case, carrier) in [
        (
            "an extra before the sender",
            text_entry(EXTRA_PROP, "AAAA".into()),
        ),
        (
            "a reply token before the sender",
            text_entry(RSVP_TOKEN_PROP, "AAAA".into()),
        ),
    ] {
        let mut two = sender.clone();
        let at = two.components[0].entries.len() - 2;
        two.components[0].entries.insert(at, carrier);
        assert!(
            !check(two, mail_borne(), true).is_empty(),
            "{case} is accepted"
        );
    }
    let mut two = extra.clone();
    let at = two.components[0].entries.len() - 1;
    two.components[0].entries.insert(at, sender_entry.clone());
    assert!(
        !check(two, mail_borne(), true).is_empty(),
        "a sender after an extra is accepted"
    );
    let mut misplaced = sender.clone();
    let at = misplaced.components[0].entries.len() - 2;
    let entry = misplaced.components[0].entries.remove(at);
    misplaced.components[0].entries.insert(0, entry);
    assert!(
        !check(misplaced, mail_borne(), true).is_empty(),
        "a sender carrier out of place is accepted"
    );
    let mut on_drained = drained.clone();
    let at = on_drained.components[0].entries.len() - 1;
    on_drained.components[0]
        .entries
        .insert(at, sender_entry.clone());
    flagged(
        check(on_drained, mail_borne(), false),
        "drained item carries X-ZA-SENDER",
        "a sender carrier on a drained item",
    );

    // Refused: a sender bundle of another size or format.
    for (case, text) in [
        (
            "two padding units",
            STANDARD.encode(vec![FORMAT_V1; SENDER_BUNDLE_LEN + PAD]),
        ),
        ("a short bundle", STANDARD.encode(vec![FORMAT_V1; 10])),
        ("format 2", STANDARD.encode(vec![2u8; SENDER_BUNDLE_LEN])),
        ("not base64", "!!!".to_string()),
    ] {
        let mut bad = sender.clone();
        let at = bad.components[0].entries.len() - 2;
        bad.components[0].entries[at] = text_entry(SENDER_PROP, text);
        flagged(check(bad, mail_borne(), true), SENDER_PROP, case);
    }
}

/// Sets `CalendarScheduling::auto_add_invitations`, reloaded. An outside
/// party's invitation for a new UID needs auto-add or a ContactCard of the
/// sender; a card would hold the sender canary in the clear (key accounts
/// keep address books in the clear), so the module turns auto-add on for its
/// own run.
async fn set_auto_add(admin: &Account, on: bool) {
    admin
        .registry_update_setting(
            CalendarScheduling {
                auto_add_invitations: on,
                ..Default::default()
            },
            &[Property::AutoAddInvitations],
        )
        .await;
    admin.reload_settings().await;
}

/// Every inbox item of `accounts`, keyed by (account id, document id).
async fn all_inbox_items(test: &TestServer, accounts: &[u32]) -> Vec<((u32, u32), InboxItem)> {
    let mut all = Vec::new();
    for &account_id in accounts {
        for (document_id, item) in inbox_items(test, account_id).await {
            all.push(((account_id, document_id), item));
        }
    }
    all
}

/// A DELETE through the raw client (5 s), which waits for the fan-out and
/// the mail submission; resolves to the status.
async fn delete_with_mail(name: &str, secret: &str, path: &str) -> u16 {
    HttpRequest::with_credentials(8899, name, secret)
        .send_full(Method::DELETE, path, None, None)
        .await
        .status
        .as_u16()
}

/// Release 5, iMIP spec 8.4: iMIP flows in both directions leave no canary,
/// token or fork carrier outside the sink. Two key accounts: `IMIP_KEY`
/// receives an outside organizer's invitation (delivered, drained, accepted
/// by a REPLY mailed back), organizes its own invitation to `IMIP_KEY2` and
/// an outside attendee, has it refreshed by that attendee (the drain answers
/// by mail) and deletes it (a CANCEL mailed), and receives one more
/// invitation that stays pending for the scan. The task consumer is held
/// across every outbound path; then:
///
/// - no task for either account (invariant 41: mail goes to the SMTP queue in
///   the request, never to the task queue);
/// - the SMTP queue is empty and the sink holds the mail (the positive
///   control: its copies carry the outbound canaries);
/// - the rows name no address (a principal id or the empty address, D4), the
///   pending mail-borne item is `pk`-sealed with neither ORGANIZER nor
///   ATTENDEE visible and opens to the sender;
/// - after the queue's blobs are purged, the whole-store scan finds no
///   canary, and the scanner reads the new carrier (`check_item`);
/// - no token of the organizer's pairs is in the store or in the mail, and
///   no fork carrier is in the mail.
pub async fn test_imip(test: &mut TestServer) {
    println!("Running zero-access leak test of iMIP...");
    carrier_controls();
    token_form_controls();
    let inputs = [
        imip_invitation(IMIP_IN),
        imip_outbound(),
        IMIP_FROM.to_string(),
        IMIP_OUT_ATT.to_string(),
    ]
    .join("\n");
    let listed = all_canaries();
    for canary in IMIP_CANARIES {
        assert!(
            listed.contains(&canary),
            "{canary} is not in the scan's list"
        );
        assert!(
            inputs.contains(canary),
            "{canary} is not in what the module sends"
        );
    }

    let admin = test.account("admin@example.com").clone();
    for (name, description) in [
        (IMIP_KEY, "iMIP leak key"),
        (IMIP_KEY2, "iMIP leak key two"),
    ] {
        let account = admin
            .create_key_user_account(name, STRONG, description, &[], user_permissions())
            .await;
        test.insert_account(account);
    }
    let key = Party::new(test, IMIP_KEY);
    let key2 = Party::new(test, IMIP_KEY2);
    let starts = [
        inbox_ids(test, key.id).await,
        inbox_ids(test, key2.id).await,
    ];
    let keys = za_unlock(test, key.id, STRONG).await;
    set_auto_add(&admin, true).await;
    let _drain = DrainOn::new();
    sink().clear();
    let held = hold_task_consumer(test).await;

    // An outside organizer's invitation: delivered (one pending mail-borne
    // item beside the sealed mail), drained (the event imported) and
    // accepted (the REPLY mailed to the organizer).
    let before = inbox_ids(test, key.id).await;
    deliver(
        "dmarc-imipleak@remote.test",
        IMIP_KEY,
        &itip_mail(IMIP_FROM, IMIP_KEY, "REQUEST", &imip_invitation(IMIP_IN)),
    )
    .await;
    wait_for_queue(test).await;
    assert_eq!(new_inbox_items(test, key.id, &before).await.len(), 1);
    assert_eq!(trigger_drain(IMIP_KEY, STRONG).await, 207);
    let copy = copy_href(test, key.id, IMIP_IN).await;
    set_partstat(&key.client, &copy, IMIP_KEY, "ACCEPTED").await;
    wait_for_queue(test).await;
    assert_eq!(
        sink().count_to(IMIP_SENDER),
        1,
        "the REPLY to the organizer"
    );

    // The key account's own invitation to IMIP_KEY2 and an outside
    // attendee: the pairs are read before the event goes.
    let out_path = format!(
        "/dav/cal/{}/default/{IMIP_OUT}.ics",
        IMIP_KEY.replace('@', "%40")
    );
    assert_eq!(
        put(IMIP_KEY, STRONG, out_path.clone(), imip_outbound()).await,
        201
    );
    wait_for_queue(test).await;
    assert_eq!(
        sink().count_to(IMIP_OUT_ATT),
        1,
        "the REQUEST to the attendee"
    );
    let pairs = stored_pairs(test, &keys, key.id, &format!("default/{IMIP_OUT}.ics"))
        .await
        .expect("the organizer's pairs");
    let tokens: Vec<[u8; 16]> = [IMIP_KEY2, IMIP_OUT_ATT]
        .iter()
        .map(|address| *pairs.get(address).expect("a pair for each attendee"))
        .collect();

    // The attendee's REFRESH, answered by the drain with a REQUEST by mail.
    let before = inbox_ids(test, key.id).await;
    deliver(
        "dmarc-imipleak-att@remote.test",
        IMIP_KEY,
        &itip_mail(
            IMIP_OUT_ATT,
            IMIP_KEY,
            "REFRESH",
            &imip_event(IMIP_OUT, IMIP_KEY, &[IMIP_OUT_ATT], 0, ""),
        ),
    )
    .await;
    wait_for_queue(test).await;
    let refresh = new_inbox_items(test, key.id, &before).await;
    assert_eq!(refresh.len(), 1, "the REFRESH item");
    assert_eq!(trigger_drain(IMIP_KEY, STRONG).await, 207);
    wait_for_queue(test).await;
    assert!(
        !inbox_ids(test, key.id).await.contains(&refresh[0].0),
        "the REFRESH item outlived its answer"
    );
    assert_eq!(sink().count_to(IMIP_OUT_ATT), 2, "the REFRESH's answer");

    // The DELETE: a CANCEL mailed, a CANCEL item for IMIP_KEY2.
    assert_eq!(delete_with_mail(IMIP_KEY, STRONG, &out_path).await, 204);
    wait_for_queue(test).await;
    assert_eq!(sink().count_to(IMIP_OUT_ATT), 3, "the CANCEL");

    // One more invitation, left pending: no DAV request of IMIP_KEY follows
    // before the scan.
    deliver(
        "dmarc-imipleak@remote.test",
        IMIP_KEY,
        &itip_mail(
            IMIP_FROM,
            IMIP_KEY,
            "REQUEST",
            &imip_invitation(IMIP_PENDING),
        ),
    )
    .await;
    wait_for_queue(test).await;
    let pending = pending_ids(test, key.id).await;
    assert_eq!(pending.len(), 1, "the pending mail-borne item");

    // Invariant 41: no iMIP task for either account, with the consumer held
    // across every path above.
    for (account_id, name) in [(key.id, IMIP_KEY), (key2.id, IMIP_KEY2)] {
        assert_eq!(
            itip_tasks_for(test, account_id).await,
            0,
            "a task for the key account {name}"
        );
    }
    drop(held);
    test.wait_for_tasks().await;
    wait_for_queue(test).await;
    assert!(queued_recipients(test).await.is_empty());

    // The sink holds the mail: the positive control (the outbound canaries)
    // and the four messages by recipient. No token and no fork carrier in
    // any message, raw or decoded.
    let sunk = sink().messages();
    assert!(
        sunk.iter().any(|m| m
            .decoded_parts()
            .iter()
            .any(|part| contains(part, b"imipleak-out-sum-canary"))),
        "the positive control: the outbound canary at the sink"
    );
    assert_eq!(
        sunk.len(),
        4,
        "the REPLY, the REQUEST, the REFRESH's REQUEST and the CANCEL"
    );
    let forms = token_forms(&tokens);
    for message in &sunk {
        let mut texts = message.decoded_parts();
        texts.push(message.data.clone());
        for text in &texts {
            assert!(
                forms.iter().all(|form| !contains(text, form)),
                "a token left in mail"
            );
            assert!(!contains(text, b"X-ZA-"), "a fork carrier left in mail");
        }
    }

    // Purge the queue's blobs (they hold the canaries until then), then the
    // rows: no address (a principal id or the empty address), no decoded
    // row with the sender canary. The purge alone, no temporary link expired
    // (final review C-1; spec 8.4's erratum in the plan 15 outcome note).
    purge_blobs(test).await;
    let rows = all_inbox_items(test, &[key.id, key2.id]).await;
    assert!(
        rows.len() >= 4,
        "the items of both accounts: {}",
        rows.len()
    );
    for ((account_id, document_id), item) in &rows {
        assert!(
            matches!(&item.changed_by, ChangedBy::PrincipalId(_))
                || item.changed_by == ChangedBy::CalendarAddress(String::new()),
            "inbox item {account_id}/{document_id}: a row that names an address"
        );
        assert!(
            !format!("{:?}", item.changed_by).contains("imipleak-sender-canary"),
            "inbox item {account_id}/{document_id}: the sender in the row"
        );
    }
    // The mail-borne items of IMIP_KEY: the drained invitation and the
    // pending one, whose tree is `pk`-sealed (wrap 2) with neither ORGANIZER
    // nor ATTENDEE visible and which opens to the sender and the invitation.
    let mail_borne = mail_borne_items(test, key.id).await;
    assert_eq!(
        mail_borne.len(),
        2,
        "the drained and the pending mail-borne item"
    );
    let (pending_item, drained): (Vec<_>, Vec<_>) = mail_borne
        .iter()
        .partition(|(_, item)| item.flags & EVENT_NOTIFICATION_ZA_PENDING != 0);
    assert_eq!((pending_item.len(), drained.len()), (1, 1));
    let (id, item) = pending_item[0];
    assert_eq!(*id, pending[0]);
    assert_eq!(envelope_wrap(&item.event), Some(2));
    assert!(
        item.event
            .components
            .iter()
            .flat_map(|component| &component.entries)
            .all(|entry| !matches!(
                entry.name,
                ICalendarProperty::Organizer | ICalendarProperty::Attendee
            )),
        "an ORGANIZER or ATTENDEE is visible on the pending item"
    );
    let (opened, carriers) = open_pending_item_as(test, key.id, STRONG, *id).await;
    assert_eq!(carriers.sender.as_deref(), Some(IMIP_SENDER));
    assert!(
        opened.to_string().contains("imipleak-sum-canary"),
        "the positive control: the invitation is in the sealed item"
    );

    // The whole-store scan, once the queue's blobs are purged: no canary in
    // any subspace, blob, task or search record, the scanner not blind, the
    // mail-borne item read through `X-ZA-SENDER`.
    for (account_id, name) in [(key.id, IMIP_KEY), (key2.id, IMIP_KEY2)] {
        let found = scan(test, account_id).await;
        assert!(
            found.violations.is_empty(),
            "iMIP leaks in {name}:\n{}",
            found.violations.join("\n")
        );
        assert!(
            found.undelivered.is_empty(),
            "held or queued after delivery in {name}:\n{}",
            found.undelivered.join("\n")
        );
        assert!(found.items >= 2, "{found:?}");
        assert_eq!(found.item_keys, found.items, "{found:?}");
        if account_id == key.id {
            assert_eq!(found.item_senders, 1, "{found:?}");
            assert!(found.stubs >= 3 && found.events >= 1, "{found:?}");
        }
    }

    // Tokens: none in the store, in any form.
    assert!(
        token_hits(test, &tokens).await.is_empty(),
        "a token in the store"
    );

    // Cleanup: the pending items go at store level (a DAV request would
    // drain and import them), then the imported copy, then the drained
    // items.
    for account_id in [key.id, key2.id] {
        for id in pending_ids(test, account_id).await {
            destroy_inbox_item(test, account_id, id).await;
        }
    }
    key.client
        .request_with_headers("DELETE", &copy, [NO_REPLY], "")
        .await
        .with_status(StatusCode::NO_CONTENT);
    key.delete_items_since(test, &starts[0]).await;
    key2.delete_items_since(test, &starts[1]).await;
    assert!(
        mail_borne_items(test, key.id).await.is_empty(),
        "a mail-borne item outlived the module"
    );
    assert_eq!(uid_copies(test, key.id, IMIP_IN).await, 0);
    assert_eq!(uid_copies(test, key.id, IMIP_OUT).await, 0);
    set_auto_add(&admin, false).await;
    sink().clear();
    test.wait_for_tasks().await;
}

/// Release 6 spec 9.5: `test_jmap_calendars`' canaries, written through
/// JMAP only. All are in `EXTRA_CANARIES`.
const JMAPLEAK_TITLE: &str = "jmapleak-title-canary";
const JMAPLEAK_ADDR_CANARY: &str = "jmapcal-leak-addr-canary";
const JMAPLEAK_CANARIES: [&str; 12] = [
    JMAPLEAK_TITLE,
    "jmapleak-desc-canary",
    "jmapleak-loc-canary",
    "jmapleak-part-canary",
    JMAPLEAK_ADDR_CANARY,
    "jmapleak-kw-canary",
    "jmapleak-ovr-canary",
    "jmapleak-task-canary",
    "jmapleak-grantee-canary",
    "jmapleak-calname-canary",
    "jmapleak-caldesc-canary",
    "jmapleak-ownname-canary",
];
/// The outside participant, a sink address whose local part is a canary.
const JMAPLEAK_OUT: &str = "jmapcal-leak-addr-canary@remote.test";
/// The owner's and the grantee's colours of the shared calendar (D14).
const JMAPLEAK_COLOURS: [&str; 2] = ["#a1b2c3", "#c3b2a1"];
const JMAPLEAK_EVENT_UID: &str = "jmapleak-event";
const JMAPLEAK_OVERRIDE: &str = "2031-05-13T10:00:00";
/// The owner's password while its sessions end (a credential change, D19).
const JMAPLEAK_PASSWORD2: &str = "another long passphrase with 2 numbers";

/// One OAuth session of an account: the code it was authorized with and the
/// sign-in's and the refresh's token pairs.
struct LeakSession {
    code: String,
    access: [String; 2],
    refresh: [String; 2],
    grant_id: u64,
}

/// The 32 bytes of a token string's secret. Panics name `label` only.
fn token_secret(token: &str, label: &str) -> Vec<u8> {
    let secret = za_split_token(token)
        .1
        .unwrap_or_else(|| panic!("{label}: the token carries no secret"));
    assert_eq!(secret.len(), SECRET_TEXT_LEN, "{label}: secret length");
    URL_SAFE_NO_PAD
        .decode(secret)
        .unwrap_or_else(|_| panic!("{label}: the secret does not decode"))
}

/// A display alert relative to the start, as JMAP writes one.
fn jmapleak_alert(offset: &str) -> Value {
    json!({
        "@type": "Alert",
        "action": "display",
        "trigger": { "@type": "OffsetTrigger", "relativeTo": "start", "offset": offset },
    })
}

/// The calendar's DAV name (the last segment of its href), which the share
/// endpoints take.
async fn calendar_slug(test: &TestServer, account_id: u32, document_id: u32) -> String {
    let href = test
        .server
        .fetch_groupware_resources(account_id, account_id, SyncCollection::Calendar)
        .await
        .unwrap()
        .format_resource_paths_by_id(document_id)
        .find(|href| href.ends_with('/'))
        .unwrap_or_else(|| panic!("no href for calendar {account_id}/{document_id}"));
    href.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap()
        .to_string()
}

/// Asserts a JMAP `/set` created `i0` and returns its id.
fn created_id(reply: &JmapResponse, step: &str) -> String {
    reply
        .pointer("/methodResponses/0/1/created/i0/id")
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("{step}: nothing created: {reply:?}"))
        .to_string()
}

/// Every string a captured event carries, as captured (case kept), for the
/// trace checks.
fn traced_strings(event: &TracedEvent) -> String {
    let mut out = vec![event.text.clone()];
    for (_, value) in &event.keys {
        strings(value, &mut out);
    }
    out.join(" ")
}

/// Reads `id` back with a keyed `method` call of `caller` in `owner`'s
/// account and asserts that the object holds every value of `expected`. The
/// answer holds no secret, so a failure prints it.
async fn assert_read_back(
    caller: &Account,
    owner: &Account,
    method: &str,
    id: &str,
    expected: &[&str],
    what: &str,
) {
    let reply = caller
        .jmap_method_call(
            method,
            json!({ "accountId": owner.id_string(), "ids": [id] }),
        )
        .await;
    let [object] = reply.list() else {
        panic!("{what}: not read back: {reply:?}");
    };
    let text = object.to_string();
    let missing = expected
        .iter()
        .filter(|value| !text.contains(**value))
        .collect::<Vec<_>>();
    assert!(
        missing.is_empty(),
        "{what}: {missing:?} not read back from {object}"
    );
}

/// Asserts that `hits` is empty, naming each hit by its secret's label and
/// subspace, never by its key or bytes.
fn assert_no_secret(hits: &[(Subspace, Vec<u8>, usize)], labels: &[String], when: &str) {
    let named = hits
        .iter()
        .map(|(subspace, key, i)| {
            format!(
                "{} in subspace {:?} (a key of {} bytes)",
                labels[*i],
                subspace_char(*subspace),
                key.len()
            )
        })
        .collect::<Vec<_>>();
    assert!(
        named.is_empty(),
        "secrets in the store {when}:\n{}",
        named.join("\n")
    );
}

/// Release 6 spec 9.5 (4.3, 4.4, 8; invariants 58, 59, 61, 62, 70; D11, D14,
/// D19): a key account's JMAP calendar writes and its OAuth sessions leave
/// nothing readable at rest. Two key accounts, `jmapcal-leak` (the owner)
/// and `jmapcal-leak-2` (the grantee and invitee), write every canary of
/// `JMAPLEAK_CANARIES` through JMAP over HTTP Basic, inside one trace capture
/// and with the task consumer held; then each signs in through the
/// authorization-code flow and refreshes. Then:
///
/// - the task, before its destroy, read back and scanned at rest;
/// - every canary and both colours read back through keyed gets, so no
///   search below passes on a value the server dropped;
/// - no iMIP task for either account, and the outside participant's mail at
///   the sink (the positive control);
/// - no captured event holds a canary, a colour, a token secret or a hand-off
///   secret (the outside address is exempt in the SMTP, queue and delivery
///   layers, which carry the envelope recipient);
/// - no token secret, code, hand-off secret or MK in any form anywhere in the
///   store, while the sessions are live and after they end; no colour and no
///   canary in any form;
/// - the whole-store scan of each account finds no violation and reads one
///   token record while the sessions are live, none after they end;
/// - the negative controls: junk in field 153 is a violation, and a record
///   holding a secret in the clear is found.
pub async fn test_jmap_calendars(test: &mut TestServer) {
    println!("Running zero-access leak test of JMAP calendars and tokens...");
    let pair = pair(test, "leak").await;
    let test: &TestServer = test;
    let admin = test.account("admin@example.com").clone();
    let (key, key2) = (&pair.key, &pair.key2);
    let (key_id, key2_id) = (pair.key_id, pair.key2_id);
    let account = key.id_string().to_string();

    // The objects the module writes; every canary must be in the scan's list
    // and in what the module sends.
    let calendars = json!({
        "i0": {
            "name": "jmapleak-calname-canary",
            "description": "jmapleak-caldesc-canary",
            "color": JMAPLEAK_COLOURS[0],
            "defaultAlertsWithTime": { "a1": jmapleak_alert("-PT20M") },
        },
        "i1": { "name": "jmapleak-private" },
    });
    let own_entry = json!({ "name": "jmapleak-ownname-canary", "color": JMAPLEAK_COLOURS[1] });
    let override_patch = json!({ "title": "jmapleak-ovr-canary" });
    let event = |calendar_id: &str| {
        json!({
            "@type": "Event",
            "uid": JMAPLEAK_EVENT_UID,
            "title": JMAPLEAK_TITLE,
            "description": "jmapleak-desc-canary",
            "start": "2031-05-06T10:00:00",
            "duration": "PT1H",
            "timeZone": "Etc/UTC",
            "calendarIds": { calendar_id: true },
            "locations": { "l1": { "@type": "Location", "name": "jmapleak-loc-canary" } },
            "keywords": { "jmapleak-kw-canary": true },
            "color": JMAPLEAK_COLOURS[0],
            "useDefaultAlerts": true,
            "recurrenceRule": { "@type": "RecurrenceRule", "frequency": "weekly", "count": 4 },
            "recurrenceOverrides": { JMAPLEAK_OVERRIDE: { "title": "jmapleak override" } },
            "participants": {
                "p0": {
                    "@type": "Participant",
                    "calendarAddress": format!("mailto:{}", key.name()),
                    "roles": { "owner": true, "chair": true },
                    "participationStatus": "accepted",
                },
                "p1": {
                    "@type": "Participant",
                    "name": "jmapleak-part-canary",
                    "calendarAddress": format!("mailto:{}", key2.name()),
                    "kind": "individual",
                    "participationStatus": "needs-action",
                    "expectReply": true,
                },
                "p2": {
                    "@type": "Participant",
                    "calendarAddress": format!("mailto:{JMAPLEAK_OUT}"),
                    "kind": "individual",
                    "participationStatus": "needs-action",
                    "expectReply": true,
                },
            },
        })
    };
    let task = |calendar_id: &str| {
        json!({
            "@type": "Task",
            "uid": "jmapleak-task",
            "title": "jmapleak-task-canary",
            "due": "2031-05-08T10:00:00",
            "calendarIds": { calendar_id: true },
        })
    };
    let grantee_event = |calendar_id: &str| {
        json!({
            "@type": "Event",
            "uid": "jmapleak-grantee",
            "title": "jmapleak-grantee-canary",
            "start": "2031-05-07T10:00:00",
            "duration": "PT1H",
            "timeZone": "Etc/UTC",
            "calendarIds": { calendar_id: true },
            "useDefaultAlerts": true,
        })
    };
    let inputs = [
        calendars.to_string(),
        own_entry.to_string(),
        event("c").to_string(),
        override_patch.to_string(),
        task("c").to_string(),
        grantee_event("c").to_string(),
    ]
    .join("\n");
    let listed = all_canaries();
    for canary in JMAPLEAK_CANARIES {
        assert!(
            listed.contains(&canary),
            "{canary} is not in the scan's list"
        );
        assert!(
            inputs.contains(canary),
            "{canary} is not in what the module sends"
        );
    }

    // Negative control: junk in field 153 is a violation. The field was
    // absent and is cleared again before any assertion.
    assert!(raw_token_record(test, key_id).await.is_none());
    set_raw_token_record(test, key_id, Some(b"jmapleak-junk")).await;
    let found = scan(test, key_id).await;
    set_raw_token_record(test, key_id, None).await;
    assert_eq!(found.token_records, 1, "the junk record was not scanned");
    assert!(
        found
            .violations
            .iter()
            .any(|violation| violation.ends_with("field 153 does not parse as a token record")),
        "junk in field 153 is no violation: {:?}",
        found.violations
    );

    sink().clear();
    let starts = [
        inbox_ids(test, key_id).await,
        inbox_ids(test, key2_id).await,
    ];
    let traced = Traced::start(EventType::variants());
    let drain = DrainOn::new();
    let held = hold_task_consumer(test).await;

    // 1. The owner's calendars: the shared one (name, description, colour,
    // one default alert with time) and an unshared one.
    let reply = key
        .jmap_method_call(
            "Calendar/set",
            json!({ "accountId": account, "create": calendars }),
        )
        .await;
    let [shared, private] = ["i0", "i1"].map(|create| {
        reply
            .pointer(&format!("/methodResponses/0/1/created/{create}/id"))
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("Calendar/set did not create {create}: {reply:?}"))
            .to_string()
    });
    let shared_document = shared.parse::<Id>().unwrap().document_id();

    // 2. The share at level edit, then the grantee's own entry (D14).
    let slug = calendar_slug(test, key_id, shared_document).await;
    share(test, key, key2, key2_id, &slug, "edit").await;
    let reply = key2
        .jmap_method_call(
            "Calendar/set",
            json!({ "accountId": account, "update": { (shared.as_str()): own_entry } }),
        )
        .await;
    reply.updated(&shared);

    // 3. The owner's invitation in the unshared calendar, with scheduling:
    // jmapcal-leak-2 gets a sealed item, the outside participant mail.
    let reply = key
        .jmap_create(
            "CalendarEvent",
            [event(&private)],
            [("sendSchedulingMessages", Value::Bool(true))],
        )
        .await;
    let event_id = created_id(&reply, "the invitation");
    wait_for_queue(test).await;

    // 4. The override's title; a task.
    let reply = key
        .jmap_update(
            "CalendarEvent",
            [(
                event_id.clone(),
                json!({ (format!("recurrenceOverrides/{JMAPLEAK_OVERRIDE}")): override_patch }),
            )],
            Vec::<(&str, Value)>::new(),
        )
        .await;
    reply.updated(&event_id);
    let reply = key
        .jmap_create(
            "CalendarEvent",
            [task(&private)],
            Vec::<(&str, Value)>::new(),
        )
        .await;
    let task_id = created_id(&reply, "the task");

    // 5. The grantee's event in the shared calendar (D11). The request also
    // drains the grantee's inbox: the invitation's copy is imported.
    let reply = key2
        .jmap_create_account(
            key,
            "CalendarEvent",
            [grantee_event(&shared)],
            Vec::<(&str, Value)>::new(),
        )
        .await;
    let grantee_event_id = created_id(&reply, "the grantee's event");

    // The task at rest, before step 6 destroys it: read back with its
    // canary, then one scan of the owner's account with the task present
    // (the scan's event count includes it). The delivered queue blobs, which
    // hold the canaries, are purged first, as before every scan.
    assert_read_back(
        key,
        key,
        "CalendarEvent/get",
        &task_id,
        &["jmapleak-task-canary"],
        "the task",
    )
    .await;
    sink_and_purge_held(test).await;
    wait_for_index_queue(test, key_id, Duration::from_secs(30)).await;
    let found = scan(test, key_id).await;
    assert!(
        found.violations.is_empty(),
        "JMAP calendar leaks in {} with the task present:\n{}",
        key.name(),
        found.violations.join("\n")
    );
    assert!(
        found.events >= 3,
        "{}: {} events with the task present",
        key.name(),
        found.events
    );

    // 6. The task's destroy, with scheduling.
    let reply = key
        .jmap_destroy(
            "CalendarEvent",
            [task_id.as_str()],
            [("sendSchedulingMessages", Value::Bool(true))],
        )
        .await;
    assert_eq!(
        reply.destroyed().collect::<Vec<_>>(),
        [task_id.as_str()],
        "{reply:?}"
    );

    // Every canary and both colours are stored: each read back through a
    // keyed get of the object that holds it, by the account that wrote it.
    assert_read_back(
        key,
        key,
        "Calendar/get",
        &shared,
        &[
            "jmapleak-calname-canary",
            "jmapleak-caldesc-canary",
            JMAPLEAK_COLOURS[0],
        ],
        "the owner's entry of the shared calendar",
    )
    .await;
    assert_read_back(
        key2,
        key,
        "Calendar/get",
        &shared,
        &["jmapleak-ownname-canary", JMAPLEAK_COLOURS[1]],
        "the grantee's entry of the shared calendar",
    )
    .await;
    assert_read_back(
        key,
        key,
        "CalendarEvent/get",
        &event_id,
        &[
            JMAPLEAK_TITLE,
            "jmapleak-desc-canary",
            "jmapleak-loc-canary",
            "jmapleak-part-canary",
            JMAPLEAK_ADDR_CANARY,
            "jmapleak-kw-canary",
            "jmapleak-ovr-canary",
        ],
        "the invitation",
    )
    .await;
    assert_read_back(
        key2,
        key,
        "CalendarEvent/get",
        &grantee_event_id,
        &["jmapleak-grantee-canary"],
        "the grantee's event",
    )
    .await;

    // Invariant 57: no iMIP task for either account, with the consumer held
    // across every write.
    for (account_id, name) in [(key_id, key.name()), (key2_id, key2.name())] {
        assert_eq!(
            itip_tasks_for(test, account_id).await,
            0,
            "an iMIP task for {name}"
        );
    }
    drop(held);
    drop(drain);
    sink_and_purge_held(test).await;
    // The workers finish before any later scan, as in `test_imip`, but not
    // through `test.wait_for_tasks()`: the grantee's event carries default
    // alerts (D11) whose alarm task is due in 2031, and that wait does not
    // skip a task that is not yet due. The due tasks, then each account's
    // index queue (a partition in retry backoff included).
    test.wait_for_tasks_skip_not_due().await;
    for account_id in [key_id, key2_id] {
        wait_for_index_queue(test, account_id, Duration::from_secs(30)).await;
    }

    // Positive control: the outside participant's mail carries the title.
    assert!(
        sink().messages().iter().any(|message| message
            .calendar_part()
            .is_some_and(|part| part.contains(JMAPLEAK_TITLE))),
        "the positive control: the title at the sink"
    );

    // The sessions: a sign-in through the authorization-code flow, the
    // exchange and a refresh, each access token read once.
    let client = za_oauth_client(test, &admin, "za-jmapcal-leak", ZaClientKind::Registered).await;
    let mut sessions = Vec::new();
    for (account_id, account_key) in [(key_id, key), (key2_id, key2)] {
        let name = account_key.name();
        // Not `unwrap_code`: its panic prints the response, and a consent
        // token there would carry a hand-off secret.
        let code = za_authorize(&client, name, STRONG, None, Some(true), None)
            .await
            .location_param("code")
            .unwrap_or_else(|| panic!("{name}: the sign-in did not authorize a code"));
        assert_eq!(
            code.len(),
            CODE_LEN + SECRET_TEXT_LEN,
            "{name}: the code is not 40 characters and a hand-off secret"
        );
        // Final review FD-8: while the hand-off entry is live (in this suite
        // the in-memory store is the data store), the hand-off secret is in
        // no record in any of its forms.
        if account_id == key_id {
            assert!(
                handoff_exists(test, &code).await,
                "{name}: no hand-off entry before the exchange"
            );
            let handoff_secret = URL_SAFE_NO_PAD
                .decode(&code[CODE_LEN..])
                .unwrap_or_else(|_| panic!("{name}: the hand-off secret does not decode"));
            let hits = secret_hits(test, &[handoff_secret.as_slice()]).await;
            assert!(
                hits.is_empty(),
                "{name}: the hand-off secret is stored ({} hits, first in {:?})",
                hits.len(),
                hits.first().map(|(subspace, _, _)| *subspace)
            );
        }
        let TokenResponse::Granted(first) = za_exchange(&client, &code).await else {
            panic!("{name}: the exchange was refused");
        };
        assert!(
            !handoff_exists(test, &code).await,
            "{name}: the hand-off entry outlived its code"
        );
        let first_refresh = first
            .refresh_token
            .unwrap_or_else(|| panic!("{name}: the exchange issued no refresh token"));
        let grant_id = test
            .server
            .decode_access_token(None, &first.access_token)
            .unwrap_or_else(|_| panic!("{name}: the access token does not decode"))
            .grant
            .unwrap_or_else(|| panic!("{name}: the access token has no grant"))
            .id;

        // Negative control, after the first sign-in: a record holding the
        // access secret in the clear is found. The record's bytes are
        // restored before any assertion.
        if account_id == key_id {
            let secret = token_secret(&first.access_token, "the first access token");
            let original = raw_token_record(test, key_id)
                .await
                .expect("the first sign-in left no token record");
            let mut planted = original.clone();
            planted.extend_from_slice(&secret);
            set_raw_token_record(test, key_id, Some(&planted)).await;
            let hits = secret_hits(test, &[secret.as_slice()]).await;
            set_raw_token_record(test, key_id, Some(&original)).await;
            assert!(
                hits.iter()
                    .any(|(subspace, _, _)| *subspace == Subspace::Property),
                "the planted secret was not found in the property subspace ({} hits elsewhere)",
                hits.len()
            );
            assert!(
                raw_token_record(test, key_id).await.as_deref() == Some(original.as_slice()),
                "the token record was not restored"
            );
        }

        let TokenResponse::Granted(refreshed) = za_refresh(&client, &first_refresh).await else {
            panic!("{name}: the refresh was refused");
        };
        let refreshed_refresh = refreshed
            .refresh_token
            .unwrap_or_else(|| panic!("{name}: the refresh issued no refresh token"));
        let own = account_key.id_string().to_string();
        for (label, access) in [
            ("first", &first.access_token),
            ("refreshed", &refreshed.access_token),
        ] {
            let (status, reply) = za_bearer_jmap(
                access,
                CALENDAR_JMAP_USING,
                json!([["Calendar/get", { "accountId": own, "ids": null }, "c0"]]),
            )
            .await;
            assert_eq!(status, 200, "{name}: Calendar/get with the {label} token");
            assert_eq!(
                reply.name_at(0),
                "Calendar/get",
                "{name}: the {label} token's Calendar/get is not keyed: {reply:?}"
            );
        }
        sessions.push(LeakSession {
            code,
            access: [first.access_token, refreshed.access_token],
            refresh: [first_refresh, refreshed_refresh],
            grant_id,
        });
    }

    // Every secret of the sessions and both accounts' MK, each with a label
    // that the failure messages name instead of its value.
    let mut labels = Vec::new();
    let mut secrets: Vec<Vec<u8>> = Vec::new();
    let mut traced_secrets: Vec<(String, String)> = Vec::new();
    for ((account_id, name), session) in [(key_id, key.name()), (key2_id, key2.name())]
        .into_iter()
        .zip(&sessions)
    {
        for (kind, tokens) in [("access", &session.access), ("refresh", &session.refresh)] {
            for (which, token) in ["first", "refreshed"].into_iter().zip(tokens.iter()) {
                let label = format!("{name}'s {which} {kind} secret");
                let text = za_split_token(token).1.unwrap_or_default().to_string();
                secrets.push(token_secret(token, &label));
                labels.push(format!("{label} (bytes)"));
                secrets.push(text.clone().into_bytes());
                labels.push(format!("{label} (text)"));
                traced_secrets.push((label, text));
            }
        }
        let (upstream, handoff) = session.code.split_at(CODE_LEN);
        secrets.push(upstream.as_bytes().to_vec());
        labels.push(format!("{name}'s code"));
        let handoff_bytes = URL_SAFE_NO_PAD
            .decode(handoff)
            .unwrap_or_else(|_| panic!("{name}: the hand-off secret does not decode"));
        secrets.push(handoff_bytes);
        labels.push(format!("{name}'s hand-off secret (bytes)"));
        secrets.push(handoff.as_bytes().to_vec());
        labels.push(format!("{name}'s hand-off secret (text)"));
        traced_secrets.push((format!("{name}'s hand-off secret"), handoff.to_string()));
        secrets.push(
            za_unlock(test, account_id, STRONG)
                .await
                .mk()
                .as_bytes()
                .to_vec(),
        );
        labels.push(format!("{name}'s MK"));
    }

    // The trace capture ends here: no event names a canary, a colour or a
    // secret. The outside address is exempt in the SMTP, queue and delivery
    // layers (the envelope recipient), as in `imip::traces`.
    let captured = traced.finish().await;
    assert!(!captured.is_empty(), "the trace capture saw nothing");
    let mut named = Vec::new();
    for event in &captured {
        let text = traced_strings(event);
        let transit = matches!(
            event.typ,
            EventType::Smtp(_) | EventType::Queue(_) | EventType::Delivery(_)
        );
        for canary in JMAPLEAK_CANARIES {
            if !(canary == JMAPLEAK_ADDR_CANARY && transit) && text.contains(canary) {
                named.push(format!("{canary} in {:?}", event.typ));
            }
        }
        for colour in JMAPLEAK_COLOURS {
            if text.contains(colour) {
                named.push(format!("{colour} in {:?}", event.typ));
            }
        }
        for (label, secret) in &traced_secrets {
            if text.contains(secret.as_str()) {
                named.push(format!("{label} in {:?}", event.typ));
            }
        }
    }
    assert!(named.is_empty(), "traced:\n{}", named.join("\n"));

    // No secret in the store while the sessions are live, and no colour.
    let secret_refs = secrets.iter().map(Vec::as_slice).collect::<Vec<_>>();
    assert_no_secret(
        &secret_hits(test, &secret_refs).await,
        &labels,
        "while the sessions are live",
    );
    let canaries = JMAPLEAK_CANARIES.map(str::as_bytes);
    assert_no_secret(
        &secret_hits(test, &canaries).await,
        &JMAPLEAK_CANARIES.map(str::to_string),
        "(the canaries, in any form)",
    );
    let colours = JMAPLEAK_COLOURS.map(str::as_bytes);
    assert_no_secret(
        &secret_hits(test, &colours).await,
        &JMAPLEAK_COLOURS.map(str::to_string),
        "(the colours)",
    );

    // The whole-store scan of each account: no violation, one token record,
    // the scanner not blind.
    for (account_id, name) in [(key_id, key.name()), (key2_id, key2.name())] {
        let found = scan(test, account_id).await;
        assert!(
            found.violations.is_empty(),
            "JMAP calendar leaks in {name}:\n{}",
            found.violations.join("\n")
        );
        assert_eq!(found.token_records, 1, "{name}: token records");
        assert!(
            found.events >= 1 && found.calendars >= 1,
            "{name}: {} events, {} calendars",
            found.events,
            found.calendars
        );
    }

    // The sessions end: jmapcal-leak-2 revokes its refresh token, and
    // jmapcal-leak changes its password, a credential change (D19).
    assert_eq!(
        za_revoke_token(&client, &sessions[1].refresh[1]).await,
        200,
        "{}: the revocation",
        key2.name()
    );
    za_post(
        "password",
        &json!({ "username": key.name(), "password": STRONG, "new_password": JMAPLEAK_PASSWORD2 }),
    )
    .await
    .expect(200);
    for (account_id, name) in [(key_id, key.name()), (key2_id, key2.name())] {
        assert!(
            raw_token_record(test, account_id).await.is_none(),
            "{name}: the token record outlived the session"
        );
        assert_eq!(
            scan(test, account_id).await.token_records,
            0,
            "{name}: token records after the session"
        );
    }
    assert_no_secret(
        &secret_hits(test, &secret_refs).await,
        &labels,
        "after the sessions end",
    );

    // Cleanup. The owner's password back (its Basic client and the share
    // endpoints use it); its grant, if the password change left it.
    za_post(
        "password",
        &json!({ "username": key.name(), "password": JMAPLEAK_PASSWORD2, "new_password": STRONG }),
    )
    .await
    .expect(200);
    if test
        .server
        .oauth_grant(sessions[0].grant_id)
        .await
        .unwrap()
        .is_some()
    {
        za_revoke_grant(&test.server, sessions[0].grant_id).await;
    }
    let reply = key
        .jmap_destroy(
            "CalendarEvent",
            [event_id.as_str(), grantee_event_id.as_str()],
            [("sendSchedulingMessages", Value::Bool(false))],
        )
        .await;
    assert_eq!(reply.destroyed().count(), 2, "{reply:?}");
    let copy = copy_href(test, key2_id, JMAPLEAK_EVENT_UID).await;
    pair.dav2
        .request_with_headers("DELETE", &copy, [NO_REPLY], "")
        .await
        .with_status(StatusCode::NO_CONTENT);
    let revoked = za_post(
        "shares/revoke",
        &json!({
            "username": key.name(), "password": STRONG,
            "calendar": slug, "address": key2.name()
        }),
    )
    .await
    .expect(200);
    assert_eq!(revoked["changed"], true);
    let reply = key
        .jmap_method_call(
            "Calendar/set",
            json!({ "accountId": account, "destroy": [shared, private] }),
        )
        .await;
    assert_eq!(reply.destroyed().count(), 2, "{reply:?}");
    Party::new(test, key.name())
        .delete_items_since(test, &starts[0])
        .await;
    Party::new(test, key2.name())
        .delete_items_since(test, &starts[1])
        .await;
    assert_eq!(uid_copies(test, key_id, JMAPLEAK_EVENT_UID).await, 0);
    assert_eq!(uid_copies(test, key2_id, JMAPLEAK_EVENT_UID).await, 0);
    za_drop_oauth_client(test, &admin, client).await;
    sink().clear();
    finish(test, "leak").await;
}

pub async fn test(test: &mut TestServer) {
    println!("Running zero-access leak regression test...");
    test_shared_structure(test).await;
    let name = "key2@example.com";
    let id = test.account(name).id().document_id();
    let client = DummyWebDavClient::new(id, name, STRONG, name);
    let cal = "/dav/cal/key2%40example.com/leak/";
    let copy = "/dav/cal/key2%40example.com/leak-copy/";

    // Everything the spec lists, written through CalDAV: collection name,
    // description, colour, custom timezone; event tree, display name, dead
    // property; a VTODO; an email alarm.
    client
        .request(
            "MKCALENDAR",
            cal,
            mkcalendar_body(&[
                ("D:displayname", "leakcal-canary"),
                ("A:calendar-description", "leakdesc-canary"),
                ("C:calendar-color", "leakcolor-canary"),
            ]),
        )
        .await
        .with_status(StatusCode::CREATED);
    let tz = crate::webdav::TEST_VTIMEZONE_1
        .replace("Eastern Standard Time (US Canada)", "leaktz-canary")
        .replace(
            "TZOFFSETTO:-0500\n",
            "TZOFFSETTO:-0500\nCOMMENT:leaktzcomment-canary\n",
        )
        .replace('\n', "\r\n");
    client
        .proppatch(cal, [("A:calendar-timezone", tz.as_str())], [], [])
        .await
        .with_status(StatusCode::MULTI_STATUS);
    // Every slot really holds its canary, so a clean scan means sealed, not
    // absent.
    let props = client
        .propfind(
            cal,
            [
                "D:displayname",
                "A:calendar-description",
                "C:calendar-color",
                "A:calendar-timezone",
            ],
        )
        .await;
    let body = props.response.body.as_deref().unwrap_or_default();
    assert!(!body.contains("X-ZA-"), "{body}");
    let props = props.properties(cal);
    props.get("D:displayname").with_values(["leakcal-canary"]);
    props
        .get("A:calendar-description")
        .with_values(["leakdesc-canary"]);
    props
        .get("calendar-color")
        .with_values(["leakcolor-canary", "[xmlns]:http://calendarserver.org/ns/"]);
    let tz_back = props.get("A:calendar-timezone").value().to_string();
    assert!(
        tz_back.contains("leaktz-canary") && tz_back.contains("leaktzcomment-canary"),
        "{tz_back}"
    );
    client
        .request_with_headers("PUT", EVENT_PATH, [CONTENT_TYPE], EVENT)
        .await
        .with_status(StatusCode::CREATED);
    client
        .proppatch(
            EVENT_PATH,
            [
                ("D:displayname", "leakevtname-canary"),
                ("C:leak-dead", "leakdead-canary"),
            ],
            [],
            [],
        )
        .await
        .with_status(StatusCode::MULTI_STATUS);
    let event_props = client
        .propfind(EVENT_PATH, ["D:displayname", "C:leak-dead"])
        .await;
    let body = event_props.response.body.as_deref().unwrap_or_default();
    assert!(!body.contains("X-ZA-"), "{body}");
    let event_props = event_props.properties(EVENT_PATH);
    event_props
        .get("D:displayname")
        .with_values(["leakevtname-canary"]);
    event_props
        .get("leak-dead")
        .with_values(["leakdead-canary", "[xmlns]:http://calendarserver.org/ns/"]);
    let todo = concat!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//t//EN\r\nBEGIN:VTODO\r\n",
        "UID:leak-todo\r\nDTSTAMP:20240101T000000Z\r\nDUE:20240105T000000Z\r\n",
        "SUMMARY:todo-canary\r\nDESCRIPTION:todo-description-canary\r\n",
        "END:VTODO\r\nEND:VCALENDAR\r\n"
    );
    client
        .request_with_headers(
            "PUT",
            "/dav/cal/key2%40example.com/leak/t.ics",
            [CONTENT_TYPE],
            todo,
        )
        .await
        .with_status(StatusCode::CREATED);
    let alarm = format!(
        concat!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//t//EN\r\nBEGIN:VEVENT\r\n",
            "UID:leak-alarm\r\nDTSTAMP:20240101T000000Z\r\nDTSTART:{}\r\n",
            "DTEND;TZID=America/New_York:21250221T180000\r\n",
            "SUMMARY:alarm-event-canary\r\nLOCATION:alarm-location-canary\r\n",
            "BEGIN:VALARM\r\nTRIGGER:-P2S\r\nACTION:EMAIL\r\n",
            "ATTENDEE;CN=alarm-attendee-canary:mailto:key2@example.com\r\n",
            "SUMMARY:alarm-summary-canary\r\nDESCRIPTION:alarm-description-canary\r\n",
            "END:VALARM\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
        ),
        DateTime::from_timestamp(store::write::now() as i64 + 3)
            .to_rfc3339()
            .replace(['-', ':'], "")
    );
    client
        .request_with_headers(
            "PUT",
            "/dav/cal/key2%40example.com/leak/alarm.ics",
            [CONTENT_TYPE],
            alarm,
        )
        .await
        .with_status(StatusCode::CREATED);
    // Hold the consumer across both invitations and the scan: a regression
    // that queued either as a task leaves it in the task queue here, where
    // the scan and the task count see it.
    let key1_id = test.account("key1@example.com").id().document_id();
    let key1 = DummyWebDavClient::new(key1_id, "key1@example.com", STRONG, "key1@example.com");
    let key2_items = inbox_ids(test, id).await;
    let held = hold_task_consumer(test).await;
    client
        .request_with_headers(
            "PUT",
            "/dav/cal/key2%40example.com/leak/sched.ics",
            [CONTENT_TYPE],
            SCHED_EVENT,
        )
        .await
        .with_status(StatusCode::CREATED);
    // Plan 9: key1's invitation reaches key2 as a sealed pending item.
    key1.request_with_headers(
        "PUT",
        "/dav/cal/key1%40example.com/default/fo-leak.ics",
        [CONTENT_TYPE],
        FANOUT_EVENT,
    )
    .await
    .with_status(StatusCode::CREATED);
    let fan_out_items = new_inbox_items(test, id, &key2_items).await;
    assert_eq!(
        fan_out_items.len(),
        1,
        "key1's invitation reached key2 once"
    );
    let fan_out_item = fan_out_items[0].0;
    // iMIP spec 8.5: the email to the outside attendee is sunk and its queue
    // blob purged before the scan.
    sink_and_purge_held(test).await;
    let pending = scan(test, id).await;
    assert!(
        pending.violations.is_empty(),
        "leaks found before the task queue drained:\n{}",
        pending.violations.join("\n")
    );
    assert_eq!(
        itip_tasks_for(test, key1_id).await + itip_tasks_for(test, id).await,
        0,
        "an invitation was queued as a task"
    );
    // The organizer's stored event passes the structural check (`scan`
    // checks only key2's records) and ends with its pair bundle, then its
    // key envelope.
    // Both of 1.0's records, as one `ZaEvent` (row and content); the
    // scanner's `check_event` takes the pair at 1.0 (Task 6).
    let (organizer_event, _) = raw_event_records(test, key1_id, "default/fo-leak.ics").await;
    let mut organizer_violations = Vec::new();
    let organizer = organizer_event.za_event();
    check_event(&organizer, "key1 fo-leak.ics", &mut organizer_violations);
    assert!(
        organizer_violations.is_empty(),
        "the organizer's event:\n{}",
        organizer_violations.join("\n")
    );
    assert!(
        ends_extra_then_key(&organizer.content.data.event),
        "the organizer's root does not end {EXTRA_PROP} then {KEY_PROP}"
    );
    // The fan-out's token for key2 is in the clear nowhere, the held task
    // queue included: its item carries it in the sealed bundle, and no
    // reply item exists here.
    let keys1 = za_unlock(test, key1_id, STRONG).await;
    let fan_out_token = *event_token_pairs(&organizer_event.content, &keys1, key1_id)
        .unwrap()
        .expect("key1's bundle holds pairs")
        .get("key2@example.com")
        .expect("key2's pair");
    let fan_out_hits = token_hits(test, &[fan_out_token]).await;
    assert!(
        fan_out_hits.is_empty(),
        "the fan-out's token in the clear: {fan_out_hits:?}"
    );
    drop(held);
    test.wait_for_tasks().await;
    client
        .request_with_headers(
            "COPY",
            cal,
            [("destination", copy), ("depth", "infinity")],
            "",
        )
        .await
        .with_status(StatusCode::CREATED);
    // Wait for the alarm to fire and its email to be delivered: the task
    // queue holds the alarm until it is due, then the SMTP queue drains.
    wait_for_delivery(test).await;

    // No carrier ever reaches a client.
    for path in [cal, copy] {
        let body = client
            .request_with_headers(
                "PROPFIND",
                path,
                [("depth", "1")],
                "<?xml version=\"1.0\"?><D:propfind xmlns:D=\"DAV:\"><D:allprop/></D:propfind>",
            )
            .await
            .with_status(StatusCode::MULTI_STATUS)
            .body
            .unwrap();
        assert!(
            !body.contains("X-ZA-") && !body.contains(COLLECTION_MARKER),
            "{body}"
        );
    }
    for (path, canary) in [
        (EVENT_PATH, "summary-canary"),
        (
            "/dav/cal/key2%40example.com/leak/t.ics",
            "todo-description-canary",
        ),
        (
            "/dav/cal/key2%40example.com/leak/alarm.ics",
            "alarm-description-canary",
        ),
        (
            "/dav/cal/key2%40example.com/leak-copy/e.ics",
            "xprop-canary",
        ),
        ("/dav/cal/key2%40example.com/leak/sched.ics", "sched-canary"),
    ] {
        let body = client
            .request("GET", path, "")
            .await
            .with_status(StatusCode::OK)
            .body
            .unwrap();
        assert!(
            body.contains(canary) && !body.contains("X-ZA-") && !body.contains(COLLECTION_MARKER),
            "{body}"
        );
    }

    // Invitations spec 11: inbox items in both states and an event whose
    // bundle holds token pairs, as plans 9 and 10 will write them.
    let sender = test.account("plain@example.com").id().document_id();
    let request_id = plant_inbox_item(
        test,
        id,
        ITIP_REQUEST,
        PlantedItem::Pending {
            pair: Some(("itip-pair-canary@example.com", TOKEN_REQUEST)),
            reply_token: None,
        },
        sender,
        None,
    )
    .await;
    let reply_id = plant_inbox_item(
        test,
        id,
        ITIP_REPLY,
        PlantedItem::Pending {
            pair: None,
            reply_token: Some(TOKEN_REPLY),
        },
        sender,
        None,
    )
    .await;
    let drained_id = plant_inbox_item(
        test,
        id,
        ITIP_DRAINED,
        PlantedItem::Drained { password: STRONG },
        sender,
        None,
    )
    .await;
    let mut pairs = TokenPairs::new();
    pairs.insert("itip-pair-canary@example.com", TOKEN_EVENT_A);
    pairs.insert("key2@example.com", TOKEN_EVENT_B);
    plant_sealed_event(
        test,
        id,
        "leak",
        "pairs.ics",
        &EVENT.replace("za-event-1", "za-leak-pairs"),
        STRONG,
        &pairs,
    )
    .await;

    // iMIP spec 8.5: every email sunk and the queue blobs purged first, by
    // the purge alone (final review C-1: a blob held by a temporary link
    // stays for the scan).
    wait_for_queue(test).await;
    purge_blobs(test).await;
    let result = scan(test, id).await;
    println!(
        "Leak scan: {} records, {} archives, {} blobs, {} search index records ({} of the account, none calendar), {} events, {} calendars, {} items, {} emails",
        result.records,
        result.archives,
        result.blobs,
        result.search_records,
        result.search_account_records,
        result.events,
        result.calendars,
        result.items,
        result.emails
    );
    assert!(
        result.violations.is_empty(),
        "leaks found:\n{}",
        result.violations.join("\n")
    );
    // The alarm email was delivered above: no held or queued mail remains.
    assert!(
        result.undelivered.is_empty(),
        "held or queued mail after delivery:\n{}",
        result.undelivered.join("\n")
    );
    // Not blind: e.ics, t.ics, alarm.ics and sched.ics (an in-account
    // collection COPY adds a name to each event document instead of
    // duplicating it), both collections, the alarm email, and its blob
    // (read through the configured blob store, so a filesystem store is
    // covered too).
    assert!(result.events >= 4, "{result:?}");
    assert!(result.calendars >= 2, "{result:?}");
    assert!(result.emails >= 1, "the alarm email was not delivered");
    assert!(result.blobs > 0, "no blob decoded: {result:?}");
    assert!(
        result.search_account_records > 0,
        "no search index entry of the account: the key layout is misread: {result:?}"
    );

    // Inbox items were decoded (the three planted ones and the fan-out's)
    // and each carries its key envelope; the pending requests' pair bundles
    // were seen before their envelopes.
    assert!(result.items >= 4, "{result:?}");
    assert_eq!(result.item_keys, result.items, "{result:?}");
    assert!(result.item_extras >= 2, "{result:?}");
    // The paired event's stored root ends with its pair bundle, then its key
    // envelope: the scan above checked an event that carries pairs.
    // `raw_event` returns the content record, which holds the tree at 1.0.
    let (paired, _) = raw_event(test, id, "leak/pairs.ics").await;
    let paired = paired
        .deserialize::<groupware::calendar::CalendarEventContent>()
        .unwrap();
    assert!(
        ends_extra_then_key(&paired.data.event),
        "the paired event's root does not end {EXTRA_PROP} then {KEY_PROP}"
    );

    // Tokens are in the clear only on the pending reply item, whose
    // `X-ZA-RSVP-TOKEN` is visible by design (spec 3.3); that hit is the
    // positive control.
    let hits = token_hits(
        test,
        &[TOKEN_REQUEST, TOKEN_REPLY, TOKEN_EVENT_A, TOKEN_EVENT_B],
    )
    .await;
    // At 1.0 the reply's message tree, and so its visible token, is in the
    // item's content record (ruling 13).
    let reply_key = document_key(
        id,
        Collection::CalendarEventNotification,
        u8::from(CalendarNotificationField::Content),
        reply_id,
    );
    let on_reply = |subspace: Subspace, key: &[u8], token: usize| {
        subspace == Subspace::Property && key == reply_key.as_slice() && token == 1
    };
    assert!(
        hits.iter().any(|(s, k, t)| on_reply(*s, k, *t)),
        "the visible reply token was not found: {hits:?}"
    );
    let stray: Vec<_> = hits
        .iter()
        .filter(|(s, k, t)| !on_reply(*s, k, *t))
        .collect();
    assert!(
        stray.is_empty(),
        "a token in the clear outside the pending reply item: {stray:?}"
    );

    // Negative control: an unsealed event planted directly must be caught,
    // both by the canary search and by the structural check.
    {
        plant_event(
            test,
            id,
            "leak",
            "planted.ics",
            &EVENT.replace("summary-canary", "negative-canary"),
            None,
        )
        .await;
        test.wait_for_tasks().await;
        let planted = scan(test, id).await;
        let report = planted.violations.join("\n");
        assert!(
            planted
                .violations
                .iter()
                .any(|v| v.contains("negative-canary")),
            "the scanner must catch the planted canary:\n{report}"
        );
        assert!(
            planted
                .violations
                .iter()
                .any(|v| v.ends_with(&format!("missing {KEY_PROP}"))),
            "the scanner must catch the unsealed event structure:\n{report}"
        );
        assert!(
            planted
                .violations
                .iter()
                .any(|v| v.contains("sealed-class property Summary")),
            "the scanner must catch the plaintext SUMMARY:\n{report}"
        );
        println!(
            "Negative control caught {} violations:\n{report}",
            planted.violations.len()
        );
        client
            .request("DELETE", "/dav/cal/key2%40example.com/leak/planted.ics", "")
            .await
            .with_status(StatusCode::NO_CONTENT);
    }

    // Negative control for items: a plaintext item with the pending bit is
    // caught by the canary search and by the item check.
    {
        let negative = plant_inbox_item(
            test,
            id,
            &ITIP_DRAINED.replace("itip-drained-canary", "itip-neg-item-canary"),
            PlantedItem::Plain {
                flags: EVENT_NOTIFICATION_ZA_PENDING,
            },
            sender,
            None,
        )
        .await;
        let key = format!(
            "{:?}",
            archive_key(id, Collection::CalendarEventNotification, negative)
        );
        let planted = scan(test, id).await;
        let report = planted.violations.join("\n");
        assert!(
            planted
                .violations
                .iter()
                .any(|v| v.contains("itip-neg-item-canary")),
            "the scanner must catch the planted item canary:\n{report}"
        );
        assert!(
            planted
                .violations
                .iter()
                .any(|v| v.contains(&key) && v.ends_with(&format!("missing {KEY_PROP}"))),
            "the scanner must catch the unsealed item:\n{report}"
        );
        crate::utils::za::delete_inbox_item(test, &client, id, negative).await;
    }
    key1.request_with_headers(
        "DELETE",
        "/dav/cal/key1%40example.com/default/fo-leak.ics",
        [NO_REPLY],
        "",
    )
    .await
    .with_status(StatusCode::NO_CONTENT);
    for item in [request_id, reply_id, drained_id, fan_out_item] {
        crate::utils::za::delete_inbox_item(test, &client, id, item).await;
    }

    test.wait_for_tasks().await;
    for path in [copy, cal] {
        client
            .request("DELETE", path, "")
            .await
            .with_status(StatusCode::NO_CONTENT);
    }
    test.destroy_all_mailboxes(test.account(name)).await;
}

/// Positive and planted-violation controls for the scanner's rules over
/// 1.0's spaces, with records planted through the store's own key
/// serializer: each new space has a record that its rule flags and one it
/// permits, and every record is the scanned account's except where the
/// control is another account's. The Email partition of the account is held
/// while the queue entries are planted, so the index worker never reads
/// them.
pub async fn test_index_control(test: &mut TestServer) {
    println!("Running zero-access leak scanner index control...");
    // `leak::test` ends by deleting key2's calendars and mailboxes without
    // waiting: their index-queue entries may still be pending. Drain them so
    // the baseline below is stable.
    test.wait_for_tasks().await;
    let id = test.account("key2@example.com").id().document_id();
    let plain_id = test.account("plain@example.com").id().document_id();
    let document_id = u32::MAX - 1;
    let term = |index, account_id| {
        ValueClass::SearchIndex(SearchIndexClass::Term {
            index,
            account_id,
            field: 0,
            term: CheekyHash::new(b"za-control"),
            block_id: 0,
        })
    };
    let document = |index, account_id, document_id| {
        ValueClass::SearchIndex(SearchIndexClass::Document {
            index,
            account_id,
            document_id,
        })
    };
    // (class, value, the violation it trips, or `None`), in the internal
    // search store.
    let search_plants = [
        (
            document(SearchIndex::Calendar, id, document_id),
            IDS_ONLY_DOCUMENT.to_vec(),
            Some("calendar search index entry of the account"),
        ),
        (
            term(SearchIndex::Calendar, id),
            vec![],
            Some("calendar search index entry of the account"),
        ),
        (
            term(SearchIndex::Email, id),
            vec![],
            Some("search term of the account"),
        ),
        // One term listed: not ids only.
        (
            document(SearchIndex::Email, id, document_id),
            vec![1, 0, 0],
            Some("search document with terms"),
        ),
        // Permitted: an ids-only Email document of the account (ruling 64),
        // a Contacts term of the account (ruling 65), another account's
        // Calendar document.
        (
            document(SearchIndex::Email, id, document_id - 1),
            IDS_ONLY_DOCUMENT.to_vec(),
            None,
        ),
        (term(SearchIndex::Contacts, id), vec![], None),
        (
            document(SearchIndex::Calendar, plain_id, document_id),
            IDS_ONLY_DOCUMENT.to_vec(),
            None,
        ),
    ];
    let queue_entry = |created_at| {
        ValueClass::SearchIndex(SearchIndexClass::Queue {
            index: SearchIndex::Email,
            id_prefix: id,
            id_suffix: QueueDocumentId::Assigned(document_id),
            created_at,
        })
    };
    let index_property = |property: u8| {
        ValueClass::IndexProperty(IndexPropertyClass::Hash {
            property,
            hash: Hash128::from(0x5a5a_u128),
        })
    };
    let sort_keys = MessageSortKeys {
        subject: "control".into(),
        ..Default::default()
    }
    .serialize();
    // A `ViewerState` (change id, then container count, big-endian) that
    // counts one container.
    let mut counting_counter = vec![0u8; U64_LEN];
    counting_counter.extend_from_slice(&1u32.to_be_bytes());
    // (collection, class, value, the violation it trips, or `None`), in
    // the data store, keyed on the account and `document_id`.
    let data_plants = [
        (
            Collection::Email,
            queue_entry(1),
            vec![1, 0xAA],
            Some("queue entry carries more than its action"),
        ),
        (Collection::Email, queue_entry(2), vec![0], None),
        (
            Collection::Email,
            index_property(u8::from(EmailField::Threading)),
            vec![],
            Some("threading key of the account"),
        ),
        (
            Collection::Mailbox,
            index_property(u8::from(MailboxField::Name)),
            vec![],
            None,
        ),
        (
            Collection::Email,
            ValueClass::Immutable(u8::from(EmailField::SortKeys)),
            sort_keys,
            Some("sort keys with content"),
        ),
        (
            Collection::Email,
            ValueClass::Immutable(u8::from(EmailField::SortKeys)),
            MessageSortKeys::default().serialize(),
            None,
        ),
        (
            Collection::Calendar,
            ValueClass::Metadata(MetadataClass::Private { viewer: plain_id }),
            vec![1, 2, 3],
            Some("private metadata container of a key account"),
        ),
        (
            Collection::Calendar,
            ValueClass::Metadata(MetadataClass::Viewer { viewer: plain_id }),
            vec![0; METADATA_COUNTER_LEN],
            None,
        ),
        (
            Collection::Calendar,
            ValueClass::Metadata(MetadataClass::Owner { owner: plain_id }),
            vec![0; 5],
            Some("metadata counter shape"),
        ),
        // A well-formed counter that counts one private container of the
        // account on `plain`'s mailboxes (the Task 6 review's F2).
        (
            Collection::Mailbox,
            ValueClass::Metadata(MetadataClass::Owner { owner: plain_id }),
            counting_counter.clone(),
            Some("metadata counter of private containers (1 counted)"),
        ),
        // Shared containers (the review's F8): a mailbox's and a
        // server-level annotation's are flagged by their collection, an
        // address book's (DAV dead properties) is permitted.
        (
            Collection::Mailbox,
            ValueClass::Metadata(MetadataClass::Shared),
            vec![1, 2, 3],
            Some("object metadata of a key account"),
        ),
        (
            Collection::Principal,
            ValueClass::Metadata(MetadataClass::Shared),
            vec![1, 2, 3],
            Some("object metadata of a key account"),
        ),
        (
            Collection::AddressBook,
            ValueClass::Metadata(MetadataClass::Shared),
            vec![1, 2, 3],
            None,
        ),
        (
            Collection::None,
            ValueClass::Any(store::write::AnyClass {
                subspace: Subspace::System,
                key: vec![0x7F, 0x5A],
            }),
            vec![],
            Some("unclassified system record"),
        ),
    ];
    // The account's private container on `plain`'s mailbox, stored under
    // `plain` (the review's F2: the walk reads other owners' records).
    const FOREIGN_RULE: &str =
        "private metadata container of a key account on another account's object";
    let write_foreign = async |set: bool| {
        let mut batch = BatchBuilder::new();
        batch
            .with_account_id(plain_id)
            .with_collection(Collection::Mailbox)
            .with_document(document_id);
        let class = ValueClass::Metadata(MetadataClass::Private { viewer: id });
        if set {
            batch.set(class, vec![1, 2, 3]);
        } else {
            batch.clear(class);
        }
        test.server.store().write_batch(&mut batch).await.unwrap();
    };
    let expected = search_plants
        .iter()
        .filter_map(|(_, _, rule)| *rule)
        .chain(data_plants.iter().filter_map(|(_, _, _, rule)| *rule))
        .chain([FOREIGN_RULE])
        .collect::<Vec<_>>();

    let before = scan(test, id).await;
    assert!(before.violations.is_empty(), "{:?}", before.violations);
    hold_index_partition(test, SearchIndex::Email, id).await;
    // The two sort-key plants share one key: the flagged one is written in
    // a second batch, after the permitted one is scanned with the rest.
    let write = async |plants: &[(Collection, ValueClass, Vec<u8>, Option<&str>)], set: bool| {
        let mut batch = BatchBuilder::new();
        for (collection, class, value, _) in plants {
            batch
                .with_account_id(id)
                .with_collection(*collection)
                .with_document(document_id);
            if set {
                batch.set(class.clone(), value.clone());
            } else {
                batch.clear(class.clone());
            }
        }
        test.server.store().write_batch(&mut batch).await.unwrap();
    };
    let search = internal_search(test);
    let mut batch = BatchBuilder::new();
    for (class, value, _) in &search_plants {
        batch.set(class.clone(), value.clone());
    }
    search.write_batch(&mut batch).await.unwrap();
    let (flagged_sort_keys, rest): (Vec<_>, Vec<_>) =
        data_plants
            .iter()
            .cloned()
            .partition(|(_, class, _, rule)| {
                matches!(class, ValueClass::Immutable(_)) && rule.is_some()
            });
    write(&rest, true).await;
    write_foreign(true).await;

    // The permitted sort keys: every rule but that one's trips.
    let result = scan(test, id).await;
    let mut tripped = expected.clone();
    tripped.retain(|rule| *rule != "sort keys with content");
    for rule in &tripped {
        assert!(
            result.violations.iter().any(|v| v.ends_with(rule)),
            "the planted violation {rule:?} was not flagged: {:?}",
            result.violations
        );
    }
    assert_eq!(
        result.violations.len(),
        tripped.len(),
        "unexpected violations (a permitted plant was flagged): {:?}",
        result.violations
    );
    assert_eq!(
        result.search_account_records,
        before.search_account_records + 6,
        "the six search entries of the account were not all counted"
    );
    // The two entries and the hold's status key.
    assert_eq!(result.queue_records, before.queue_records + 3, "{result:?}");

    // The flagged sort keys over the permitted ones.
    write(&flagged_sort_keys, true).await;
    let result = scan(test, id).await;
    assert!(
        result
            .violations
            .iter()
            .any(|v| v.ends_with("sort keys with content")),
        "the planted sort keys were not flagged: {:?}",
        result.violations
    );
    assert_eq!(
        result.violations.len(),
        expected.len(),
        "{:?}",
        result.violations
    );

    let mut batch = BatchBuilder::new();
    for (class, _, _) in search_plants {
        batch.clear(class);
    }
    search.write_batch(&mut batch).await.unwrap();
    write(&rest, false).await;
    write_foreign(false).await;
    release_index_partition(&test.server, SearchIndex::Email, id).await;
    test.wait_for_tasks().await;
    let after = scan(test, id).await;
    assert!(after.violations.is_empty(), "{:?}", after.violations);
}

#[cfg(test)]
mod tests {
    use super::try_archive;

    #[test]
    fn try_archive_short_values_are_not_archives() {
        for marker in [0xC0u8, 0xA0, 0xE0] {
            assert!(try_archive(&[marker]).is_none());
        }
        // A bare unversioned marker is a valid empty archive; it must only
        // not panic.
        let _ = try_archive(&[0x80]);
        let mut versioned = vec![0u8; 11];
        versioned.push(0xC0);
        assert!(try_archive(&versioned).is_none());
        assert!(try_archive(&[0, 0, 0, 0xA0]).is_none());
        assert!(try_archive(&[0, 0, 0, 0, 0x01]).is_none());
        // Unversioned and long enough: must not panic, result is irrelevant.
        let _ = try_archive(&[0, 0, 0, 0, 0x80]);
    }
}

/// Keep a real multi-generation shared calendar alive while inspecting storage.
/// Each bad archive is restored before any assertion can abort this fixture.
async fn test_shared_structure(test: &mut TestServer) {
    use crate::utils::za::za_post;
    use calcard::icalendar::ICalendarValue;
    use types::acl::AclGrant;
    const OWNER: &str = "leak-shared-owner@example.com";
    const BOB: &str = "leak-shared-bob@example.com";
    const CAROL: &str = "leak-shared-carol@example.com";
    const HOME: &str = "/dav/cal/leak-shared-owner%40example.com/";
    const PATH: &str = "/dav/cal/leak-shared-owner%40example.com/shared/";
    for name in [OWNER, BOB, CAROL] {
        let account = test
            .account("admin@example.com")
            .create_key_user_account(name, STRONG, "Leak sharing", &[], super::user_permissions())
            .await;
        test.insert_account(account);
    }
    let owner = test.account(OWNER).id().document_id();
    let bob = test.account(BOB).id().document_id();
    let carol = test.account(CAROL).id().document_id();
    let alice = DummyWebDavClient::new(owner, OWNER, STRONG, OWNER);
    let reader = DummyWebDavClient::new(bob, BOB, STRONG, BOB);
    alice.request("MKCALENDAR", PATH, "<A:mkcalendar xmlns:A=\"urn:ietf:params:xml:ns:caldav\" xmlns:D=\"DAV:\" xmlns:I=\"http://apple.com/ns/ical/\"><D:set><D:prop><D:displayname>shared-owner-name-canary</D:displayname><I:calendar-color>#C0105A</I:calendar-color></D:prop></D:set></A:mkcalendar>").await.with_status(StatusCode::CREATED);
    for (name, id) in [(BOB, bob), (CAROL, carol)] {
        let public = test.server.za_served_public_key(id).await.unwrap().unwrap();
        super::pinning::pin(OWNER, name, &vault::keys::display_fingerprint(&public))
            .await
            .expect(200);
        za_post("shares/grant", &json!({"username":OWNER,"password":STRONG,"calendar":"shared","address":name,"level":"edit"})).await.expect(200);
    }
    alice
        .request_with_headers(
            "PUT",
            &format!("{PATH}g1.ics"),
            [CONTENT_TYPE],
            EVENT.replace("UID:", "UID:shared-g1-"),
        )
        .await
        .with_status(StatusCode::CREATED);
    za_post(
        "shares/revoke",
        &json!({"username":OWNER,"password":STRONG,"calendar":"shared","grant":carol}),
    )
    .await
    .expect(200);
    alice
        .request_with_headers(
            "PUT",
            &format!("{PATH}g2.ics"),
            [CONTENT_TYPE],
            EVENT.replace("UID:", "UID:shared-g2-"),
        )
        .await
        .with_status(StatusCode::CREATED);
    reader
        .proppatch(
            PATH,
            [("D:displayname", "shared-grantee-name-canary")],
            [],
            [],
        )
        .await
        .with_status(StatusCode::MULTI_STATUS);
    for (client, name) in [
        (&alice, "shared-owner-name-canary"),
        (&reader, "shared-grantee-name-canary"),
    ] {
        let response = client.request("PROPFIND", PATH, "<D:propfind xmlns:D=\"DAV:\" xmlns:I=\"http://apple.com/ns/ical/\"><D:prop><D:displayname/><I:calendar-color/></D:prop></D:propfind>").await.with_status(StatusCode::MULTI_STATUS);
        let body = response.body.unwrap();
        assert!(
            body.contains(name)
                && body.contains("#C0105AFF")
                && body.contains("http://apple.com/ns/ical/"),
            "personal name and the Apple colour (the owner's, which the grantee's entry copies, D14) must be returned"
        );
    }
    let resources = test
        .server
        .fetch_groupware_resources(owner, owner, SyncCollection::Calendar)
        .await
        .unwrap();
    let calendar = resources.by_path("shared").unwrap().document_id();
    let event_id = resources.by_path("shared/g1.ics").unwrap().document_id();
    let original: Calendar = test
        .server
        .store()
        .get_value::<Archive<ArchiveBytes>>(ValueKey::archive(
            owner,
            Collection::Calendar,
            calendar,
        ))
        .await
        .unwrap()
        .unwrap()
        .deserialize()
        .unwrap();
    // At 1.0 an event is a row (its names) and a content record (its tree).
    let (original_records, _) = raw_event_records(test, owner, "shared/g1.ics").await;
    let original_event = original_records
        .meta
        .deserialize::<CalendarEvent>()
        .unwrap();
    let original_content = original_records
        .content
        .deserialize::<CalendarEventContent>()
        .unwrap();
    let archive_field = u8::from(Field::ARCHIVE);
    let content_field = u8::from(CalendarEventField::Content);
    // A malformed archive must return diagnostics and permit exact restoration.
    shared_control(
        test,
        owner,
        Collection::Calendar,
        calendar,
        archive_field,
        Archiver::with_compression(1u8, store::write::Compression::None)
            .untrusted()
            .serialize()
            .unwrap(),
        "malformed calendar archive",
        "calendar archive does not decode",
    )
    .await;
    alice
        .request(
            "MKCALENDAR",
            &format!("{HOME}unshared/"),
            mkcalendar_body(&[("D:displayname", "Unshared control")]),
        )
        .await
        .with_status(StatusCode::CREATED);
    let unshared = test
        .server
        .fetch_groupware_resources(owner, owner, SyncCollection::Calendar)
        .await
        .unwrap()
        .by_path("unshared")
        .unwrap()
        .document_id();
    let mut controls = Vec::new();
    let mut c = original.clone();
    c.acls.clear();
    controls.push(("stale grant entry", c, "shared preference/ACL mismatch"));
    let mut c = original.clone();
    c.preferences.retain(|p| p.account_id != bob);
    controls.push(("ACL without ring", c, "shared preference/ACL mismatch"));
    let owner_index = original
        .preferences
        .iter()
        .position(|p| p.account_id == owner)
        .unwrap();
    let bob_index = original
        .preferences
        .iter()
        .position(|p| p.account_id == bob)
        .unwrap();
    for (label, index, byte, expected) in [
        (
            "owner calendar identity",
            owner_index,
            5,
            "owner ring calendar mismatch",
        ),
        (
            "grant calendar identity",
            bob_index,
            5,
            "grant header mismatch",
        ),
        (
            "grant domain identity",
            bob_index,
            6,
            "grant header mismatch",
        ),
        (
            "grant principal identity",
            bob_index,
            25,
            "grant header mismatch",
        ),
    ] {
        let mut c = original.clone();
        let mut parts = c.preferences[index]
            .name
            .strip_prefix(COLLECTION_MARKER)
            .unwrap()
            .split('|')
            .map(str::to_string)
            .collect::<Vec<_>>();
        let mut ring = STANDARD.decode(&parts[0]).unwrap();
        ring[byte] ^= 0x40;
        parts[0] = STANDARD.encode(ring);
        c.preferences[index].name = format!("{COLLECTION_MARKER}{}", parts.join("|"));
        controls.push((label, c, expected));
    }
    for (label, index, expected) in [
        ("owner carrier", owner_index, "owner carrier shape"),
        ("grant carrier", bob_index, "grant carrier shape"),
    ] {
        let mut c = original.clone();
        c.preferences[index].name.push_str("|extra");
        controls.push((label, c, expected));
    }
    let mut c = original.clone();
    let mut parts = c.preferences[bob_index]
        .name
        .strip_prefix(COLLECTION_MARKER)
        .unwrap()
        .split('|')
        .map(str::to_string)
        .collect::<Vec<_>>();
    let mut ring = STANDARD.decode(&parts[0]).unwrap();
    assert_eq!(u16::from_be_bytes(ring[43..45].try_into().unwrap()), 2);
    ring[43..45].copy_from_slice(&1u16.to_be_bytes());
    ring.truncate(45 + 108);
    parts[0] = STANDARD.encode(ring);
    c.preferences[bob_index].name = format!("{COLLECTION_MARKER}{}", parts.join("|"));
    controls.push(("missing generation", c, "grant header mismatch"));
    let mut c = original.clone();
    c.acls[0].grants.bitmap |= 1 << 20;
    controls.push(("ACL bits", c, "shared ACL bits"));
    let mut c = original.clone();
    c.preferences.push(c.preferences[bob_index].clone());
    controls.push(("duplicate preference", c, "duplicate preference principal"));
    let mut c = original.clone();
    c.acls.push(c.acls[0].clone());
    controls.push(("duplicate ACL", c, "duplicate ACL principal"));
    let mut c = original.clone();
    c.acls.push(AclGrant {
        account_id: u32::MAX - 1,
        grants: c.acls[0].grants,
    });
    controls.push((
        "gone ACL principal",
        c,
        "ACL principal is not a current key account",
    ));
    for field in ["description", "color"] {
        let mut c = original.clone();
        match field {
            "description" => c.preferences[bob_index].description = Some("plain".into()),
            _ => c.preferences[bob_index].color = Some("plain".into()),
        }
        controls.push((field, c, "sealed collection with plaintext fields"));
    }
    for (label, bad, expected) in controls {
        shared_control(
            test,
            owner,
            Collection::Calendar,
            calendar,
            archive_field,
            Archiver::new(bad).serialize().unwrap(),
            label,
            expected,
        )
        .await;
    }
    // 0.16's plaintext dead-property control: at 1.0 dead properties live in
    // the calendar's shared metadata container (rulings 16 and 29), so the
    // control is an unsealed container written by upstream's keyless writer.
    for (collection, document) in [
        (Collection::Calendar, calendar),
        (Collection::CalendarEvent, event_id),
    ] {
        shared_container_control(test, owner, collection, document).await;
    }
    let mut events = Vec::new();
    let mut contents = Vec::new();
    let mut e = original_event.clone();
    let mut second = e.names[0].clone();
    second.parent_id = unshared;
    e.names.push(second);
    events.push((
        "two distinct parents",
        e,
        "shared event must have one parent",
    ));
    let mut e = original_event.clone();
    e.names[0].parent_id = unshared;
    events.push((
        "CK on unshared event",
        e,
        "unshared event requires account envelope",
    ));
    let mut e = original_event.clone();
    e.names[0].parent_id = u32::MAX;
    events.push(("missing parent", e, "event parent calendar missing"));
    for (label, envelope, expected) in [
        (
            "account envelope",
            vec![1, 1].into_iter().chain([0u8; 72]).collect::<Vec<_>>(),
            "shared event requires CK envelope",
        ),
        (
            "unlisted generation",
            {
                let mut v = vec![1, 3];
                v.extend(calendar.to_be_bytes());
                v.extend(999u32.to_be_bytes());
                v.extend([0u8; 72]);
                v
            },
            "shared event generation not listed",
        ),
        (
            "pending envelope",
            vec![1, 2].into_iter().chain([0u8; 104]).collect::<Vec<_>>(),
            "shared event requires CK envelope",
        ),
    ] {
        let mut e = original_content.clone();
        e.data.event.components[0]
            .entries
            .last_mut()
            .unwrap()
            .values = vec![ICalendarValue::Text(STANDARD.encode(envelope))].into();
        contents.push((label, e, expected));
    }
    for (label, bad, expected) in events {
        shared_control(
            test,
            owner,
            Collection::CalendarEvent,
            event_id,
            archive_field,
            Archiver::new(bad).serialize().unwrap(),
            label,
            expected,
        )
        .await;
    }
    for (label, bad, expected) in contents {
        shared_control(
            test,
            owner,
            Collection::CalendarEvent,
            event_id,
            content_field,
            Archiver::new(bad).serialize().unwrap(),
            label,
            expected,
        )
        .await;
    }
    let healthy = scan(test, owner).await;
    assert!(
        healthy.violations.is_empty(),
        "healthy shared fixture: {:?}",
        healthy.violations
    );
    assert!(healthy.calendars > 0 && healthy.events == 2);
    println!(
        "Task11 healthy multi-generation shared fixture and all isolated structural controls passed"
    );
    alice
        .request("DELETE", PATH, "")
        .await
        .with_status(StatusCode::NO_CONTENT);
    alice
        .request("DELETE", &format!("{HOME}unshared/"), "")
        .await
        .with_status(StatusCode::NO_CONTENT);
    for (client, root) in [
        (&alice, HOME),
        (&reader, "/dav/cal/leak-shared-bob%40example.com/"),
    ] {
        let _ = client
            .request("DELETE", &format!("{root}default/"), "")
            .await;
    }
    // ACL notifications are independent disposable inbox records.
    for (name, id) in [(BOB, bob), (CAROL, carol)] {
        let client = DummyWebDavClient::new(id, name, STRONG, name);
        for item in inbox_ids(test, id).await {
            crate::utils::za::delete_inbox_item(test, &client, id, item).await;
        }
    }
    test.wait_for_tasks().await;
    let clean = scan(test, owner).await;
    assert!(
        clean.violations.is_empty(),
        "shared fixture cleanup: {:?}",
        clean.violations
    );
}

/// The `Property` value `field` of the document (a row, `Field::ARCHIVE`,
/// or an event's content record).
fn property_value_key(
    owner: u32,
    collection: Collection,
    document: u32,
    field: u8,
) -> ValueKey<ValueClass> {
    ValueKey {
        account_id: owner,
        collection: collection.into(),
        document_id: document,
        class: ValueClass::Property(field),
    }
}

/// Writes `bad` as the document's record `field`, scans, restores the exact
/// original bytes and checks that the bad scan named `expected` and the
/// restored fixture scans clean.
#[allow(clippy::too_many_arguments)]
async fn shared_control(
    test: &TestServer,
    owner: u32,
    collection: Collection,
    document: u32,
    field: u8,
    bad: Vec<u8>,
    label: &str,
    expected: &str,
) {
    let original = test
        .server
        .store()
        .get_value::<RawValue>(property_value_key(owner, collection, document, field))
        .await
        .unwrap()
        .unwrap()
        .0;
    async fn write(
        test: &TestServer,
        owner: u32,
        collection: Collection,
        document: u32,
        field: u8,
        bytes: Vec<u8>,
    ) {
        let mut batch = BatchBuilder::new();
        batch
            .with_account_id(owner)
            .with_collection(collection)
            .with_document(document)
            .set(ValueClass::Property(field), bytes);
        test.server.store().write_batch(&mut batch).await.unwrap();
    }
    write(test, owner, collection, document, field, bad).await;
    use futures::FutureExt;
    let bad_scan = std::panic::AssertUnwindSafe(scan(test, owner))
        .catch_unwind()
        .await;
    write(test, owner, collection, document, field, original.clone()).await;
    let restored_bytes = test
        .server
        .store()
        .get_value::<RawValue>(property_value_key(owner, collection, document, field))
        .await
        .unwrap()
        .unwrap()
        .0;
    assert_eq!(original, restored_bytes, "{label}: raw archive restoration");
    let restored = scan(test, owner).await;
    assert!(
        bad_scan.is_ok(),
        "{label}: scanner must return violations instead of panicking"
    );
    let bad_scan = bad_scan.unwrap();
    assert!(
        bad_scan.violations.iter().any(|v| v.contains(expected)),
        "{label}: expected {expected}: {:?}",
        bad_scan.violations
    );
    assert!(
        restored.violations.is_empty(),
        "{label}: restored fixture: {:?}",
        restored.violations
    );
    println!("Task11 corruption control {label}: {expected}; exact raw restoration and clean scan");
}

/// The object-metadata rule's control on a key account's calendar or event:
/// a plaintext shared container (a DAV dead property, as a legacy writer or
/// an ordinary account stores one) written by upstream's keyless writer is
/// flagged; the exact stored container and row bytes are then restored and
/// the fixture scans clean.
async fn shared_container_control(
    test: &TestServer,
    owner: u32,
    collection: Collection,
    document: u32,
) {
    let container_key = ValueKey {
        account_id: owner,
        collection: collection.into(),
        document_id: document,
        class: ValueClass::Metadata(MetadataClass::Shared),
    };
    let row_key = property_value_key(owner, collection, document, u8::from(Field::ARCHIVE));
    let raw = async |key: &ValueKey<ValueClass>| {
        test.server
            .store()
            .get_value::<RawValue>(key.clone())
            .await
            .unwrap()
            .map(|value| value.0)
    };
    let container = raw(&container_key).await;
    let row = raw(&row_key).await.expect("the container's document");
    plant_container(
        test,
        owner,
        collection,
        document,
        Some(plain_dav_container(&[(
            "http://apple.com/ns/ical/",
            "calendar-color",
            "plain-container-colour",
        )])),
    )
    .await;
    let bad = scan(test, owner).await;
    let mut batch = BatchBuilder::new();
    batch
        .with_account_id(owner)
        .with_collection(collection)
        .with_document(document)
        .set(ValueClass::Property(u8::from(Field::ARCHIVE)), row.clone());
    match &container {
        Some(container) => batch.set(
            ValueClass::Metadata(MetadataClass::Shared),
            container.clone(),
        ),
        None => batch.clear(ValueClass::Metadata(MetadataClass::Shared)),
    };
    test.server.store().write_batch(&mut batch).await.unwrap();
    test.server
        .invalidate_local_caches(&[common::ipc::CacheInvalidation::GroupwareResources(owner)]);
    assert_eq!(
        raw(&container_key).await,
        container,
        "{collection:?}: container restoration"
    );
    assert_eq!(
        raw(&row_key).await,
        Some(row),
        "{collection:?}: row restoration"
    );
    assert!(
        bad.violations
            .iter()
            .any(|v| v.ends_with("unsealed shared container")),
        "{collection:?}: the plaintext container was not flagged: {:?}",
        bad.violations
    );
    let restored = scan(test, owner).await;
    assert!(
        restored.violations.is_empty(),
        "{collection:?}: restored fixture: {:?}",
        restored.violations
    );
    println!("Task 6 container control on {collection:?}: flagged, restored, clean scan");
}
