/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! Test-mode hooks of invitations spec 11, compiled only under `test_mode`
//! like release 1's auth-cache pauses (`za_test` in
//! `crates/http/src/auth/authenticate.rs`), whose `Pause` shape this copies.
//! None changes behaviour while unset. A pause is one-shot and keyed by
//! account id: only the first request for that account reaching the point
//! takes it; requests for other accounts pass and leave it set.
//!
//! - `FAN_OUT_PAUSE`: in the fan-out, between an item's document-id
//!   assignment and its commit, keyed by the recipient
//!   (`groupware::calendar::fanout`).
//! - `PUT_PAUSE`: in the CalDAV PUT handler right after the resource
//!   snapshot (`fetch_dav_resources`), keyed by the account
//!   (`dav::calendar::update`).
//! - `COMMIT_PAUSE`: immediately before a key account's leased create
//!   commits, after the fan-out and the seal
//!   (`groupware::calendar::pipeline::create::za_create_event`, and again
//!   in `groupware::calendar::pipeline::uid::za_commit_create`).
//! - `UPDATE_COMMIT_PAUSE`: immediately before an event update commit,
//!   keyed by the event owner. The plain commit is in `dav::calendar::update`;
//!   the key commit follows fan-out and sealing
//!   (`groupware::calendar::pipeline::update::za_commit_update`).
//! - `DELETE_COMMIT_PAUSE`: immediately before an event DELETE commit,
//!   after fan-out, keyed by the event owner
//!   (`groupware::calendar::pipeline::delete`).
//! - `CALENDAR_DELETE_FENCE_PAUSE` (PR #90 review RA-3): in a key calendar's
//!   delete, after the second child-list comparison has added the change-id
//!   fence and immediately before the commit, keyed by the owner
//!   (`groupware::calendar::pipeline::delete::za_commit_delete`).
//! - `CALENDAR_DELETE_BUILT_PAUSE` (PR #90 second review C4633314478): in a
//!   key calendar's delete, after the batch is built and before the
//!   unwritten-child refusal and the size check, keyed by the owner
//!   (`groupware::calendar::pipeline::delete::za_delete_calendar`).
//! - `UNFENCED_CALENDAR_DELETE` (PR #90 review RA-2): while it names an
//!   account, that account's key calendar delete takes the form a store
//!   without the fence's contract keeps (commit points, no size refusal, no
//!   fence; `za_delete_calendar`). Set it through `UnfencedCalendarDelete`,
//!   whose drop clears it.
//! - `COMMIT_FAIL_ONCE`: the commit of a key account's PUT create fails once
//!   with an internal error after its fan-out, keyed by the account
//!   (`groupware::calendar::pipeline::uid::za_commit_create`).
//! - `UPDATE_COMMIT_FAIL_ONCE`: the first commit of a key account's PUT
//!   update fails once with an internal error after its fan-out, in place of
//!   `commit_batch`'s result, keyed by the event owner
//!   (`groupware::calendar::pipeline::update::za_commit_update`, iMIP spec 8.2).
//! - `DELETE_COMMIT_FAIL_ONCE`: the commit of a key account's event or
//!   collection DELETE fails once with an internal error after its
//!   fan-outs, in place of `commit_batch`'s result, keyed by the event owner
//!   (`groupware::calendar::pipeline::delete`, iMIP spec 8.2).
//! - `IMIP_SUBMIT_FAIL_ONCE`: the account's next iMIP submission answers
//!   `Failed` without reaching the submitter, keyed by the event's account
//!   (`common::za::imip::za_imip_submit`, iMIP spec 5.3).
//! - `PIN_READ_FAIL_ONCE`: the account's next pin-state read
//!   (`Server::za_pin_state`) fails once with a store error, keyed by the
//!   session's account (`common::auth::vault`; the drain's REFRESH answer,
//!   iMIP spec 7's transient class, PR review ruling O-4).
//! - `TOKEN_HANDOFF_WRITE_PAUSE`: in `za_handoff_put` after the revision
//!   check and seal, immediately before storing the hand-off (release 6, D6).
//! - `TOKEN_EXCHANGE_PAUSE`: in `za_token_issue` after the binding check
//!   and before the batch, keyed by the account.
//! - `VERIFIED_READ_PAUSE` (upgrade design, Task 5 wave B): in
//!   `authenticate_basic`, after a key account's primary password or app
//!   password was verified against its vault record (and published wrap)
//!   and before the shared account token is loaded or built, keyed by the
//!   account (`common::auth::authentication`).
//! - `STREAM_SUBSCRIBE_PAUSE`, `STREAM_DISPATCH_PAUSE`, `STREAM_FLUSH_PAUSE`
//!   and `STREAM_EMIT_PAUSE` (upgrade design, Task 5 wave C), keyed by the
//!   account: in `handle_websocket_stream` after the upgrade and before the
//!   push subscription, before a request's renewal and before a push
//!   flush's currency test; in the EventSource stream after a wake and
//!   before its renewal (`jmap::websocket::stream`, `jmap::api::event_source`).
//! - `VAULT_READ_FAIL_ONCE` (task 5 fix wave, review R10): one vault record
//!   read (`Server::za_vault_record`) of the account fails with a store
//!   error, keyed by the account: its next read, or (fix wave 2, F1) the
//!   read after a given number of its reads passed. Set it through the
//!   disarming guard `VaultReadFailOnce`, which refuses a second arming
//!   while one is active (F8). A renewal then meets a transient vault error,
//!   whether at the account token's load, at the account's load or at the
//!   renewal check's read.
//! - `RENEWAL_CHECK_PAUSE` (task 5 fix wave, review R8): in
//!   `Server::za_renewal_check`, after upstream's renewal and before the
//!   vault record is read, keyed by the account.
//! - `TOKEN_VERSION_CHECK_PAUSE`: at the head of `za_refuse_unversioned_token`,
//!   keyed by the account (PR #90 review C4633314515: an authentication
//!   slowed after the decode). That function runs for an access token's
//!   authentication, between its decode and its grant read, and for every
//!   validation of a grant-bound token (the refresh grant, introspection,
//!   `/api` token validation); an armed pause parks whichever call for that
//!   account comes first.
//! - `TOKEN_FORGET_PAUSE`: at the head of `za_token_forget_grant`, before
//!   `TOKEN_FORGET_FAIL_ONCE` and any read, keyed by the account (PR #90
//!   review C4617611602: a grant's deletion parked in its token cleanup).
//! - `TOKEN_FORGET_FAIL_ONCE`: at the head of `za_token_forget_grant`,
//!   returns a store error before any read, keyed by the account.
//! - `TOKEN_REFRESH_READ_PAUSE`: at the head of `za_token_refresh`, after
//!   the grant's rotation and before the refresh's first record read, keyed
//!   by the account (release 6, spec 4.5).
//! - `TOKEN_REFRESH_WRITE_PAUSE`: in `za_token_refresh` after MK opened and
//!   the entries built, before the batch, keyed by the account.
//! - `TOKEN_REFRESH_WRITE_FAIL_ONCE`: in `za_token_refresh` after the write
//!   pause point, the batch is not written and a store error returns, keyed
//!   by the account.
//! - `TASK_CONSUMER_PAUSE`: the task manager's consumer loop takes no task
//!   while it is held; global (`services::task_manager::manager`).
//! - The lease-duration override: stands in for `ZA_UID_LEASE_SECS`, which
//!   is read once per process.
//! - The redelivery batch override: stands in for `REDELIVER_BATCH`, the
//!   entries one `contacts/pin` call attempts (`http::api::contacts`,
//!   through `common::za::redeliver_batch_override`).
//! - `DRAIN_LOOKUP_PAUSE`: in the drain's import, after the first UID
//!   lookup found nothing and before the creation lease, and in its mail
//!   arm after the UID lookup found the event and before the merge (iMIP
//!   spec question 3), keyed by the draining account
//!   (`groupware::calendar::drain`).
//! - `DRAIN_LEASE_PAUSE`: in the drain's import, holding the lease, after
//!   the second lookup and immediately before the commit, keyed by the
//!   draining account.
//! - `DRAIN_FAIL_ONCE`: the account's next drain commit fails with an
//!   internal error (a transient item error, spec 6.5).
//! - `PRIVATE_KEY_FAIL_ONCE`: the account's next private-key unwrap records
//!   a failure, as a corrupt wrap would (`common::auth::vault`).
//! - `DRAIN_ENUMERATE_FAIL_ONCE`: the account's next drain pass fails with an
//!   internal error while enumerating, before any item is read.
//! - `DRAIN_FAIL_ITEM`: every drain commit of the named (account, document
//!   id) fails with an internal error until the slot is cleared (not
//!   one-shot).
//! - `DRAIN_READ_FAIL_ITEM`: the drain's re-read of the named (account,
//!   document id) fails with an internal error until the slot is cleared
//!   (not one-shot).
//! - The drain skip: while an account is listed (or `DRAIN_SKIP_ALL` is),
//!   its drain does not run; the za suite lists every account after setup
//!   and the drain modules clear it for their duration.
//! - The drain retry override: stands in for `DRAIN_RETRY_SECS`.
//! - `PIN_DECIDE_PAUSE`: in the fan-out after its phase 1 reads (the
//!   recipients' served keys and the sender's pin record), before the
//!   phase 2 decision and write, keyed by the sender
//!   (`groupware::calendar::fanout`, key pinning spec 5.2).
//! - `RETIRE_PAUSE`: in the fan-out after phase 3's items and before the
//!   phase 4 retirement, keyed by the sender; `contacts/pin`'s inner
//!   fan-out reaches it too.
//! - `PIN_WRITE_FAIL_ONCE`: the account's next pin-record write by a
//!   fan-out's phase 2 (as the sender) or by `contacts/pin`'s step 5
//!   retirement (through `common::za::take_pin_write_fail`) fails once with
//!   an internal error, whichever takes it first; set while `contacts/pin`
//!   is parked at `REDELIVER_CLEANUP_PAUSE`, it reaches step 5.
//! - `REDELIVER_CLEANUP_PAUSE`: in `contacts/pin` after its last event
//!   commit, before the step 5 retirement, keyed by the account
//!   (`http::api::contacts`, key pinning spec 6.4).
//! - `INGEST_PAUSE`: in `email_ingest` right after the account read (the
//!   classification), keyed by the account (`email::message::ingest`, mail
//!   spec 6.1's provisioning fence).
//! - `COPY_PAUSE`: in `copy_message` right after the destination account
//!   read, keyed by the destination (`email::message::copy`).
//! - `SETUP_TOKEN_ACCOUNT_PAUSE`: after setup-token reads the Account and
//!   checks eligibility, before it reads the pending vault.
//! - `SETUP_TOKEN_WITHDRAW_PAUSE`: after a withdrawal attempt reads the
//!   markerless Account, before its conditional delete.
//! - `SETUP_TOKEN_PAUSE`: in `setup-token` after its first emptiness check
//!   and immediately before the pending record's write, keyed by the
//!   account (`http::api::vault`, mail spec 6.1's recheck).
//! - `SETUP_TOKEN_MARKER_PAUSE`: after the post-pending emptiness check and
//!   before the revision-checked Account marker write, keyed by the account.
//! - `PASSKEY_REGISTRATION_PAUSE`: after an ordinary registration has been
//!   validated and before its revision-checked Account write.
//! - `MASKED_REGISTRY_COMMIT_PAUSE`: immediately before a masked registry
//!   mutation's fenced write, keyed by the target owner.
//! - `WORKING_HOURS_COMMIT_PAUSE`: immediately before the fenced registry
//!   commit of an account's working hours (`CalendarSettings`), shared by the
//!   DAV `calendar-availability` PROPPATCH and `x:CalendarSettings/set`, keyed
//!   by the owner (`groupware::calendar::working_hours::za`).
//! - `PASSKEY_LOGIN_PAUSE`: in OAuth passkey sign-in after the passkey was
//!   authenticated and before the login handler's own protected-account
//!   check, keyed by the account (`http::auth::oauth::auth`).
//! - `FORCE_SQL_STORE`: `setup-token` answers as on PostgreSQL or MySQL
//!   (mail spec 6.1).
//! - `INDEX_WRITE_PAUSE`: in the index worker after a pass's documents are
//!   built and immediately before the search store's write, keyed by the
//!   partition's account, for a pass that holds a document to write (mail
//!   ruling R54). At 0.16 its call site was `services::task_manager::index`;
//!   at 1.0 it is `services::index_queue::index::process_items`, before
//!   `Sink::flush`. The pass's queue entries stay stored while it is held.
//! - `TRAIN_PAUSE`: in `add_account_spam_sample` after the message's
//!   metadata read and before the sample is added to the batch, keyed by
//!   the sample's account (`email::message::ingest`, mail ruling R55).
//! - `INDEX_CHUNK_PAUSE`: in `Store::index_account_documents` after an
//!   index pass's first commit chunk and before its second, keyed by the
//!   pass's account (`store::search::index`); defined in `store::za_test`
//!   and re-exported here. 0.16's `INDEX_GUARD_FAIL_ONCE` is retired with
//!   R62's per-chunk guard and R63's confirmation read (Task 6, ruling 19).
//! - `FORCE_COMMIT_SPLIT` (ruling 18): while it names an account, every
//!   `BatchBuilder::commit_point()` of a batch whose current account is that
//!   account, or of a batch with no current account, adds a commit point.
//!   The second kind also covers batches that are not the test's: other
//!   accounts' search-index passes, the index queue's bookkeeping batch and
//!   registry-mapping batches split too while it is set. Defined in
//!   `store::za_test`; set it through `ForceCommitSplit`, whose drop clears
//!   it, so a test that panics while it is set does not leave every later
//!   batch splitting.
//! - `COMMIT_BYTES_OVERRIDE` (PR #90 review): the byte count a named
//!   account's key calendar delete is refused above, in place of the store's
//!   5,000,000. Defined in `store::za_test`; set it through
//!   `CommitBytesOverride`, whose drop clears it.
//! - `SECOND_CHUNK_FAIL_ONCE` (iMIP spec 8.2): `Store::write_batch` fails a
//!   batch whose current account is the named account before its second
//!   commit chunk, after the first is written; one-shot. Defined in
//!   `store::za_test`; its setter is re-exported here.
//! - `SECOND_CHUNK_PAUSE` (the 1.2.3 upgrade, Task 8): `Store::write_batch`
//!   waits before the second commit chunk of a batch whose current account
//!   is the pause's, after the first is written. Defined in `store::za_test`;
//!   its setter is re-exported here.
//! - `KNOWN_EVENT_READS` (the 1.2.3 upgrade, Task 8): a witness of the
//!   UID lookup in `itip_updates_known_event` (`groupware::calendar::itip`),
//!   before its archived-event read, counted per account;
//!   `known_event_reads` answers the count and `clear_known_event_reads`
//!   forgets an account's.
//! - `DELETE_COMMIT_PAUSE` also holds an ordinary account's `EventWriter`
//!   delete before its commit (the 1.2.3 upgrade, Task 8).
//! - `PROPFIND_ADMITTED_PAUSE` (upgrade ruling 142): in a foreign key
//!   account's calendar PROPFIND, after `foreign_calendar_contexts` admitted
//!   the calendars and before any item is read, keyed by the requesting
//!   principal (`dav::common::propfind::za`).

use super::search::ZaSearchConfig;
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
pub use store::za_test::{
    FORCE_COMMIT_SPLIT, Pause, set_index_chunk_pause, set_second_chunk_fail_once,
    set_second_chunk_pause,
};
use types::blob_hash::BlobHash;

/// Sets `FORCE_COMMIT_SPLIT` to `account_id` for the guard's lifetime; the
/// drop clears it, also when the test panics.
#[must_use = "dropping the guard clears FORCE_COMMIT_SPLIT"]
pub struct ForceCommitSplit(());

impl ForceCommitSplit {
    pub fn new(account_id: u32) -> Self {
        store::za_test::set_force_commit_split(Some(account_id));
        ForceCommitSplit(())
    }
}

impl Drop for ForceCommitSplit {
    fn drop(&mut self) {
        store::za_test::set_force_commit_split(None);
    }
}

/// Sets `COMMIT_BYTES_OVERRIDE` (`store::za_test`) to `bytes` for
/// `account_id`'s batches for the guard's lifetime; the drop clears it.
#[must_use = "dropping the guard clears COMMIT_BYTES_OVERRIDE"]
pub struct CommitBytesOverride(());

impl CommitBytesOverride {
    pub fn new(account_id: u32, bytes: usize) -> Self {
        store::za_test::set_commit_bytes_override(Some((account_id, bytes)));
        CommitBytesOverride(())
    }
}

impl Drop for CommitBytesOverride {
    fn drop(&mut self) {
        store::za_test::set_commit_bytes_override(None);
    }
}

pub static FAN_OUT_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);

pub static PUT_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);

pub static COMMIT_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
pub static UPDATE_COMMIT_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
pub static DELETE_COMMIT_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
pub static TOKEN_HANDOFF_WRITE_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
pub static TOKEN_EXCHANGE_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
pub static TOKEN_REFRESH_READ_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
pub static TOKEN_REFRESH_WRITE_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
pub static TOKEN_FORGET_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
pub static TOKEN_VERSION_CHECK_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
pub static VERIFIED_READ_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
pub static STREAM_SUBSCRIBE_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
pub static STREAM_DISPATCH_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
pub static STREAM_FLUSH_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
pub static STREAM_EMIT_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
pub static RENEWAL_CHECK_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
pub static CALENDAR_DELETE_FENCE_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
pub static CALENDAR_DELETE_BUILT_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);

/// The account whose key calendar delete takes the unfenced form.
pub static UNFENCED_CALENDAR_DELETE: Mutex<Option<u32>> = Mutex::new(None);

/// Sets `UNFENCED_CALENDAR_DELETE` to `account_id` for the guard's lifetime;
/// the drop clears it, also when the test panics.
#[must_use = "dropping the guard clears UNFENCED_CALENDAR_DELETE"]
pub struct UnfencedCalendarDelete(());

impl UnfencedCalendarDelete {
    pub fn new(account_id: u32) -> Self {
        *UNFENCED_CALENDAR_DELETE
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(account_id);
        UnfencedCalendarDelete(())
    }
}

impl Drop for UnfencedCalendarDelete {
    fn drop(&mut self) {
        *UNFENCED_CALENDAR_DELETE
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// Whether `account_id`'s key calendar delete takes the unfenced form.
pub fn calendar_delete_unfenced(account_id: u32) -> bool {
    *UNFENCED_CALENDAR_DELETE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        == Some(account_id)
}

/// Global: its `account_id` is ignored.
pub static TASK_CONSUMER_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);

/// The account whose next key-account PUT create fails its commit.
pub static COMMIT_FAIL_ONCE: Mutex<Option<u32>> = Mutex::new(None);

/// The account whose next key-account PUT update fails its first commit.
pub static UPDATE_COMMIT_FAIL_ONCE: Mutex<Option<u32>> = Mutex::new(None);

/// The account whose next key-account DELETE fails its commit.
pub static DELETE_COMMIT_FAIL_ONCE: Mutex<Option<u32>> = Mutex::new(None);

/// The account whose next iMIP submission fails.
pub static IMIP_SUBMIT_FAIL_ONCE: Mutex<Option<u32>> = Mutex::new(None);

/// The account whose next pin-state read fails.
pub static PIN_READ_FAIL_ONCE: Mutex<Option<u32>> = Mutex::new(None);

/// The account one of whose vault record reads fails, and how many of its
/// reads pass before that one.
pub static VAULT_READ_FAIL_ONCE: Mutex<Option<(u32, u32)>> = Mutex::new(None);

/// Arms `VAULT_READ_FAIL_ONCE` for `account_id` for the guard's lifetime: a
/// disarming guard, not a restoring one. One slot serves every account, so
/// arming while another guard's failure is still armed panics (task 5 fix
/// wave 2, F8) rather than silently replacing it; the drop disarms the
/// guard's own failure if no read took it, also when the test panics.
#[must_use = "dropping the guard disarms VAULT_READ_FAIL_ONCE"]
pub struct VaultReadFailOnce(u32);

impl VaultReadFailOnce {
    /// The account's next vault record read fails.
    pub fn new(account_id: u32) -> Self {
        Self::after(account_id, 0)
    }

    /// The account's vault record read after `skip` of its reads passed
    /// fails (task 5 fix wave 2, F1).
    pub fn after(account_id: u32, skip: u32) -> Self {
        let mut slot = VAULT_READ_FAIL_ONCE
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        assert!(
            slot.is_none(),
            "VAULT_READ_FAIL_ONCE is already armed: {:?}",
            *slot
        );
        *slot = Some((account_id, skip));
        VaultReadFailOnce(account_id)
    }

    /// Whether the armed failure is still waiting for a read.
    pub fn is_armed(&self) -> bool {
        VAULT_READ_FAIL_ONCE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some_and(|(account_id, _)| account_id == self.0)
    }
}

impl Drop for VaultReadFailOnce {
    fn drop(&mut self) {
        let mut slot = VAULT_READ_FAIL_ONCE
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if slot.is_some_and(|(account_id, _)| account_id == self.0) {
            *slot = None;
        }
    }
}

/// The account whose next token-record removal fails before reading the record.
pub static TOKEN_FORGET_FAIL_ONCE: Mutex<Option<u32>> = Mutex::new(None);

/// The account whose next token-refresh batch is not written.
pub static TOKEN_REFRESH_WRITE_FAIL_ONCE: Mutex<Option<u32>> = Mutex::new(None);

pub static DRAIN_LOOKUP_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);

pub static DRAIN_LEASE_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);

/// The account whose next drain commit fails.
pub static DRAIN_FAIL_ONCE: Mutex<Option<u32>> = Mutex::new(None);

pub static PRIVATE_KEY_FAIL_ONCE: Mutex<Option<u32>> = Mutex::new(None);

pub static DRAIN_ENUMERATE_FAIL_ONCE: Mutex<Option<u32>> = Mutex::new(None);

pub static DRAIN_FAIL_ITEM: Mutex<Option<(u32, u32)>> = Mutex::new(None);

pub static DRAIN_READ_FAIL_ITEM: Mutex<Option<(u32, u32)>> = Mutex::new(None);

pub static PIN_DECIDE_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);

pub static RETIRE_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);

/// The account whose next fan-out or step 5 pin-record write fails.
pub static PIN_WRITE_FAIL_ONCE: Mutex<Option<u32>> = Mutex::new(None);

pub static REDELIVER_CLEANUP_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);

pub static INGEST_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);

pub static COPY_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);

pub static SETUP_TOKEN_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
static SETUP_TOKEN_ACCOUNT_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
static SETUP_TOKEN_WITHDRAW_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
static SETUP_TOKEN_MARKER_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
static PASSKEY_REGISTRATION_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
static MASKED_REGISTRY_COMMIT_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
static WORKING_HOURS_COMMIT_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
static PASSKEY_LOGIN_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);

pub static INDEX_WRITE_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);

pub static TRAIN_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);

/// Whether `setup-token` treats the data store as PostgreSQL or MySQL.
pub static FORCE_SQL_STORE: AtomicBool = AtomicBool::new(false);

/// Accounts whose drain does not run; `DRAIN_SKIP_ALL` stands for every
/// account.
static DRAIN_SKIP: Mutex<Vec<u32>> = Mutex::new(Vec::new());

pub const DRAIN_SKIP_ALL: u32 = u32::MAX;

/// Seconds before a pass that left an item pending is retried; `-1` unset.
static DRAIN_RETRY_OVERRIDE: AtomicI64 = AtomicI64::new(-1);

/// Seconds a new creation lease lasts; 0 when unset.
static LEASE_SECS_OVERRIDE: AtomicU64 = AtomicU64::new(0);

/// Entries one `contacts/pin` call attempts; 0 when unset.
static REDELIVER_BATCH_OVERRIDE: AtomicUsize = AtomicUsize::new(0);

fn set_slot(slot: &Mutex<Option<Arc<Pause>>>, pause: Option<Arc<Pause>>) {
    *slot.lock().unwrap_or_else(|e| e.into_inner()) = pause;
}

pub fn set_fan_out_pause(pause: Option<Arc<Pause>>) {
    set_slot(&FAN_OUT_PAUSE, pause);
}

pub fn set_put_pause(pause: Option<Arc<Pause>>) {
    set_slot(&PUT_PAUSE, pause);
}

pub fn set_commit_pause(pause: Option<Arc<Pause>>) {
    set_slot(&COMMIT_PAUSE, pause);
}

pub fn set_update_commit_pause(pause: Option<Arc<Pause>>) {
    set_slot(&UPDATE_COMMIT_PAUSE, pause);
}
pub fn set_delete_commit_pause(pause: Option<Arc<Pause>>) {
    set_slot(&DELETE_COMMIT_PAUSE, pause);
}

pub fn set_calendar_delete_fence_pause(pause: Option<Arc<Pause>>) {
    set_slot(&CALENDAR_DELETE_FENCE_PAUSE, pause);
}

pub fn set_calendar_delete_built_pause(pause: Option<Arc<Pause>>) {
    set_slot(&CALENDAR_DELETE_BUILT_PAUSE, pause);
}

pub fn set_token_handoff_write_pause(pause: Option<Arc<Pause>>) {
    set_slot(&TOKEN_HANDOFF_WRITE_PAUSE, pause);
}

pub fn set_token_exchange_pause(pause: Option<Arc<Pause>>) {
    set_slot(&TOKEN_EXCHANGE_PAUSE, pause);
}

pub fn set_token_refresh_read_pause(pause: Option<Arc<Pause>>) {
    set_slot(&TOKEN_REFRESH_READ_PAUSE, pause);
}

pub fn set_token_refresh_write_pause(pause: Option<Arc<Pause>>) {
    set_slot(&TOKEN_REFRESH_WRITE_PAUSE, pause);
}

pub fn set_token_forget_pause(pause: Option<Arc<Pause>>) {
    set_slot(&TOKEN_FORGET_PAUSE, pause);
}

pub fn set_token_version_check_pause(pause: Option<Arc<Pause>>) {
    set_slot(&TOKEN_VERSION_CHECK_PAUSE, pause);
}

pub fn set_verified_read_pause(pause: Option<Arc<Pause>>) {
    set_slot(&VERIFIED_READ_PAUSE, pause);
}

pub fn set_stream_subscribe_pause(pause: Option<Arc<Pause>>) {
    set_slot(&STREAM_SUBSCRIBE_PAUSE, pause);
}

pub fn set_stream_dispatch_pause(pause: Option<Arc<Pause>>) {
    set_slot(&STREAM_DISPATCH_PAUSE, pause);
}

pub fn set_stream_flush_pause(pause: Option<Arc<Pause>>) {
    set_slot(&STREAM_FLUSH_PAUSE, pause);
}

pub fn set_stream_emit_pause(pause: Option<Arc<Pause>>) {
    set_slot(&STREAM_EMIT_PAUSE, pause);
}

pub fn set_renewal_check_pause(pause: Option<Arc<Pause>>) {
    set_slot(&RENEWAL_CHECK_PAUSE, pause);
}

pub fn set_task_consumer_pause(pause: Option<Arc<Pause>>) {
    set_slot(&TASK_CONSUMER_PAUSE, pause);
}

pub fn set_commit_fail_once(account_id: Option<u32>) {
    *COMMIT_FAIL_ONCE.lock().unwrap_or_else(|e| e.into_inner()) = account_id;
}

pub fn set_update_commit_fail_once(account_id: Option<u32>) {
    *UPDATE_COMMIT_FAIL_ONCE
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = account_id;
}

pub fn set_delete_commit_fail_once(account_id: Option<u32>) {
    *DELETE_COMMIT_FAIL_ONCE
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = account_id;
}

pub fn set_imip_submit_fail_once(account_id: Option<u32>) {
    *IMIP_SUBMIT_FAIL_ONCE
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = account_id;
}

pub fn set_pin_read_fail_once(account_id: Option<u32>) {
    *PIN_READ_FAIL_ONCE.lock().unwrap_or_else(|e| e.into_inner()) = account_id;
}

pub fn set_token_forget_fail_once(account_id: Option<u32>) {
    *TOKEN_FORGET_FAIL_ONCE
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = account_id;
}

pub fn set_token_refresh_write_fail_once(account_id: Option<u32>) {
    *TOKEN_REFRESH_WRITE_FAIL_ONCE
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = account_id;
}

pub fn set_lease_secs_override(secs: Option<u64>) {
    LEASE_SECS_OVERRIDE.store(secs.unwrap_or(0), Ordering::SeqCst);
}

pub fn lease_secs_override() -> Option<u64> {
    Some(LEASE_SECS_OVERRIDE.load(Ordering::SeqCst)).filter(|secs| *secs > 0)
}

pub fn set_redeliver_batch_override(entries: Option<usize>) {
    REDELIVER_BATCH_OVERRIDE.store(entries.unwrap_or(0), Ordering::SeqCst);
}

pub fn redeliver_batch_override() -> Option<usize> {
    Some(REDELIVER_BATCH_OVERRIDE.load(Ordering::SeqCst)).filter(|entries| *entries > 0)
}

pub fn set_drain_lookup_pause(pause: Option<Arc<Pause>>) {
    set_slot(&DRAIN_LOOKUP_PAUSE, pause);
}

pub fn set_drain_lease_pause(pause: Option<Arc<Pause>>) {
    set_slot(&DRAIN_LEASE_PAUSE, pause);
}

pub fn set_drain_fail_once(account_id: Option<u32>) {
    *DRAIN_FAIL_ONCE.lock().unwrap_or_else(|e| e.into_inner()) = account_id;
}

pub fn set_private_key_fail(account_id: Option<u32>) {
    *PRIVATE_KEY_FAIL_ONCE
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = account_id;
}

pub fn set_drain_enumerate_fail(account_id: Option<u32>) {
    *DRAIN_ENUMERATE_FAIL_ONCE
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = account_id;
}

pub fn set_drain_fail_item(item: Option<(u32, u32)>) {
    *DRAIN_FAIL_ITEM.lock().unwrap_or_else(|e| e.into_inner()) = item;
}

pub fn set_drain_read_fail_item(item: Option<(u32, u32)>) {
    *DRAIN_READ_FAIL_ITEM
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = item;
}

pub fn set_pin_decide_pause(pause: Option<Arc<Pause>>) {
    set_slot(&PIN_DECIDE_PAUSE, pause);
}

pub fn set_retire_pause(pause: Option<Arc<Pause>>) {
    set_slot(&RETIRE_PAUSE, pause);
}

pub fn set_redeliver_cleanup_pause(pause: Option<Arc<Pause>>) {
    set_slot(&REDELIVER_CLEANUP_PAUSE, pause);
}

pub fn set_ingest_pause(pause: Option<Arc<Pause>>) {
    set_slot(&INGEST_PAUSE, pause);
}

pub fn set_copy_pause(pause: Option<Arc<Pause>>) {
    set_slot(&COPY_PAUSE, pause);
}

pub fn set_setup_token_pause(pause: Option<Arc<Pause>>) {
    set_slot(&SETUP_TOKEN_PAUSE, pause);
}

pub fn set_setup_token_account_pause(pause: Option<Arc<Pause>>) {
    set_slot(&SETUP_TOKEN_ACCOUNT_PAUSE, pause);
}

pub fn set_setup_token_withdraw_pause(pause: Option<Arc<Pause>>) {
    set_slot(&SETUP_TOKEN_WITHDRAW_PAUSE, pause);
}

pub fn set_setup_token_marker_pause(pause: Option<Arc<Pause>>) {
    set_slot(&SETUP_TOKEN_MARKER_PAUSE, pause);
}

pub fn set_passkey_registration_pause(pause: Option<Arc<Pause>>) {
    set_slot(&PASSKEY_REGISTRATION_PAUSE, pause);
}

pub fn set_masked_registry_commit_pause(pause: Option<Arc<Pause>>) {
    set_slot(&MASKED_REGISTRY_COMMIT_PAUSE, pause);
}

pub fn set_working_hours_commit_pause(pause: Option<Arc<Pause>>) {
    set_slot(&WORKING_HOURS_COMMIT_PAUSE, pause);
}

pub fn set_passkey_login_pause(pause: Option<Arc<Pause>>) {
    set_slot(&PASSKEY_LOGIN_PAUSE, pause);
}

pub fn set_index_write_pause(pause: Option<Arc<Pause>>) {
    set_slot(&INDEX_WRITE_PAUSE, pause);
}

pub fn set_train_pause(pause: Option<Arc<Pause>>) {
    set_slot(&TRAIN_PAUSE, pause);
}

pub fn set_force_sql_store(force: bool) {
    FORCE_SQL_STORE.store(force, Ordering::SeqCst);
}

pub fn force_sql_store() -> bool {
    FORCE_SQL_STORE.load(Ordering::SeqCst)
}

pub fn set_pin_write_fail(account_id: Option<u32>) {
    *PIN_WRITE_FAIL_ONCE
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = account_id;
}

pub fn set_drain_skip(account_id: u32) {
    let mut skipped = DRAIN_SKIP.lock().unwrap_or_else(|e| e.into_inner());
    if !skipped.contains(&account_id) {
        skipped.push(account_id);
    }
}

pub fn clear_drain_skip(account_id: u32) {
    DRAIN_SKIP
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|skipped| *skipped != account_id);
}

/// Whether `account_id`'s drain is skipped: listed itself, or everyone is.
pub fn drain_skipped(account_id: u32) -> bool {
    let skipped = DRAIN_SKIP.lock().unwrap_or_else(|e| e.into_inner());
    skipped.contains(&account_id) || skipped.contains(&DRAIN_SKIP_ALL)
}

pub fn set_drain_retry_override(secs: Option<u64>) {
    DRAIN_RETRY_OVERRIDE.store(
        secs.map_or(-1, |secs| i64::try_from(secs).unwrap_or(i64::MAX)),
        Ordering::SeqCst,
    );
}

pub fn drain_retry_override() -> Option<u64> {
    let secs = DRAIN_RETRY_OVERRIDE.load(Ordering::SeqCst);
    (secs >= 0).then_some(secs as u64)
}

fn take_for(slot: &Mutex<Option<Arc<Pause>>>, account_id: u32) -> Option<Arc<Pause>> {
    let mut pause = slot.lock().unwrap_or_else(|e| e.into_inner());
    if pause.as_ref().is_some_and(|p| p.account_id == account_id) {
        pause.take()
    } else {
        None
    }
}

/// Whether `slot` names `account_id`; clears it if so.
fn take_flag(slot: &Mutex<Option<u32>>, account_id: u32) -> bool {
    let mut slot = slot.lock().unwrap_or_else(|e| e.into_inner());
    if *slot == Some(account_id) {
        *slot = None;
        true
    } else {
        false
    }
}

/// The guard is gone before this await: `take_for` returns the pause.
async fn wait(pause: Option<Arc<Pause>>) {
    if let Some(pause) = pause {
        pause.arrived.notify_one();
        pause.release.notified().await;
    }
}

pub async fn fan_out_pause_point(recipient_id: u32) {
    wait(take_for(&FAN_OUT_PAUSE, recipient_id)).await;
}

pub async fn put_pause_point(account_id: u32) {
    wait(take_for(&PUT_PAUSE, account_id)).await;
}

pub async fn commit_pause_point(account_id: u32) {
    wait(take_for(&COMMIT_PAUSE, account_id)).await;
}

pub async fn update_commit_pause_point(account_id: u32) {
    wait(take_for(&UPDATE_COMMIT_PAUSE, account_id)).await;
}
pub async fn delete_commit_pause_point(account_id: u32) {
    wait(take_for(&DELETE_COMMIT_PAUSE, account_id)).await;
}

/// The archived-event reads of `itip_updates_known_event`, per account.
static KNOWN_EVENT_READS: Mutex<Vec<u32>> = Mutex::new(Vec::new());

pub fn known_event_read(account_id: u32) {
    KNOWN_EVENT_READS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(account_id);
}

pub fn known_event_reads(account_id: u32) -> usize {
    KNOWN_EVENT_READS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|read| **read == account_id)
        .count()
}

/// Forgets the account's recorded reads, so a later case counts from zero.
pub fn clear_known_event_reads(account_id: u32) {
    KNOWN_EVENT_READS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|read| *read != account_id);
}

pub async fn calendar_delete_fence_pause_point(account_id: u32) {
    wait(take_for(&CALENDAR_DELETE_FENCE_PAUSE, account_id)).await;
}

pub async fn calendar_delete_built_pause_point(account_id: u32) {
    wait(take_for(&CALENDAR_DELETE_BUILT_PAUSE, account_id)).await;
}

pub async fn token_handoff_write_pause_point(account_id: u32) {
    wait(take_for(&TOKEN_HANDOFF_WRITE_PAUSE, account_id)).await;
}

pub async fn token_exchange_pause_point(account_id: u32) {
    wait(take_for(&TOKEN_EXCHANGE_PAUSE, account_id)).await;
}

pub async fn token_refresh_read_pause_point(account_id: u32) {
    wait(take_for(&TOKEN_REFRESH_READ_PAUSE, account_id)).await;
}

pub async fn token_refresh_write_pause_point(account_id: u32) {
    wait(take_for(&TOKEN_REFRESH_WRITE_PAUSE, account_id)).await;
}

pub async fn token_forget_pause_point(account_id: u32) {
    wait(take_for(&TOKEN_FORGET_PAUSE, account_id)).await;
}

pub async fn token_version_check_pause_point(account_id: u32) {
    wait(take_for(&TOKEN_VERSION_CHECK_PAUSE, account_id)).await;
}

pub async fn verified_read_pause_point(account_id: u32) {
    wait(take_for(&VERIFIED_READ_PAUSE, account_id)).await;
}

pub async fn stream_subscribe_pause_point(account_id: u32) {
    wait(take_for(&STREAM_SUBSCRIBE_PAUSE, account_id)).await;
}

pub async fn stream_dispatch_pause_point(account_id: u32) {
    wait(take_for(&STREAM_DISPATCH_PAUSE, account_id)).await;
}

pub async fn stream_flush_pause_point(account_id: u32) {
    wait(take_for(&STREAM_FLUSH_PAUSE, account_id)).await;
}

pub async fn stream_emit_pause_point(account_id: u32) {
    wait(take_for(&STREAM_EMIT_PAUSE, account_id)).await;
}

pub async fn renewal_check_pause_point(account_id: u32) {
    wait(take_for(&RENEWAL_CHECK_PAUSE, account_id)).await;
}

pub async fn task_consumer_pause_point() {
    let pause = TASK_CONSUMER_PAUSE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    wait(pause).await;
}

pub async fn drain_lookup_pause_point(account_id: u32) {
    wait(take_for(&DRAIN_LOOKUP_PAUSE, account_id)).await;
}

pub async fn drain_lease_pause_point(account_id: u32) {
    wait(take_for(&DRAIN_LEASE_PAUSE, account_id)).await;
}

pub async fn pin_decide_pause_point(sender_id: u32) {
    wait(take_for(&PIN_DECIDE_PAUSE, sender_id)).await;
}

pub async fn retire_pause_point(sender_id: u32) {
    wait(take_for(&RETIRE_PAUSE, sender_id)).await;
}

pub async fn redeliver_cleanup_pause_point(account_id: u32) {
    wait(take_for(&REDELIVER_CLEANUP_PAUSE, account_id)).await;
}

pub async fn ingest_pause_point(account_id: u32) {
    wait(take_for(&INGEST_PAUSE, account_id)).await;
}

pub async fn copy_pause_point(to_account_id: u32) {
    wait(take_for(&COPY_PAUSE, to_account_id)).await;
}

pub async fn setup_token_pause_point(account_id: u32) {
    wait(take_for(&SETUP_TOKEN_PAUSE, account_id)).await;
}

pub async fn setup_token_account_pause_point(account_id: u32) {
    wait(take_for(&SETUP_TOKEN_ACCOUNT_PAUSE, account_id)).await;
}

pub async fn setup_token_withdraw_pause_point(account_id: u32) {
    wait(take_for(&SETUP_TOKEN_WITHDRAW_PAUSE, account_id)).await;
}

pub async fn setup_token_marker_pause_point(account_id: u32) {
    wait(take_for(&SETUP_TOKEN_MARKER_PAUSE, account_id)).await;
}

pub async fn passkey_registration_pause_point(account_id: u32) {
    wait(take_for(&PASSKEY_REGISTRATION_PAUSE, account_id)).await;
}

pub async fn masked_registry_commit_pause_point(owner_id: u32) {
    wait(take_for(&MASKED_REGISTRY_COMMIT_PAUSE, owner_id)).await;
}

pub async fn working_hours_commit_pause_point(owner_id: u32) {
    wait(take_for(&WORKING_HOURS_COMMIT_PAUSE, owner_id)).await;
}

pub async fn passkey_login_pause_point(account_id: u32) {
    wait(take_for(&PASSKEY_LOGIN_PAUSE, account_id)).await;
}

pub async fn index_write_pause_point(account_id: u32) {
    wait(take_for(&INDEX_WRITE_PAUSE, account_id)).await;
}

pub async fn train_pause_point(account_id: u32) {
    wait(take_for(&TRAIN_PAUSE, account_id)).await;
}

/// Whether the account's fan-out or step 5 pin-record write must fail now;
/// clears the flag.
pub fn take_pin_write_fail(account_id: u32) -> bool {
    take_flag(&PIN_WRITE_FAIL_ONCE, account_id)
}

/// Whether the drain commit of `account_id` must fail now; clears the flag.
pub fn take_drain_fail(account_id: u32) -> bool {
    take_flag(&DRAIN_FAIL_ONCE, account_id)
}

/// Whether the commit of `account_id` must fail now; clears the flag.
pub fn take_commit_fail(account_id: u32) -> bool {
    take_flag(&COMMIT_FAIL_ONCE, account_id)
}

/// Whether the PUT update commit of `account_id` must fail now; clears the
/// flag.
pub fn take_update_commit_fail(account_id: u32) -> bool {
    take_flag(&UPDATE_COMMIT_FAIL_ONCE, account_id)
}

/// Whether the DELETE commit of `account_id` must fail now; clears the flag.
pub fn take_delete_commit_fail(account_id: u32) -> bool {
    take_flag(&DELETE_COMMIT_FAIL_ONCE, account_id)
}

/// Whether the iMIP submission of `account_id` must fail now; clears the flag.
pub fn take_imip_submit_fail(account_id: u32) -> bool {
    take_flag(&IMIP_SUBMIT_FAIL_ONCE, account_id)
}

/// Whether the account's pin-state read must fail now; clears the flag.
pub fn take_pin_read_fail(account_id: u32) -> bool {
    take_flag(&PIN_READ_FAIL_ONCE, account_id)
}

/// Whether the account's vault record read must fail now; clears the slot
/// when it does, and counts a read that passes before it.
pub fn take_vault_read_fail(account_id: u32) -> bool {
    let mut slot = VAULT_READ_FAIL_ONCE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    match *slot {
        Some((armed, 0)) if armed == account_id => {
            *slot = None;
            true
        }
        Some((armed, skip)) if armed == account_id => {
            *slot = Some((armed, skip - 1));
            false
        }
        _ => false,
    }
}

/// Whether the next token-record removal for this account must fail.
pub fn take_token_forget_fail(account_id: u32) -> bool {
    take_flag(&TOKEN_FORGET_FAIL_ONCE, account_id)
}

/// Whether the account's token-refresh batch must fail now; clears the flag.
pub fn take_token_refresh_write_fail(account_id: u32) -> bool {
    take_flag(&TOKEN_REFRESH_WRITE_FAIL_ONCE, account_id)
}

/// Whether the account's next private-key unwrap must fail; clears the flag.
pub fn take_private_key_fail(account_id: u32) -> bool {
    take_flag(&PRIVATE_KEY_FAIL_ONCE, account_id)
}

/// Whether the account's next drain enumeration must fail; clears the flag.
pub fn take_drain_enumerate_fail(account_id: u32) -> bool {
    take_flag(&DRAIN_ENUMERATE_FAIL_ONCE, account_id)
}

/// Whether the drain commit of this item must fail; the slot stays set.
pub fn drain_item_fails(account_id: u32, document_id: u32) -> bool {
    *DRAIN_FAIL_ITEM.lock().unwrap_or_else(|e| e.into_inner()) == Some((account_id, document_id))
}

/// Whether the drain's re-read of this item must fail; the slot stays set.
pub fn drain_read_fails(account_id: u32, document_id: u32) -> bool {
    *DRAIN_READ_FAIL_ITEM
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        == Some((account_id, document_id))
}

/// Independent calendar rename and completion hooks, keyed by the owner account.
pub static SHARE_RENAME_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
pub static SHARE_BOUNDARY_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
pub fn set_share_rename_pause(pause: Option<Arc<Pause>>) {
    set_slot(&SHARE_RENAME_PAUSE, pause);
}
pub fn set_share_boundary_pause(pause: Option<Arc<Pause>>) {
    set_slot(&SHARE_BOUNDARY_PAUSE, pause);
}
pub async fn share_rename_pause_point(owner: u32) {
    wait(take_for(&SHARE_RENAME_PAUSE, owner)).await;
}
pub async fn share_boundary_pause_point(owner: u32) {
    wait(take_for(&SHARE_BOUNDARY_PAUSE, owner)).await;
}
pub static MOVE_OVERWRITE_OBSERVATION: Mutex<Vec<(u32, u32, bool)>> = Mutex::new(Vec::new());
pub fn record_move_overwrite_message(owner: u32, event: u32, has_delete_result: bool) {
    let mut values = MOVE_OVERWRITE_OBSERVATION
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    values.retain(|(o, e, _)| (*o, *e) != (owner, event));
    values.push((owner, event, has_delete_result));
}
pub fn take_move_overwrite_message(owner: u32, event: u32) -> Option<bool> {
    let mut values = MOVE_OVERWRITE_OBSERVATION
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let idx = values
        .iter()
        .position(|(o, e, _)| (*o, *e) == (owner, event))?;
    Some(values.swap_remove(idx).2)
}

/// First-grant conversion seams, independent of ordinary DAV write hooks.
pub static SHARE_PRECHECK_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
pub static SHARE_REWRAP_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
pub static SHARE_REWRAP_FAIL_ONCE: Mutex<Option<u32>> = Mutex::new(None);
pub fn set_share_precheck_pause(pause: Option<Arc<Pause>>) {
    set_slot(&SHARE_PRECHECK_PAUSE, pause);
}
pub fn set_share_rewrap_pause(pause: Option<Arc<Pause>>) {
    set_slot(&SHARE_REWRAP_PAUSE, pause);
}
pub fn set_share_rewrap_fail_once(owner: Option<u32>) {
    *SHARE_REWRAP_FAIL_ONCE
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = owner;
}
pub async fn share_precheck_pause_point(owner: u32) {
    wait(take_for(&SHARE_PRECHECK_PAUSE, owner)).await;
}
pub async fn share_rewrap_pause_point(owner: u32) {
    wait(take_for(&SHARE_REWRAP_PAUSE, owner)).await;
}
pub fn take_share_rewrap_fail_once(owner: u32) -> bool {
    take_flag(&SHARE_REWRAP_FAIL_ONCE, owner)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShareAssertFailure {
    pub owner_id: u32,
    pub calendar_id: u32,
    pub remaining: u32,
}
fn take_share_assert(slot: &Mutex<Option<ShareAssertFailure>>, owner: u32, calendar: u32) -> bool {
    let mut slot = slot.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(failure) = slot.as_mut()
        && failure.owner_id == owner
        && failure.calendar_id == calendar
        && failure.remaining > 0
    {
        failure.remaining -= 1;
        true
    } else {
        false
    }
}
pub static SHARE_INIT_ASSERT_FAIL: Mutex<Option<ShareAssertFailure>> = Mutex::new(None);
pub fn set_share_init_assert_fail(failure: Option<ShareAssertFailure>) {
    *SHARE_INIT_ASSERT_FAIL
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = failure;
}
pub fn take_share_init_assert_fail(owner_id: u32, calendar_id: u32) -> bool {
    take_share_assert(&SHARE_INIT_ASSERT_FAIL, owner_id, calendar_id)
}
pub static SHARE_REWRAP_ASSERT_FAIL: Mutex<Option<ShareAssertFailure>> = Mutex::new(None);
pub fn set_share_rewrap_assert_fail(failure: Option<ShareAssertFailure>) {
    *SHARE_REWRAP_ASSERT_FAIL
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = failure;
}
pub fn take_share_rewrap_assert_fail(owner_id: u32, calendar_id: u32) -> bool {
    take_share_assert(&SHARE_REWRAP_ASSERT_FAIL, owner_id, calendar_id)
}
pub static SHARE_REVERT_ASSERT_FAIL: Mutex<Option<ShareAssertFailure>> = Mutex::new(None);
pub fn set_share_revert_assert_fail(failure: Option<ShareAssertFailure>) {
    *SHARE_REVERT_ASSERT_FAIL
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = failure;
}
pub fn take_share_revert_assert_fail(owner_id: u32, calendar_id: u32) -> bool {
    take_share_assert(&SHARE_REVERT_ASSERT_FAIL, owner_id, calendar_id)
}
pub static SHARE_ROLLBACK_ASSERT_FAIL: Mutex<Option<ShareAssertFailure>> = Mutex::new(None);
pub fn set_share_rollback_assert_fail(failure: Option<ShareAssertFailure>) {
    *SHARE_ROLLBACK_ASSERT_FAIL
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = failure;
}
pub fn take_share_rollback_assert_fail(owner_id: u32, calendar_id: u32) -> bool {
    take_share_assert(&SHARE_ROLLBACK_ASSERT_FAIL, owner_id, calendar_id)
}
pub static SHARE_RESTORE_ASSERT_FAIL: Mutex<Option<ShareAssertFailure>> = Mutex::new(None);
pub fn set_share_restore_assert_fail(failure: Option<ShareAssertFailure>) {
    *SHARE_RESTORE_ASSERT_FAIL
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = failure;
}
pub fn take_share_restore_assert_fail(owner_id: u32, calendar_id: u32) -> bool {
    take_share_assert(&SHARE_RESTORE_ASSERT_FAIL, owner_id, calendar_id)
}

/// One authoritative sharing mutation, after all decisions and before commit.
pub static SHARE_COMMIT_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
pub fn set_share_commit_pause(pause: Option<Arc<Pause>>) {
    set_slot(&SHARE_COMMIT_PAUSE, pause);
}
pub async fn share_commit_pause_point(owner: u32) {
    wait(take_for(&SHARE_COMMIT_PAUSE, owner)).await;
}

/// Sharing adapter seams for authenticated mark ordering and terminal-loss classification.
pub static SHARE_PIN_MARK_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
pub static SHARE_CONFLICT_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
pub fn set_share_pin_mark_pause(pause: Option<Arc<Pause>>) {
    set_slot(&SHARE_PIN_MARK_PAUSE, pause);
}
pub fn set_share_conflict_pause(pause: Option<Arc<Pause>>) {
    set_slot(&SHARE_CONFLICT_PAUSE, pause);
}
pub async fn share_pin_mark_pause_point(owner: u32) {
    wait(take_for(&SHARE_PIN_MARK_PAUSE, owner)).await;
}
pub async fn share_conflict_pause_point(owner: u32) {
    wait(take_for(&SHARE_CONFLICT_PAUSE, owner)).await;
}

/// One request-local recipient lookup failure, matched by sender and normalized address.
pub static DELEGATION_LOOKUP_FAIL_ONCE: Mutex<Option<(u32, String)>> = Mutex::new(None);

pub fn set_delegation_lookup_fail_once(value: Option<(u32, String)>) {
    *DELEGATION_LOOKUP_FAIL_ONCE
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = value;
}

pub fn take_delegation_lookup_fail_once(sender_id: u32, address: &str) -> bool {
    let mut slot = DELEGATION_LOOKUP_FAIL_ONCE
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if slot
        .as_ref()
        .is_some_and(|(id, key)| *id == sender_id && key == address)
    {
        slot.take();
        true
    } else {
        false
    }
}

/// Calendar PROPPATCH after its initial archive read, before fresh mutation resolution.
/// One-shot and owner-keyed, so a competing request can commit during that interval.
pub static CALENDAR_PROPPATCH_READ_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
pub fn set_calendar_proppatch_read_pause(pause: Option<Arc<Pause>>) {
    set_slot(&CALENDAR_PROPPATCH_READ_PAUSE, pause);
}
pub async fn calendar_proppatch_read_pause_point(owner: u32) {
    wait(take_for(&CALENDAR_PROPPATCH_READ_PAUSE, owner)).await;
}

/// A key account's `Calendar/set` after its objects committed, before the
/// default-calendar write (external review F3, second round). One-shot and
/// keyed by the account, so a reader or a competing switch can run in that
/// interval.
pub static CALENDAR_DEFAULT_WRITE_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
pub fn set_calendar_default_write_pause(pause: Option<Arc<Pause>>) {
    set_slot(&CALENDAR_DEFAULT_WRITE_PAUSE, pause);
}
pub async fn calendar_default_write_pause_point(account_id: u32) {
    wait(take_for(&CALENDAR_DEFAULT_WRITE_PAUSE, account_id)).await;
}

/// Share listing after enumeration, before fresh archive resolution.
pub static SHARE_LIST_OWN_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
pub static SHARE_LIST_FOREIGN_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
pub fn set_share_list_own_pause(pause: Option<Arc<Pause>>) {
    set_slot(&SHARE_LIST_OWN_PAUSE, pause);
}
pub fn set_share_list_foreign_pause(pause: Option<Arc<Pause>>) {
    set_slot(&SHARE_LIST_FOREIGN_PAUSE, pause);
}
pub async fn share_list_own_pause_point(owner: u32) {
    wait(take_for(&SHARE_LIST_OWN_PAUSE, owner)).await;
}
pub async fn share_list_foreign_pause_point(reader: u32) {
    wait(take_for(&SHARE_LIST_FOREIGN_PAUSE, reader)).await;
}

/// Owner-scoped conversion assertion losses, excluding final grant decision losses.
static SHARE_CONVERSION_LOSSES: Mutex<Vec<u32>> = Mutex::new(Vec::new());
pub fn record_share_conversion_loss(owner: u32) {
    SHARE_CONVERSION_LOSSES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(owner);
}
pub fn take_share_conversion_losses(owner: u32) -> usize {
    let mut losses = SHARE_CONVERSION_LOSSES
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let count = losses.iter().filter(|id| **id == owner).count();
    losses.retain(|id| *id != owner);
    count
}

/// Collection MOVE after final fresh source/target resolution and delete assembly.
pub static CALENDAR_MOVE_DELETE_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
pub fn set_calendar_move_delete_pause(pause: Option<Arc<Pause>>) {
    set_slot(&CALENDAR_MOVE_DELETE_PAUSE, pause);
}
pub async fn calendar_move_delete_pause_point(owner: u32) {
    wait(take_for(&CALENDAR_MOVE_DELETE_PAUSE, owner)).await;
}

/// Admission metrics contain only owner/counts, never paths or archive payloads.
static CALENDAR_MOVE_PLANS: Mutex<Vec<(u32, usize, usize, usize)>> = Mutex::new(Vec::new());
pub fn record_calendar_move_plan(owner: u32, operations: usize, bytes: usize, slices: usize) {
    CALENDAR_MOVE_PLANS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((owner, operations, bytes, slices));
}
pub fn take_calendar_move_plans(owner: u32) -> Vec<(usize, usize, usize)> {
    let mut plans = CALENDAR_MOVE_PLANS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut result = Vec::new();
    plans.retain(|(id, operations, bytes, slices)| {
        if *id == owner {
            result.push((*operations, *bytes, *slices));
            false
        } else {
            true
        }
    });
    result
}

/// Foreign calendar sync after raw log read, before identity sidecar read.
/// Only owner id is retained; paths and content never enter the hook.
pub static CALENDAR_SYNC_LOG_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
pub fn set_calendar_sync_log_pause(pause: Option<Arc<Pause>>) {
    set_slot(&CALENDAR_SYNC_LOG_PAUSE, pause);
}
pub async fn calendar_sync_log_pause_point(owner: u32) {
    wait(take_for(&CALENDAR_SYNC_LOG_PAUSE, owner)).await;
}

/// Calendar retention after both vanished ranges have been removed.
/// Only owner ID enters this test-mode-only publication-order seam.
pub static CALENDAR_HISTORY_PURGE_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
pub fn set_calendar_history_purge_pause(pause: Option<Arc<Pause>>) {
    set_slot(&CALENDAR_HISTORY_PURGE_PAUSE, pause);
}
pub async fn calendar_history_purge_pause_point(owner: u32) {
    wait(take_for(&CALENDAR_HISTORY_PURGE_PAUSE, owner)).await;
}

/// Foreign calendar PROPFIND after `foreign_calendar_contexts`' fresh own-id
/// admission and before any item is read (upgrade ruling 142), keyed by the
/// requesting principal (the grantee), so the owner's own requests pass.
pub static PROPFIND_ADMITTED_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
pub fn set_propfind_admitted_pause(pause: Option<Arc<Pause>>) {
    set_slot(&PROPFIND_ADMITTED_PAUSE, pause);
}
pub async fn propfind_admitted_pause_point(reader: u32) {
    wait(take_for(&PROPFIND_ADMITTED_PAUSE, reader)).await;
}

// Zero-access search hooks. The consuming tasks place the pause points and flags.
pub static SEARCH_COMMIT_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
pub static SEARCH_REQUIRED_LOAD_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
pub static SEARCH_MANIFEST_READ_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
pub static SEARCH_CONTENT_WAIT_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);

pub fn set_search_manifest_read_pause(pause: Option<Arc<Pause>>) {
    set_slot(&SEARCH_MANIFEST_READ_PAUSE, pause);
}
pub async fn search_manifest_read_pause_point(account_id: u32) {
    wait(take_for(&SEARCH_MANIFEST_READ_PAUSE, account_id)).await;
}
pub fn set_search_required_load_pause(pause: Option<Arc<Pause>>) {
    set_slot(&SEARCH_REQUIRED_LOAD_PAUSE, pause);
}
pub async fn search_required_load_pause_point(account_id: u32) {
    wait(take_for(&SEARCH_REQUIRED_LOAD_PAUSE, account_id)).await;
}
pub fn set_search_content_wait_pause(pause: Option<Arc<Pause>>) {
    set_slot(&SEARCH_CONTENT_WAIT_PAUSE, pause);
}
pub async fn search_content_wait_pause_point(account_id: u32) {
    wait(take_for(&SEARCH_CONTENT_WAIT_PAUSE, account_id)).await;
}

struct WaitDeadline {
    account_id: u32,
    expired: tokio::sync::watch::Sender<bool>,
    consumed: tokio::sync::Notify,
    deadlines: Mutex<Vec<tokio::time::Instant>>,
}
static SEARCH_WAIT_DEADLINE: Mutex<Option<Arc<WaitDeadline>>> = Mutex::new(None);

/// Explicit request expiry after an acknowledged wait. This seam selects the
/// same result as timeout_at; it never wraps an owned transaction or changes
/// the entry's retry clock. Tests also cover the real timer branch.
pub struct SearchWaitDeadline(Arc<WaitDeadline>);
impl SearchWaitDeadline {
    pub fn new(account_id: u32) -> Self {
        let mut slot = SEARCH_WAIT_DEADLINE.lock().unwrap();
        assert!(slot.is_none());
        let deadline = Arc::new(WaitDeadline {
            account_id,
            expired: tokio::sync::watch::channel(false).0,
            consumed: tokio::sync::Notify::new(),
            deadlines: Mutex::new(Vec::new()),
        });
        *slot = Some(deadline.clone());
        Self(deadline)
    }
    pub fn expire(&self) {
        self.0.expired.send_replace(true);
    }
    /// Keep the operation parked until its timeout branch has been selected.
    pub async fn wait_expired(&self) {
        tokio::time::timeout(Duration::from_secs(5), self.0.consumed.notified())
            .await
            .expect("the parked search wait did not consume explicit expiry");
    }
    pub fn deadlines(&self) -> Vec<tokio::time::Instant> {
        self.0.deadlines.lock().unwrap().clone()
    }
}
impl Drop for SearchWaitDeadline {
    fn drop(&mut self) {
        SEARCH_WAIT_DEADLINE.lock().unwrap().take();
    }
}
pub async fn search_deadline_wait<T>(
    account_id: u32,
    deadline: Option<tokio::time::Instant>,
    wait: impl std::future::Future<Output = Result<T, ()>>,
) -> Result<T, ()> {
    let control = SEARCH_WAIT_DEADLINE
        .lock()
        .unwrap()
        .as_ref()
        .filter(|control| control.account_id == account_id && deadline.is_some())
        .cloned();
    if let Some(control) = control {
        control.deadlines.lock().unwrap().push(deadline.unwrap());
        let mut expired = control.expired.subscribe();
        tokio::select! {
            result = wait => result,
            _ = expired.wait_for(|expired| *expired) => {
                control.consumed.notify_one();
                Err(())
            },
        }
    } else {
        wait.await
    }
}

pub static SEARCH_RETRY_OBSERVATION_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
pub static SEARCH_SWAP_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
pub static SEARCH_SNAPSHOT_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
pub static SEARCH_VIEW_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
static SEARCH_PAGE_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
pub static SEARCH_SWEEP_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
static SEARCH_RECOVERY_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
pub static SEARCH_PASS_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
pub static SEARCH_DESTROY_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
static SEARCH_POST_UNLINK_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
static SEARCH_REBUILD_CREATE_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
static SEARCH_BLOB_TIMEOUT_ONCE: Mutex<Option<BlobTimeout>> = Mutex::new(None);
pub static SEARCH_HOLD_EXPIRE: Mutex<Option<u32>> = Mutex::new(None);
pub static SEARCH_CACHE_HOLD: Mutex<Option<u32>> = Mutex::new(None);
pub static SEARCH_SWAP_SKIP: Mutex<Option<u32>> = Mutex::new(None);
pub static SEARCH_OPEN_FAIL_ALL: Mutex<Option<u32>> = Mutex::new(None);
pub static SEARCH_BLOB_FAIL_ONCE: Mutex<Option<u32>> = Mutex::new(None);
pub static SEARCH_OPEN_FAIL_ONCE: Mutex<Option<u32>> = Mutex::new(None);
pub static SEARCH_MANIFEST_FAIL_ONCE: Mutex<Option<u32>> = Mutex::new(None);
pub static SEARCH_DESTROY_FAIL_ONCE: Mutex<Option<u32>> = Mutex::new(None);
pub static SEARCH_BLOB_SLOW: Mutex<Option<(u32, u64)>> = Mutex::new(None);
pub static SEARCH_CONFIG_OVERRIDE: Mutex<Option<ZaSearchConfig>> = Mutex::new(None);
static ZA_SEARCH_COUNTERS: std::sync::LazyLock<Mutex<HashMap<u32, (u64, u64, usize)>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

pub fn set_search_commit_pause(pause: Option<Arc<Pause>>) {
    set_slot(&SEARCH_COMMIT_PAUSE, pause);
}

pub async fn search_commit_pause_point(account_id: u32) {
    wait(take_for(&SEARCH_COMMIT_PAUSE, account_id)).await;
}

pub fn set_search_retry_observation_pause(pause: Option<Arc<Pause>>) {
    set_slot(&SEARCH_RETRY_OBSERVATION_PAUSE, pause);
}

pub async fn search_retry_observation_pause_point(account_id: u32) {
    wait(take_for(&SEARCH_RETRY_OBSERVATION_PAUSE, account_id)).await;
}

pub fn set_search_swap_pause(pause: Option<Arc<Pause>>) {
    set_slot(&SEARCH_SWAP_PAUSE, pause);
}

pub async fn search_swap_pause_point(account_id: u32) {
    wait(take_for(&SEARCH_SWAP_PAUSE, account_id)).await;
}

pub fn set_search_snapshot_pause(pause: Option<Arc<Pause>>) {
    set_slot(&SEARCH_SNAPSHOT_PAUSE, pause);
}

pub async fn search_snapshot_pause_point(account_id: u32) {
    wait(take_for(&SEARCH_SNAPSHOT_PAUSE, account_id)).await;
}

pub fn set_search_view_pause(pause: Option<Arc<Pause>>) {
    set_slot(&SEARCH_VIEW_PAUSE, pause);
}

pub async fn search_view_pause_point(account_id: u32) {
    wait(take_for(&SEARCH_VIEW_PAUSE, account_id)).await;
}

pub fn set_search_page_pause(pause: Option<Arc<Pause>>) {
    set_slot(&SEARCH_PAGE_PAUSE, pause);
}

pub(super) async fn search_page_pause_point(account_id: u32) {
    wait(take_for(&SEARCH_PAGE_PAUSE, account_id)).await;
}

pub fn set_search_sweep_pause(pause: Option<Arc<Pause>>) {
    set_slot(&SEARCH_SWEEP_PAUSE, pause);
}

pub async fn search_sweep_pause_point(account_id: u32) {
    wait(take_for(&SEARCH_SWEEP_PAUSE, account_id)).await;
}

/// A single request takes the slot after observing loss, before it attempts
/// recovery. It holds no pass or loader guard while parked.
pub fn set_search_recovery_pause(pause: Option<Arc<Pause>>) {
    set_slot(&SEARCH_RECOVERY_PAUSE, pause);
}

pub async fn search_recovery_pause_point(account_id: u32) {
    wait(take_for(&SEARCH_RECOVERY_PAUSE, account_id)).await;
}

pub fn set_search_pass_pause(pause: Option<Arc<Pause>>) {
    set_slot(&SEARCH_PASS_PAUSE, pause);
}

pub async fn search_pass_pause_point(account_id: u32) {
    wait(take_for(&SEARCH_PASS_PAUSE, account_id)).await;
}

pub fn set_search_destroy_pause(pause: Option<Arc<Pause>>) {
    set_slot(&SEARCH_DESTROY_PAUSE, pause);
}

pub async fn search_destroy_pause_point(account_id: u32) {
    wait(take_for(&SEARCH_DESTROY_PAUSE, account_id)).await;
}

/// Park destruction after it has unlinked its selected inventory.
pub fn set_search_post_unlink_pause(pause: Option<Arc<Pause>>) {
    set_slot(&SEARCH_POST_UNLINK_PAUSE, pause);
}

pub(super) async fn search_post_unlink_pause_point(account_id: u32) {
    wait(take_for(&SEARCH_POST_UNLINK_PAUSE, account_id)).await;
}

/// Park a missing-manifest creator after preparing its batch and before CAS.
pub fn set_search_rebuild_create_pause(pause: Option<Arc<Pause>>) {
    set_slot(&SEARCH_REBUILD_CREATE_PAUSE, pause);
}

pub async fn search_rebuild_create_pause_point(account_id: u32) {
    wait(take_for(&SEARCH_REBUILD_CREATE_PAUSE, account_id)).await;
}

/// Account-scoped attempted work, including failed operations. The fault is
/// one-shot, and RAII clears it even when a regression assertion fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchPassWork {
    Manifest,
    Open,
    Upload,
    Commit,
    Mailboxes,
}

struct PassFault {
    account_id: u32,
    work: SearchPassWork,
    remaining: usize,
    consumed: bool,
    error: Option<trc::Error>,
}
static SEARCH_PASS_FAULT: Mutex<Option<PassFault>> = Mutex::new(None);
static SEARCH_PASS_COUNTS: std::sync::LazyLock<Mutex<HashMap<u32, [u64; 5]>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

pub struct SearchPassFaultOnce(());
impl SearchPassFaultOnce {
    pub fn new(account_id: u32, work: SearchPassWork, occurrence: usize) -> Self {
        Self::with_error(
            account_id,
            work,
            occurrence,
            trc::StoreEvent::UnexpectedError.into_err(),
        )
    }

    pub fn with_error(
        account_id: u32,
        work: SearchPassWork,
        occurrence: usize,
        error: trc::Error,
    ) -> Self {
        let mut slot = SEARCH_PASS_FAULT.lock().unwrap();
        assert!(slot.is_none() && occurrence > 0);
        *slot = Some(PassFault {
            account_id,
            work,
            remaining: occurrence,
            consumed: false,
            error: Some(error),
        });
        Self(())
    }
    pub fn was_consumed(&self) -> bool {
        SEARCH_PASS_FAULT
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|fault| fault.consumed)
    }
}
impl Drop for SearchPassFaultOnce {
    fn drop(&mut self) {
        *SEARCH_PASS_FAULT.lock().unwrap() = None;
    }
}
pub fn take_search_pass_fault(account_id: u32, work: SearchPassWork) -> bool {
    let mut slot = SEARCH_PASS_FAULT.lock().unwrap();
    if let Some(fault) = slot.as_mut()
        && fault.account_id == account_id
        && fault.work == work
        && !fault.consumed
    {
        fault.remaining -= 1;
        if fault.remaining == 0 {
            fault.consumed = true;
            return true;
        }
    }
    false
}
pub fn take_search_pass_error(account_id: u32, work: SearchPassWork) -> Option<trc::Error> {
    if take_search_pass_fault(account_id, work) {
        SEARCH_PASS_FAULT
            .lock()
            .unwrap()
            .as_mut()
            .and_then(|fault| fault.error.take())
    } else {
        None
    }
}

pub fn count_search_pass_work(account_id: u32, work: SearchPassWork) {
    if let Some(counts) = SEARCH_PASS_COUNTS.lock().unwrap().get_mut(&account_id) {
        counts[work as usize] += 1;
    }
}
pub struct SearchPassCounter(u32);
impl SearchPassCounter {
    pub fn start(account_id: u32) -> Self {
        assert!(
            SEARCH_PASS_COUNTS
                .lock()
                .unwrap()
                .insert(account_id, [0; 5])
                .is_none()
        );
        Self(account_id)
    }
    pub fn counts(&self) -> [u64; 5] {
        SEARCH_PASS_COUNTS.lock().unwrap()[&self.0]
    }
}
impl Drop for SearchPassCounter {
    fn drop(&mut self) {
        SEARCH_PASS_COUNTS.lock().unwrap().remove(&self.0);
    }
}

struct BlobTimeout {
    account_id: u32,
    hash: BlobHash,
    consumed: bool,
}

/// Replace one matching index-blob fetch result with an S3 request timeout.
#[must_use = "dropping the guard disarms the timeout"]
pub struct SearchBlobTimeoutOnce(());

impl SearchBlobTimeoutOnce {
    pub fn new(account_id: u32, hash: BlobHash) -> Self {
        let mut slot = SEARCH_BLOB_TIMEOUT_ONCE
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        assert!(slot.is_none(), "an index-blob timeout is already armed");
        *slot = Some(BlobTimeout {
            account_id,
            hash,
            consumed: false,
        });
        Self(())
    }

    pub fn was_consumed(&self) -> bool {
        SEARCH_BLOB_TIMEOUT_ONCE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|timeout| timeout.consumed)
    }
}

impl Drop for SearchBlobTimeoutOnce {
    fn drop(&mut self) {
        *SEARCH_BLOB_TIMEOUT_ONCE
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }
}

pub(super) fn take_search_blob_timeout(account_id: u32, hash: &BlobHash) -> bool {
    let mut slot = SEARCH_BLOB_TIMEOUT_ONCE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(timeout) = slot.as_mut()
        && timeout.account_id == account_id
        && &timeout.hash == hash
        && !timeout.consumed
    {
        timeout.consumed = true;
        return true;
    }
    false
}

pub fn set_search_hold_expire(account_id: Option<u32>) {
    *SEARCH_HOLD_EXPIRE.lock().unwrap_or_else(|e| e.into_inner()) = account_id;
}

pub fn search_hold_expire(account_id: u32) -> bool {
    *SEARCH_HOLD_EXPIRE.lock().unwrap_or_else(|e| e.into_inner()) == Some(account_id)
}

pub fn set_search_cache_hold(account_id: Option<u32>) {
    *SEARCH_CACHE_HOLD.lock().unwrap_or_else(|e| e.into_inner()) = account_id;
}

pub fn search_cache_hold(account_id: u32) -> bool {
    *SEARCH_CACHE_HOLD.lock().unwrap_or_else(|e| e.into_inner()) == Some(account_id)
}

pub fn set_search_swap_skip(account_id: Option<u32>) {
    *SEARCH_SWAP_SKIP.lock().unwrap_or_else(|e| e.into_inner()) = account_id;
}

pub fn search_swap_skip(account_id: u32) -> bool {
    *SEARCH_SWAP_SKIP.lock().unwrap_or_else(|e| e.into_inner()) == Some(account_id)
}

pub fn set_search_open_fail_all(account_id: Option<u32>) {
    *SEARCH_OPEN_FAIL_ALL
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = account_id;
}

pub fn search_open_fail_all(account_id: u32) -> bool {
    *SEARCH_OPEN_FAIL_ALL
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        == Some(account_id)
}

pub fn set_search_blob_fail_once(account_id: Option<u32>) {
    *SEARCH_BLOB_FAIL_ONCE
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = account_id;
}

pub fn take_search_blob_fail(account_id: u32) -> bool {
    take_flag(&SEARCH_BLOB_FAIL_ONCE, account_id)
}

pub fn set_search_open_fail_once(account_id: Option<u32>) {
    *SEARCH_OPEN_FAIL_ONCE
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = account_id;
}

pub fn take_search_open_fail(account_id: u32) -> bool {
    take_flag(&SEARCH_OPEN_FAIL_ONCE, account_id)
}

pub fn set_search_manifest_fail_once(account_id: Option<u32>) {
    *SEARCH_MANIFEST_FAIL_ONCE
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = account_id;
}

pub fn take_search_manifest_fail(account_id: u32) -> bool {
    take_flag(&SEARCH_MANIFEST_FAIL_ONCE, account_id)
}

pub fn set_search_destroy_fail_once(account_id: Option<u32>) {
    *SEARCH_DESTROY_FAIL_ONCE
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = account_id;
}

pub fn take_search_destroy_fail(account_id: u32) -> bool {
    take_flag(&SEARCH_DESTROY_FAIL_ONCE, account_id)
}

pub fn set_search_blob_slow(delay: Option<(u32, u64)>) {
    *SEARCH_BLOB_SLOW.lock().unwrap_or_else(|e| e.into_inner()) = delay;
}

pub fn search_blob_slow(account_id: u32) -> Option<Duration> {
    SEARCH_BLOB_SLOW
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .filter(|(id, _)| *id == account_id)
        .map(|(_, millis)| Duration::from_millis(millis))
}

pub fn set_search_config_override(config: Option<ZaSearchConfig>) {
    *SEARCH_CONFIG_OVERRIDE
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = config;
}

pub(super) fn search_config_override() -> Option<ZaSearchConfig> {
    SEARCH_CONFIG_OVERRIDE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

pub fn count_za_search_blob_read(account_id: u32) {
    ZA_SEARCH_COUNTERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(account_id)
        .or_default()
        .0 += 1;
}

pub fn count_za_search_message_open(account_id: u32) {
    ZA_SEARCH_COUNTERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(account_id)
        .or_default()
        .1 += 1;
}

pub fn note_za_search_item_aliases(account_id: u32, n: usize) {
    let mut counters = ZA_SEARCH_COUNTERS.lock().unwrap_or_else(|e| e.into_inner());
    let max_aliases = &mut counters.entry(account_id).or_default().2;
    *max_aliases = (*max_aliases).max(n);
}

pub fn za_search_blob_reads(account_id: u32) -> u64 {
    ZA_SEARCH_COUNTERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&account_id)
        .map_or(0, |counters| counters.0)
}

pub fn za_search_message_opens(account_id: u32) -> u64 {
    ZA_SEARCH_COUNTERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&account_id)
        .map_or(0, |counters| counters.1)
}

pub fn za_search_max_item_aliases(account_id: u32) -> usize {
    ZA_SEARCH_COUNTERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&account_id)
        .map_or(0, |counters| counters.2)
}

pub fn reset_za_search_counters(account_id: u32) {
    ZA_SEARCH_COUNTERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&account_id);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn search_observation_tracks_complete_pending_and_dropped_spans() {
        use std::{
            future::Future,
            panic::AssertUnwindSafe,
            task::{Context, Waker},
        };

        const ACCOUNT: u32 = 29;
        assert!(search_span(ACCOUNT, SearchStage::Method).is_none());
        let unclaimed = SearchRequestObservation::arm(ACCOUNT);
        let stale_call_id = unclaimed.call_id().to_owned();
        assert!(claim_search_observation(ACCOUNT + 1, unclaimed.call_id()).is_none());
        assert!(claim_search_observation(ACCOUNT, "search-cold-wrong").is_none());
        assert!(!unclaimed.claimed());
        unclaimed.disarm();
        assert!(claim_search_observation(ACCOUNT, unclaimed.call_id()).is_none());
        drop(unclaimed);

        assert!(
            std::panic::catch_unwind(|| {
                let _unclaimed = SearchRequestObservation::arm(ACCOUNT);
                panic!("exercise unclaimed observation cleanup");
            })
            .is_err()
        );

        let observation = SearchRequestObservation::arm(ACCOUNT);
        assert!(claim_search_observation(ACCOUNT, &stale_call_id).is_none());
        let claimed = claim_search_observation(ACCOUNT, observation.call_id()).unwrap();
        assert!(observation.claimed());
        assert!(claim_search_observation(ACCOUNT, observation.call_id()).is_none());
        let next = SearchRequestObservation::arm(ACCOUNT);

        with_search_observation(Some(&claimed), async {
            assert!(search_span(ACCOUNT + 1, SearchStage::Method).is_none());
            note_search_count(ACCOUNT, SearchStage::ContentRetry);
            assert_eq!(
                observe_search_wait(ACCOUNT, SearchStage::GetSnapshot, std::future::ready(7),)
                    .await,
                7
            );
            // Explicit completion also works for synchronous spans.
            search_span(ACCOUNT, SearchStage::GetSnapshot)
                .unwrap()
                .finish();
            // Legacy RAII spans retain their count and ended elapsed time. A
            // bare Drop is partial, since it cannot prove operation completion.
            drop(search_span(ACCOUNT, SearchStage::ThreadOpenDecode));
        })
        .await;
        let complete = observation.progress(SearchStage::GetSnapshot);
        assert_eq!(
            (
                complete.started,
                complete.completed,
                complete.partial,
                complete.in_flight
            ),
            (2, 2, 0, 0)
        );
        assert_eq!(observation.count(SearchStage::GetSnapshot), 2);
        let legacy = observation
            .timings()
            .find(|(stage, _, _)| matches!(stage, SearchStage::GetSnapshot))
            .unwrap();
        assert_eq!((legacy.1, legacy.2), (complete.count, complete.elapsed));
        assert_eq!(
            observation.progress(SearchStage::ThreadOpenDecode).partial,
            1
        );
        let event = observation.progress(SearchStage::ContentRetry);
        assert_eq!((event.count, event.started, event.in_flight), (1, 0, 0));

        // This future contains only std::future::pending, so polling its entry
        // does not depend on Tokio cooperative readiness or a select race.
        let mut pending = Box::pin(with_search_observation(
            Some(&claimed),
            observe_search_wait(
                ACCOUNT,
                SearchStage::GetMetadataOpen,
                std::future::pending::<()>(),
            ),
        ));
        let mut context = Context::from_waker(Waker::noop());
        assert!(pending.as_mut().poll(&mut context).is_pending());
        let active = observation.progress(SearchStage::GetMetadataOpen);
        assert_eq!(
            (
                active.count,
                active.started,
                active.completed,
                active.partial,
                active.in_flight
            ),
            (1, 1, 0, 0, 1)
        );
        assert_eq!(active.elapsed, active.in_flight_elapsed);
        // A client-side disarm does not discard a still-running server's data.
        observation.disarm();
        assert_eq!(
            observation.progress(SearchStage::GetMetadataOpen).in_flight,
            1
        );
        drop(pending);
        let cancelled = observation.progress(SearchStage::GetMetadataOpen);
        assert_eq!(
            (cancelled.completed, cancelled.partial, cancelled.in_flight),
            (0, 1, 0)
        );
        assert!(cancelled.elapsed >= active.elapsed);
        assert_eq!(cancelled.in_flight_elapsed, Duration::ZERO);

        let unpolled = with_search_observation(
            Some(&claimed),
            observe_search_wait(
                ACCOUNT,
                SearchStage::GetMetadataBatch,
                std::future::ready(()),
            ),
        );
        drop(unpolled);
        assert_eq!(observation.count(SearchStage::GetMetadataBatch), 0);

        let mut unwinding = Box::pin(with_search_observation(
            Some(&claimed),
            observe_search_wait(ACCOUNT, SearchStage::Method, async {
                panic!("exercise active observation cleanup");
            }),
        ));
        assert!(
            std::panic::catch_unwind(AssertUnwindSafe(|| {
                let _ = unwinding.as_mut().poll(&mut context);
            }))
            .is_err()
        );
        drop(unwinding);
        let unwound = observation.progress(SearchStage::Method);
        assert_eq!(
            (
                unwound.started,
                unwound.completed,
                unwound.partial,
                unwound.in_flight
            ),
            (1, 0, 1, 0)
        );
        assert!(search_span(ACCOUNT, SearchStage::Method).is_none());
        assert_eq!(next.count(SearchStage::Method), 0);
        drop(observation);
        assert!(claim_search_observation(ACCOUNT, next.call_id()).is_some());
    }

    #[test]
    fn search_blob_failure_is_taken_once_by_its_account() {
        set_search_blob_fail_once(Some(5));
        assert!(!take_search_blob_fail(6));
        assert!(take_search_blob_fail(5));
        assert!(!take_search_blob_fail(5));
    }
}

pub static SEARCH_COMPACTION_FORCE_ALLOWANCE: Mutex<Option<u32>> = Mutex::new(None);

pub fn search_compaction_force_allowance(account_id: u32) -> bool {
    *SEARCH_COMPACTION_FORCE_ALLOWANCE
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        == Some(account_id)
}

/// Opt-in numeric accounting for the search compaction benchmark and fixtures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchContentWrite {
    Original(u64),
    StagedMemory(u64),
    RetirementMemory(u64),
    Encoded {
        tier: u8,
        bytes: u64,
    },
    Uploaded {
        tier: u8,
        bytes: u64,
    },
    Linked {
        tier: u8,
        bytes: u64,
    },
    Committed {
        chain_length: u32,
        full_merge: bool,
        thread_compaction: bool,
    },
}

#[derive(Default)]
struct SearchWriteObservers {
    events: Option<(u32, Vec<SearchContentWrite>)>,
    commits: Option<(u32, Arc<AtomicU64>)>,
}

static SEARCH_CONTENT_WRITES: Mutex<SearchWriteObservers> = Mutex::new(SearchWriteObservers {
    events: None,
    commits: None,
});

pub fn set_search_content_writes(account_id: Option<u32>) {
    SEARCH_CONTENT_WRITES.lock().unwrap().events = account_id.map(|id| (id, Vec::new()));
}

pub fn take_search_content_writes(account_id: u32) -> Vec<SearchContentWrite> {
    SEARCH_CONTENT_WRITES
        .lock()
        .unwrap()
        .events
        .as_mut()
        .filter(|(id, _)| *id == account_id)
        .map_or_else(Vec::new, |(_, events)| std::mem::take(events))
}

pub fn note_search_content_write(account_id: u32, event: SearchContentWrite) {
    let mut observers = SEARCH_CONTENT_WRITES.lock().unwrap();
    if let Some((id, commits)) = &observers.commits
        && *id == account_id
        && matches!(event, SearchContentWrite::Committed { .. })
    {
        commits.fetch_add(1, Ordering::Relaxed);
    }
    if let Some((_, events)) = observers
        .events
        .as_mut()
        .filter(|(id, _)| *id == account_id)
    {
        events.push(event);
    }
}

/// Counts all writer commits for this account, including commits outside the
/// measured request tasks. It retains no events and shares the existing hook.
pub struct SearchCommitCounter(Arc<AtomicU64>);

impl SearchCommitCounter {
    pub fn start(account_id: u32) -> Self {
        let mut observers = SEARCH_CONTENT_WRITES.lock().unwrap();
        if observers.commits.is_some() {
            drop(observers);
            panic!("a search commit counter is active");
        }
        let count = Arc::new(AtomicU64::new(0));
        observers.commits = Some((account_id, Arc::clone(&count)));
        Self(count)
    }

    pub fn count(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

impl Drop for SearchCommitCounter {
    fn drop(&mut self) {
        SEARCH_CONTENT_WRITES.lock().unwrap().commits = None;
    }
}

/// Request-local inclusive timings. A parent stage may include other reported
/// stages. Legacy timings retain elapsed time for ended spans; progress also
/// includes active spans and distinguishes explicit completion from partial drops.
#[derive(Clone, Copy, Debug)]
pub enum SearchStage {
    DispatcherPrePass,
    Method,
    MapFlightWait,
    MapIndexWait,
    ResidentIndexWait,
    ContentFlightWait,
    ContentIndexWait,
    PassLockWait,
    VerifiedBlobFetch,
    ThreadOpenDecode,
    ThreadModelBuild,
    ContentOpen,
    ContentDecode,
    Postings,
    TombstonePreparation,
    ExactGenerationInstall,
    EnsureRound,
    ContentRetry,
    ViewRetry,
    ContentAdmission,
    GetSnapshot,
    GetMetadataBatch,
    GetMetadataOpen,
}

impl SearchStage {
    const ALL: [Self; Self::GetMetadataOpen as usize + 1] = [
        Self::DispatcherPrePass,
        Self::Method,
        Self::MapFlightWait,
        Self::MapIndexWait,
        Self::ResidentIndexWait,
        Self::ContentFlightWait,
        Self::ContentIndexWait,
        Self::PassLockWait,
        Self::VerifiedBlobFetch,
        Self::ThreadOpenDecode,
        Self::ThreadModelBuild,
        Self::ContentOpen,
        Self::ContentDecode,
        Self::Postings,
        Self::TombstonePreparation,
        Self::ExactGenerationInstall,
        Self::EnsureRound,
        Self::ContentRetry,
        Self::ViewRetry,
        Self::ContentAdmission,
        Self::GetSnapshot,
        Self::GetMetadataBatch,
        Self::GetMetadataOpen,
    ];
}

#[derive(Default)]
struct StageTotal {
    count: u64,
    started: u64,
    completed: u64,
    partial: u64,
    elapsed: Duration,
    // Sum of active start offsets from the measurement's epoch. This permits
    // constant-space elapsed accounting without retaining an entry per span.
    active_started_nanos: u128,
}

/// A single stage snapshot. Timings are inclusive and must not be summed across
/// nested stages. `partial` means dropped without explicit completion, including
/// legacy bare RAII spans; it does not establish why the span ended.
#[derive(Clone, Copy, Debug)]
pub struct SearchStageProgress {
    /// Legacy count: span starts plus instantaneous count-only events.
    pub count: u64,
    pub started: u64,
    /// Explicit operation returns, including returned errors; not a success count.
    pub completed: u64,
    pub partial: u64,
    pub in_flight: u64,
    /// Ended span time plus the elapsed time of still-active spans at this sample.
    pub elapsed: Duration,
    pub in_flight_elapsed: Duration,
}

#[derive(Debug)]
pub struct SearchAdmission {
    pub reason: &'static str,
    pub remaining: Duration,
}

pub struct SearchRequestMeasurement {
    account_id: u32,
    call_id: String,
    claimed: AtomicBool,
    started: Instant,
    totals: [Mutex<StageTotal>; SearchStage::ALL.len()],
    admission: OnceLock<SearchAdmission>,
}

static SEARCH_REQUEST_SERIAL: AtomicU64 = AtomicU64::new(0);
static PENDING_SEARCH_MEASUREMENT: Mutex<Option<Arc<SearchRequestMeasurement>>> = Mutex::new(None);

tokio::task_local! {
    static SEARCH_MEASUREMENT: Arc<SearchRequestMeasurement>;
}

/// Arm a single method call. The dispatcher can claim it only once and
/// checks both account and call ID. Dropping an unclaimed observation clears it.
pub struct SearchRequestObservation {
    measurement: Arc<SearchRequestMeasurement>,
}

impl SearchRequestObservation {
    pub fn arm(account_id: u32) -> Self {
        let serial = SEARCH_REQUEST_SERIAL.fetch_add(1, Ordering::Relaxed);
        let measurement = Arc::new(SearchRequestMeasurement {
            account_id,
            call_id: format!("search-cold-{serial}"),
            claimed: AtomicBool::new(false),
            started: Instant::now(),
            totals: Default::default(),
            admission: OnceLock::new(),
        });
        let mut pending = PENDING_SEARCH_MEASUREMENT.lock().unwrap();
        if pending.is_some() {
            drop(pending);
            panic!("a search observation is already armed");
        }
        *pending = Some(Arc::clone(&measurement));
        Self { measurement }
    }

    pub fn call_id(&self) -> &str {
        &self.measurement.call_id
    }

    pub fn claimed(&self) -> bool {
        self.measurement.claimed.load(Ordering::Relaxed)
    }

    pub fn count(&self, stage: SearchStage) -> u64 {
        self.measurement.totals[stage as usize]
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .count
    }

    pub fn timings(&self) -> impl Iterator<Item = (SearchStage, u64, Duration)> + '_ {
        SearchStage::ALL.into_iter().map(|stage| {
            let total = self.measurement.totals[stage as usize]
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            (stage, total.count, total.elapsed)
        })
    }

    pub fn progress(&self, stage: SearchStage) -> SearchStageProgress {
        let total = self.measurement.totals[stage as usize]
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        // Sample after locking so a newly started span cannot be newer than now.
        let now = self.measurement.started.elapsed().as_nanos();
        let in_flight = total.started - total.completed - total.partial;
        let active_nanos = now * u128::from(in_flight) - total.active_started_nanos;
        let in_flight_elapsed = Duration::from_nanos(active_nanos.min(u64::MAX as u128) as u64);
        SearchStageProgress {
            count: total.count,
            started: total.started,
            completed: total.completed,
            partial: total.partial,
            in_flight,
            elapsed: total.elapsed + in_flight_elapsed,
            in_flight_elapsed,
        }
    }

    pub fn progress_stages(&self) -> impl Iterator<Item = (SearchStage, SearchStageProgress)> + '_ {
        SearchStage::ALL
            .into_iter()
            .map(|stage| (stage, self.progress(stage)))
    }

    pub fn admission(&self) -> Option<&SearchAdmission> {
        self.measurement.admission.get()
    }
    /// Clear the pending claim after the wire attempt, even when the response
    /// never reached the dispatcher. Keep already observed timings readable.
    pub fn disarm(&self) {
        let mut pending = PENDING_SEARCH_MEASUREMENT.lock().unwrap();
        if pending
            .as_ref()
            .is_some_and(|measurement| Arc::ptr_eq(measurement, &self.measurement))
        {
            *pending = None;
        }
    }
}

impl Drop for SearchRequestObservation {
    fn drop(&mut self) {
        self.disarm();
    }
}

pub fn claim_search_observation(
    account_id: u32,
    call_id: &str,
) -> Option<Arc<SearchRequestMeasurement>> {
    if !call_id.starts_with("search-cold-") {
        return None;
    }
    let mut pending = PENDING_SEARCH_MEASUREMENT.try_lock().ok()?;
    if pending.as_ref().is_some_and(|measurement| {
        measurement.account_id == account_id && measurement.call_id == call_id
    }) {
        let measurement = pending.take().unwrap();
        measurement.claimed.store(true, Ordering::Relaxed);
        Some(measurement)
    } else {
        None
    }
}

pub async fn with_search_observation<F: std::future::Future>(
    observation: Option<&Arc<SearchRequestMeasurement>>,
    future: F,
) -> F::Output {
    match observation {
        Some(observation) => {
            SEARCH_MEASUREMENT
                .scope(Arc::clone(observation), future)
                .await
        }
        None => future.await,
    }
}

fn search_measurement(account_id: u32) -> Option<Arc<SearchRequestMeasurement>> {
    SEARCH_MEASUREMENT
        .try_with(|measurement| {
            (measurement.account_id == account_id).then(|| Arc::clone(measurement))
        })
        .ok()
        .flatten()
}

pub struct SearchSpan {
    measurement: Arc<SearchRequestMeasurement>,
    stage: SearchStage,
    started: Instant,
    complete: bool,
}

impl SearchSpan {
    /// Mark a span whose operation returned (including a returned error). A bare
    /// drop remains partial because cancellation and normal scope exit cannot be
    /// distinguished by Drop alone.
    pub fn finish(mut self) {
        self.complete = true;
    }
}

impl Drop for SearchSpan {
    fn drop(&mut self) {
        let mut total = self.measurement.totals[self.stage as usize]
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        total.elapsed += self.started.elapsed();
        total.active_started_nanos -= self
            .started
            .duration_since(self.measurement.started)
            .as_nanos();
        if self.complete {
            total.completed += 1;
        } else {
            total.partial += 1;
        }
    }
}

pub fn search_span(account_id: u32, stage: SearchStage) -> Option<SearchSpan> {
    let measurement = search_measurement(account_id)?;
    let started = Instant::now();
    {
        let mut total = measurement.totals[stage as usize]
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        total.count += 1;
        total.started += 1;
        total.active_started_nanos += started.duration_since(measurement.started).as_nanos();
    }
    Some(SearchSpan {
        measurement,
        stage,
        started,
        complete: false,
    })
}

pub async fn observe_search_wait<F: std::future::Future>(
    account_id: u32,
    stage: SearchStage,
    future: F,
) -> F::Output {
    let span = search_span(account_id, stage);
    let result = future.await;
    if let Some(span) = span {
        span.finish();
    }
    result
}

pub fn note_search_count(account_id: u32, stage: SearchStage) {
    if let Some(measurement) = search_measurement(account_id) {
        measurement.totals[stage as usize]
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .count += 1;
    }
}

pub fn note_search_admission(
    account_id: u32,
    reason: impl FnOnce() -> &'static str,
    deadline: Instant,
) {
    if let Some(measurement) = search_measurement(account_id) {
        let _ = measurement.admission.set(SearchAdmission {
            reason: reason(),
            remaining: deadline.saturating_duration_since(Instant::now()),
        });
    }
}
