/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! Zero-access fork: the test-mode hooks of the store crate, compiled only
//! under `test_mode`, with the `Pause` shape of `common::za::test_hooks`
//! (which re-exports them). None changes behaviour while unset. A pause is
//! one-shot and keyed by account id: only the first request for that
//! account reaching the point takes it; requests for other accounts pass
//! and leave it set.
//!
//! - `INDEX_CHUNK_PAUSE`: in `Store::index_account_documents`, after an
//!   index pass's first commit chunk is written and before its second,
//!   keyed by the pass's account (`write_index_pass`). A pass reaches a
//!   second chunk when it is large or under `FORCE_COMMIT_SPLIT`. Used to
//!   provision or delete the account mid-pass (Task 6, ruling 18's
//!   per-chunk vault-absence assertion).
//!
//!   0.16's `INDEX_GUARD_FAIL_ONCE` is retired with R62's per-chunk guard
//!   and R63's confirmation read (Task 6, ruling 19): 1.0's index queue runs
//!   an account's index and unindex entries in order on one partition
//!   worker, so the guard has no subject.
//! - `FORCE_COMMIT_SPLIT`: while it names an account, every
//!   `BatchBuilder::commit_point()` adds a commit point, as if the batch were
//!   large, once the chunk holds an operation, in two kinds of batch: one
//!   whose current account is that account, and one with no current
//!   account. The second kind covers a search-index pass:
//!   `AccountIndexer::build_batch` never sets an account, and calls
//!   `commit_point()` after each `Document` key, so under the hook a pass
//!   with two documents commits in at least two chunks. Fixture-sized
//!   batches then reach their later commit chunks, so rules that apply per
//!   chunk can be tested. It stays set until cleared; batches whose current
//!   account is another account are not affected.
//!
//!   It governs `commit_point()` only, and not in a batch under
//!   `BatchBuilder::za_one_transaction` (PR #90 review C4617611521: a key
//!   account's calendar delete). It does not govern
//!   `bulk_commit_point()`, nor the `add_commit_point()` that `build_batch`
//!   calls after every 1000 term merges (`search/term.rs`, by its own
//!   count): an index pass splits between its term merges only when it holds
//!   more than 1000 of them, as a document with more than 1000 distinct terms
//!   does.
//! - `COMMIT_BYTES_OVERRIDE` (PR #90 review): the byte count
//!   `BatchBuilder::za_exceeds_one_chunk` compares a named account's batch
//!   with, in place of `MAX_COMMIT_BYTES`, so a fixture-sized key calendar
//!   delete meets the size refusal. Set it through `CommitBytesOverride`.
//! - `SECOND_CHUNK_FAIL_ONCE` (iMIP spec 5.4, 8.2): `Store::write_batch`
//!   fails a batch before its second commit chunk, after its first chunk is
//!   written, when the batch's current account is the named account; one
//!   shot. Set it beside `FORCE_COMMIT_SPLIT`, so a fixture-sized batch
//!   reaches a second chunk.

use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

pub struct Pause {
    pub account_id: u32,
    pub arrived: Notify,
    pub release: Notify,
}

impl Pause {
    pub fn new(account_id: u32) -> Self {
        Pause {
            account_id,
            arrived: Notify::new(),
            release: Notify::new(),
        }
    }
}

pub static INDEX_CHUNK_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);

pub fn set_index_chunk_pause(pause: Option<Arc<Pause>>) {
    *INDEX_CHUNK_PAUSE.lock().unwrap_or_else(|e| e.into_inner()) = pause;
}

fn take_for(slot: &Mutex<Option<Arc<Pause>>>, account_id: u32) -> Option<Arc<Pause>> {
    let mut pause = slot.lock().unwrap_or_else(|e| e.into_inner());
    if pause.as_ref().is_some_and(|p| p.account_id == account_id) {
        pause.take()
    } else {
        None
    }
}

/// The guard is gone before this await: `take_for` returns the pause.
async fn wait(pause: Option<Arc<Pause>>) {
    if let Some(pause) = pause {
        pause.arrived.notify_one();
        pause.release.notified().await;
    }
}

pub async fn index_chunk_pause_point(account_id: u32) {
    wait(take_for(&INDEX_CHUNK_PAUSE, account_id)).await;
}

/// `Store::write_batch` for an index pass, with `INDEX_CHUNK_PAUSE` between
/// its first and second commit chunk: the same chunks, each written as its
/// own transaction, in the same order.
pub(crate) async fn write_index_pass(
    store: &crate::Store,
    batch: &mut crate::write::BatchBuilder,
    account_id: u32,
) -> trc::Result<()> {
    let mut assigned_ids = crate::write::AssignedIds::default();
    let mut commit_points = batch.commit_points();
    for (chunk, commit_point) in commit_points.iter().enumerate() {
        if chunk == 1 {
            index_chunk_pause_point(account_id).await;
        }
        store
            .write(batch.build_one(commit_point), &mut assigned_ids)
            .await?;
    }
    Ok(())
}

/// The account whose batches, and every batch with no current account, add
/// a commit point at every `commit_point()`.
pub static FORCE_COMMIT_SPLIT: Mutex<Option<u32>> = Mutex::new(None);

pub fn set_force_commit_split(account_id: Option<u32>) {
    *FORCE_COMMIT_SPLIT.lock().unwrap_or_else(|e| e.into_inner()) = account_id;
}

/// Whether `commit_point()` splits a batch whose current account is
/// `account_id`: `FORCE_COMMIT_SPLIT` is set, and it names that account or
/// the batch has none.
pub fn force_commit_split(account_id: Option<u32>) -> bool {
    match *FORCE_COMMIT_SPLIT.lock().unwrap_or_else(|e| e.into_inner()) {
        Some(forced) => account_id.is_none_or(|account_id| account_id == forced),
        None => false,
    }
}

/// PR #90 review: while it names an account, `za_exceeds_one_chunk` compares
/// a batch whose current account is that account with this byte count in
/// place of `MAX_COMMIT_BYTES` (the product constant is unchanged). Set it
/// through `common::za::test_hooks::CommitBytesOverride`.
pub static COMMIT_BYTES_OVERRIDE: Mutex<Option<(u32, usize)>> = Mutex::new(None);

pub fn set_commit_bytes_override(value: Option<(u32, usize)>) {
    *COMMIT_BYTES_OVERRIDE
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = value;
}

/// The overridden byte count of a batch whose current account is `account_id`.
pub fn commit_bytes_override(account_id: Option<u32>) -> Option<usize> {
    match *COMMIT_BYTES_OVERRIDE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
    {
        Some((named, bytes)) if account_id == Some(named) => Some(bytes),
        _ => None,
    }
}

/// The 1.2.3 upgrade (Task 8): `Store::write_batch` waits here before the
/// second commit chunk of a batch whose current account is the pause's, so a
/// test can make the vault record authoritative between two chunks.
pub static SECOND_CHUNK_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);

pub fn set_second_chunk_pause(pause: Option<Arc<Pause>>) {
    *SECOND_CHUNK_PAUSE.lock().unwrap_or_else(|e| e.into_inner()) = pause;
}

pub async fn second_chunk_pause_point(account_id: Option<u32>) {
    if let Some(account_id) = account_id {
        wait(take_for(&SECOND_CHUNK_PAUSE, account_id)).await;
    }
}

/// The account whose next batch fails before its second commit chunk.
pub static SECOND_CHUNK_FAIL_ONCE: Mutex<Option<u32>> = Mutex::new(None);

pub fn set_second_chunk_fail_once(account_id: Option<u32>) {
    *SECOND_CHUNK_FAIL_ONCE
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = account_id;
}

/// Whether the batch whose current account is `account_id` must fail before
/// its second commit chunk: only an exact match of the named account; clears
/// the slot when it answers `true`.
pub fn take_second_chunk_fail(account_id: Option<u32>) -> bool {
    let mut slot = SECOND_CHUNK_FAIL_ONCE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if account_id.is_some() && *slot == account_id {
        *slot = None;
        true
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        search::{EmailSearchField, IndexDocument, index::account_batch},
        write::{BatchBuilder, SearchIndex, ValueClass},
    };
    use nlp::language::Language;
    use types::collection::Collection;

    /// The hooks are process-wide, and the test harness runs tests on
    /// parallel threads: every test that sets `FORCE_COMMIT_SPLIT`, or whose
    /// batch it would split (a pass with no current account), holds this.
    static PROCESS_HOOKS: Mutex<()> = Mutex::new(());

    fn hold_process_hooks() -> std::sync::MutexGuard<'static, ()> {
        PROCESS_HOOKS.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn batch_of(account_id: u32) -> BatchBuilder {
        let mut batch = BatchBuilder::new();
        batch
            .with_account_id(account_id)
            .with_collection(Collection::Email);
        for document_id in 0..3 {
            batch
                .with_document(document_id)
                .set(ValueClass::Property(1), vec![1u8])
                .commit_point();
        }
        // A commit point on a chunk that holds no operation adds nothing.
        batch.commit_point();
        batch
    }

    /// A search-index pass of two documents, built as the internal search
    /// store builds one: `account_batch` returns `AccountIndexer::build_batch`'s
    /// batch, which has no current account.
    fn index_pass_of(account_id: u32) -> BatchBuilder {
        let documents = [1u32, 2]
            .into_iter()
            .map(|document_id| {
                let mut document = IndexDocument::new(SearchIndex::Email)
                    .with_account_id(account_id)
                    .with_document_id(document_id);
                document.index_text(
                    EmailSearchField::Subject,
                    "quarterly planning notes",
                    Language::English,
                );
                (document_id, document)
            })
            .collect();
        account_batch(SearchIndex::Email, account_id, documents, &[], &[], false).unwrap()
    }

    // One test, as the hook is a process-wide setting.
    #[test]
    fn force_commit_split_splits_the_named_account_and_index_passes() {
        // Account ids no other test of this crate uses.
        const SPLIT: u32 = 0x5a5a_0001;
        const OTHER: u32 = 0x5a5a_0002;
        let _hooks = hold_process_hooks();

        assert_eq!(batch_of(SPLIT).commit_point_count(), 0);
        assert_eq!(index_pass_of(SPLIT).commit_point_count(), 0);

        set_force_commit_split(Some(SPLIT));
        let split = batch_of(SPLIT).commit_point_count();
        let other = batch_of(OTHER).commit_point_count();
        let index_pass = index_pass_of(SPLIT).commit_point_count();
        set_force_commit_split(None);

        assert_eq!(split, 3);
        assert_eq!(other, 0);
        // One commit point after each document's `Document` key.
        assert_eq!(index_pass, 2);
        assert_eq!(batch_of(SPLIT).commit_point_count(), 0);
        assert_eq!(index_pass_of(SPLIT).commit_point_count(), 0);
    }

    /// Ruling 18 at runtime: a vault record written between a fenced pass's
    /// first and second commit chunk stops every later chunk. The pass's
    /// `Document` keys come last (`build_batch`), so none is written.
    #[tokio::test]
    async fn a_vault_written_mid_pass_stops_the_later_chunks() {
        use crate::{Store, backend::ephemeral::EphemeralStore};
        use types::field::PrincipalField;

        // An account id no other test of this crate uses.
        const MID_PASS: u32 = 0x5a5a_0201;
        let _hooks = hold_process_hooks();
        let vault: ValueClass = PrincipalField::ZeroAccessVault.into();
        let text = (0..2500)
            .map(|n| format!("term{n:05}"))
            .collect::<Vec<_>>()
            .join(" ");
        let mut document = IndexDocument::new(SearchIndex::Email)
            .with_account_id(MID_PASS)
            .with_document_id(1);
        document.index_text(EmailSearchField::Body, &text, Language::English);
        let document =
            document.with_assert_absent(MID_PASS, Collection::Principal, 0, vault.clone());

        let store: Store = EphemeralStore::open();
        let pause = Arc::new(Pause::new(MID_PASS));
        set_index_chunk_pause(Some(pause.clone()));
        let arrived = pause.arrived.notified();
        let writer = {
            let store = store.clone();
            tokio::spawn(async move {
                store
                    .index_account_documents(MID_PASS, SearchIndex::Email, vec![document], vec![])
                    .await
            })
        };
        arrived.await;

        // Chunk 0 is written: some terms, no `Document` key.
        assert!(
            store
                .has_account_search_terms(SearchIndex::Email, MID_PASS)
                .await
                .unwrap()
        );
        let mut batch = BatchBuilder::new();
        batch
            .with_account_id(MID_PASS)
            .with_collection(Collection::Principal)
            .with_document(0)
            .set(vault, vec![1u8]);
        store.write_batch(&mut batch).await.unwrap();
        pause.release.notify_one();

        let err = writer.await.unwrap().unwrap_err();
        assert!(err.is_assertion_failure());
        let document = crate::ValueKey::from(ValueClass::SearchIndex(
            crate::write::SearchIndexClass::Document {
                index: SearchIndex::Email,
                account_id: MID_PASS,
                document_id: 1,
            },
        ));
        assert!(
            store
                .get_value::<crate::write::serialize::RawValue>(document)
                .await
                .unwrap()
                .is_none()
        );
    }

    /// The documents of `batch_of(account_id)` whose property is stored.
    async fn written_documents(store: &crate::Store, account_id: u32) -> Vec<u32> {
        let mut written = Vec::new();
        for document_id in 0..3 {
            if store
                .get_value::<crate::write::serialize::RawValue>(crate::ValueKey::property(
                    account_id,
                    Collection::Email,
                    document_id,
                    1u8,
                ))
                .await
                .unwrap()
                .is_some()
            {
                written.push(document_id);
            }
        }
        written
    }

    /// Spec 8.2: a forced-split batch whose second chunk fails keeps its first
    /// chunk, returns the error, and the hook is spent; another account's batch is untouched.
    #[tokio::test]
    async fn the_second_chunk_fails_once_for_its_account() {
        use crate::{Store, backend::ephemeral::EphemeralStore};

        const FAILS: u32 = 0x5a5a_0301;
        const OTHER: u32 = 0x5a5a_0302;
        let _hooks = hold_process_hooks();
        let store: Store = EphemeralStore::open();
        set_force_commit_split(Some(FAILS));
        set_second_chunk_fail_once(Some(FAILS));
        assert!(store.write_batch(&mut batch_of(FAILS)).await.is_err());
        set_force_commit_split(None);
        assert_eq!(
            written_documents(&store, FAILS).await,
            [0],
            "the first chunk stands"
        );
        assert!(!take_second_chunk_fail(Some(FAILS)), "one-shot");
        set_second_chunk_fail_once(Some(FAILS));
        assert!(store.write_batch(&mut batch_of(OTHER)).await.is_ok());
        set_second_chunk_fail_once(None);
    }

    /// PR #90 review C4617611521: a batch under `za_one_transaction` gets no
    /// commit point from `commit_point()`, whether forced (`FORCE_COMMIT_SPLIT`),
    /// past `MAX_COMMIT_OPS` or past `MAX_COMMIT_BYTES`, and the builder's own
    /// count of the whole batch tells when it exceeds one chunk.
    #[test]
    fn one_transaction_batch_never_splits() {
        // Account ids no other test of this crate uses.
        const ONE: u32 = 0x5a5a_0401;
        let _hooks = hold_process_hooks();

        set_force_commit_split(Some(ONE));
        let split = batch_of(ONE).commit_point_count();
        let mut whole = BatchBuilder::new();
        whole.za_one_transaction();
        whole
            .with_account_id(ONE)
            .with_collection(Collection::Email);
        for document_id in 0..3 {
            whole
                .with_document(document_id)
                .set(ValueClass::Property(1), vec![1u8])
                .commit_point();
        }
        set_force_commit_split(None);
        assert_eq!(split, 3, "the control splits under the hook");
        assert!(!whole.has_commit_points(), "the forced split applied");

        let mut whole = BatchBuilder::new();
        whole.za_one_transaction();
        whole
            .with_account_id(ONE)
            .with_collection(Collection::Email);
        for document_id in 0..1500 {
            whole
                .with_document(document_id)
                .set(ValueClass::Property(1), vec![1u8])
                .commit_point();
        }
        assert!(!whole.has_commit_points(), "split past the operation count");
        assert!(!whole.za_exceeds_one_chunk(0));
        assert_eq!(whole.commit_points().iter().count(), 1);

        let large = || vec![0u8; 5_000_001];
        let mut control = BatchBuilder::new();
        control
            .with_account_id(ONE)
            .with_collection(Collection::Email);
        control
            .with_document(1)
            .set(ValueClass::Property(1), large());
        assert!(control.za_exceeds_one_chunk(0));
        control.commit_point();
        assert!(control.has_commit_points(), "the control splits by size");
        assert!(!control.za_exceeds_one_chunk(0), "a new chunk starts empty");

        let mut whole = BatchBuilder::new();
        whole.za_one_transaction();
        whole
            .with_account_id(ONE)
            .with_collection(Collection::Email);
        whole.with_document(1).set(ValueClass::Property(1), large());
        whole.commit_point();
        whole
            .with_document(2)
            .set(ValueClass::Property(1), vec![1u8]);
        whole.commit_point();
        assert!(!whole.has_commit_points(), "split by size");
        assert!(whole.za_exceeds_one_chunk(0), "the whole batch's size");
    }
}
