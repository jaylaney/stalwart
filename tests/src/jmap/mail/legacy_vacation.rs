/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! Zero-access fork (the Stalwart 1.2.3 upgrade, Task 7): the startup
//! conversion of the released fork's legacy vacation scripts
//! (`email::sieve::legacy_vacation`). Each case plants the state the
//! released writer (`adb417777`) left: a nonzero `vacation` script whose
//! archive carries the five settings in `_vacation`, its source the golden
//! bytes of `tests/resources/jmap/sieve/upgrade-vacation/`, its blob link,
//! name index, quota and change record written through the object index,
//! and the active pointer when the responder was enabled. The accounts are
//! the suite's own (key accounts in key mode); every case deletes what it
//! created.

use crate::{
    jmap::mail::submission::{MockMessage, assert_message_delivery, expect_nothing},
    utils::{account::Account, server::TestServer, smtp::SmtpConnection},
};
use ::email::sieve::{
    SeenIdHash, SieveScript, VacationResponse as LegacyFields,
    legacy_vacation::{
        LegacyVacationConflict, LegacyVacationMode, LegacyVacationReport, convert_legacy_vacation,
        legacy_vacation_report, test_hooks,
    },
    rules::{ManagedScript, VacationResponse as ManagedVacation, managed::ManagedSieveScript},
};
use common::{
    BuildServer, auth::AccessToken, ipc::CacheInvalidation, storage::index::ObjectIndexBuilder,
};
use jmap_client::{
    core::response::VacationResponseSetResponse, vacation_response::Property as VacationProperty,
};
use registry::schema::{
    prelude::{ObjectType, Property},
    structs::{SieveUserInterpreter, SieveUserScript},
};
use std::time::Duration;
use store::{
    IterateParams, Subspace, ValueKey,
    write::{AnyKey, Archive, ArchiveBytes, BatchBuilder, PendingId},
};
use tokio::sync::mpsc;
use types::{
    blob_hash::{BLOB_HASH_LEN, BlobHash},
    collection::{Collection, SyncCollection},
    field::PrincipalField,
};

const CASES: &str = include_str!("../../../resources/jmap/sieve/upgrade-vacation/cases.json");

/// The legacy script's name, as the released writer stored it.
const LEGACY: &str = "vacation";

/// An unrelated active script whose one include does not resolve.
const UNRELATED: &str = "require \"include\";\r\ninclude :optional \"missing-one\";\r\nkeep;\r\n";

fn golden(name: &str) -> Vec<u8> {
    std::fs::read(format!(
        "{}/resources/jmap/sieve/upgrade-vacation/{name}.sieve",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}

fn case(name: &str) -> serde_json::Value {
    let cases: serde_json::Value = serde_json::from_str(CASES).unwrap();
    cases["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["case"] == name)
        .unwrap()["vacationResponse"]
        .clone()
}

fn timestamp(value: &serde_json::Value) -> Option<i64> {
    value
        .as_str()
        .map(|s| chrono::DateTime::parse_from_rfc3339(s).unwrap().timestamp())
}

/// The settings the released writer archived for `name`.
fn fields(name: &str) -> LegacyFields {
    let v = case(name);
    let text = |key: &str| v[key].as_str().map(str::to_string);
    LegacyFields {
        from_date: timestamp(&v["fromDate"]).map(|t| t as u64),
        to_date: timestamp(&v["toDate"]).map(|t| t as u64),
        subject: text("subject"),
        text_body: text("textBody"),
        html_body: text("htmlBody"),
    }
}

struct Plant<'x> {
    name: &'x str,
    source: &'x [u8],
    fields: Option<LegacyFields>,
    active: bool,
    /// The stored bytecode does not load, as a released program the current
    /// interpreter cannot read, so the first delivery recompiles it.
    stale: bool,
}

impl<'x> Plant<'x> {
    fn legacy(source: &'x [u8], fields: LegacyFields, active: bool) -> Self {
        Plant {
            name: LEGACY,
            source,
            fields: Some(fields),
            active,
            stale: false,
        }
    }
}

/// Writes a script as the released writer did: blob held then linked, the
/// archive through the object index (name index, blob link, quota, change
/// record), and the active pointer when `active`.
async fn plant(test: &TestServer, account_id: u32, plant: Plant<'_>) -> u32 {
    let server = &test.server;
    let (blob_hash, hold) = server
        .hold_blob(
            account_id,
            BlobHash::generate(plant.source),
            plant.source,
            60,
            &server.core.blob.email,
        )
        .await
        .unwrap();
    let script = if plant.stale {
        b"stale bytecode".to_vec()
    } else {
        server
            .core
            .sieve
            .untrusted_compiler
            .compile(plant.source)
            .unwrap()
            .to_bytes()
    };
    let object = SieveScript {
        name: plant.name.to_string(),
        blob_hash,
        size: plant.source.len() as u32,
        _vacation: plant.fields,
        script,
        metadata_flags: 0,
    };
    let mut batch = BatchBuilder::new();
    let slot = batch.reserve_document_id(account_id, Collection::SieveScript);
    batch
        .with_account_id(account_id)
        .with_collection(Collection::SieveScript)
        .create_document(slot)
        .custom(ObjectIndexBuilder::<(), _>::new().with_changes(object))
        .unwrap();
    hold.release(&mut batch);
    if plant.active {
        batch
            .with_account_id(account_id)
            .with_collection(Collection::Principal)
            .with_document(0)
            .set(PrincipalField::ActiveScriptId, PendingId::Slot(slot));
    }
    let document_id = server.commit_batch(batch).await.unwrap().slot(slot);
    server
        .invalidate_caches(CacheInvalidation::ActiveSieveScript(account_id).into())
        .await
        .unwrap();
    document_id
}

/// A managed script (document 0) whose bytecode does not load and whose
/// source compiles to a program the managed decoder refuses.
async fn plant_undecodable_destination(test: &TestServer, account_id: u32) {
    let server = &test.server;
    let source = b"require \"reject\";\r\nreject \"not managed\";\r\n".as_slice();
    let (blob_hash, hold) = server
        .hold_blob(
            account_id,
            BlobHash::generate(source),
            source,
            60,
            &server.core.blob.email,
        )
        .await
        .unwrap();
    let mut batch = BatchBuilder::new();
    batch
        .with_account_id(account_id)
        .with_collection(Collection::SieveScript)
        .with_document(0)
        .custom(
            ObjectIndexBuilder::<(), _>::new().with_changes(SieveScript {
                name: "managed".to_string(),
                blob_hash,
                size: source.len() as u32,
                _vacation: None,
                script: b"undecodable".to_vec(),
                metadata_flags: 0,
            }),
        )
        .unwrap();
    hold.release(&mut batch);
    server.commit_batch(batch).await.unwrap();
}

async fn archive(
    test: &TestServer,
    account_id: u32,
    document_id: u32,
) -> Option<Archive<ArchiveBytes>> {
    test.server
        .store()
        .get_value::<Archive<ArchiveBytes>>(ValueKey::archive(
            account_id,
            Collection::SieveScript,
            document_id,
        ))
        .await
        .unwrap()
}

async fn active_id(test: &TestServer, account_id: u32) -> Option<u32> {
    test.server
        .store()
        .get_value::<u32>(ValueKey::property(
            account_id,
            Collection::Principal,
            0,
            PrincipalField::ActiveScriptId,
        ))
        .await
        .unwrap()
}

/// The account's Sieve rows: archives and other script properties with the
/// active pointer, the name index, the script blob links, the script change
/// records and the account's quota.
#[derive(Debug, PartialEq, Eq)]
struct Snapshot {
    properties: Vec<(Vec<u8>, Vec<u8>)>,
    indexes: Vec<Vec<u8>>,
    links: Vec<(Vec<u8>, Vec<u8>)>,
    logs: Vec<(Vec<u8>, Vec<u8>)>,
    quota: i64,
}

async fn rows(
    test: &TestServer,
    subspace: Subspace,
    from: Vec<u8>,
    to: Vec<u8>,
    keep: impl Fn(&[u8]) -> bool + Sync + Send,
) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut out = Vec::new();
    test.server
        .store()
        .iterate(
            IterateParams::new(
                AnyKey {
                    subspace,
                    key: from,
                },
                AnyKey { subspace, key: to },
            ),
            |key, value| {
                if keep(key) {
                    out.push((key.to_vec(), value.to_vec()));
                }
                Ok(true)
            },
        )
        .await
        .unwrap();
    out
}

async fn snapshot(test: &TestServer, account_id: u32) -> Snapshot {
    let account = account_id.to_be_bytes();
    let from = account.to_vec();
    let to = [account.as_slice(), &[u8::MAX; 16]].concat();
    let sieve = u8::from(Collection::SieveScript);
    let principal = u8::from(Collection::Principal);
    let active = u8::from(PrincipalField::ActiveScriptId);
    let sieve_log = u8::from(SyncCollection::SieveScript);
    Snapshot {
        properties: rows(test, Subspace::Property, from.clone(), to.clone(), |key| {
            key.len() > 5 && (key[4] == sieve || (key[4] == principal && key[5] == active))
        })
        .await,
        indexes: rows(test, Subspace::Indexes, from.clone(), to.clone(), |key| {
            key.len() > 4 && key[4] == sieve
        })
        .await
        .into_iter()
        .map(|(key, _)| key)
        .collect(),
        links: rows(
            test,
            Subspace::BlobLink,
            vec![0u8],
            vec![u8::MAX; BLOB_HASH_LEN + 16],
            |key| {
                key.len() == BLOB_HASH_LEN + 9
                    && key[BLOB_HASH_LEN..BLOB_HASH_LEN + 4] == account
                    && key[BLOB_HASH_LEN + 4] == sieve
            },
        )
        .await,
        logs: rows(test, Subspace::Logs, from, to, |key| {
            key.len() > 4 && key[4] == sieve_log
        })
        .await,
        quota: test
            .server
            .get_used_quota_account(account_id)
            .await
            .unwrap(),
    }
}

/// The server as the startup hook sees it: built from the current core, so
/// reloaded settings (global scripts) apply.
fn fresh(test: &TestServer) -> common::Server {
    test.server.inner.build_server()
}

async fn run(test: &TestServer, mode: LegacyVacationMode) -> LegacyVacationReport {
    legacy_vacation_report(&fresh(test), mode).await.unwrap()
}

/// A conflict's receipt is fixed-format: account, script, kind.
fn assert_receipt(
    report: &LegacyVacationReport,
    account_id: u32,
    document_id: u32,
    kind: LegacyVacationConflict,
) {
    assert_eq!(report.conflicts.len(), 1, "{:?}", report.conflicts);
    let receipt = &report.conflicts[0];
    assert_eq!(
        (receipt.account_id, receipt.document_id, receipt.kind),
        (account_id, document_id, kind)
    );
    assert_eq!(
        receipt.to_string(),
        format!(
            "legacy vacation conflict: account {account_id} script {document_id} kind {}",
            kind.as_str()
        )
    );
}

/// `check` and `apply` both refuse with the one receipt, and nothing of the
/// account's Sieve state changes.
async fn assert_conflict(
    test: &TestServer,
    account_id: u32,
    document_id: u32,
    kind: LegacyVacationConflict,
) {
    let before = snapshot(test, account_id).await;
    for mode in [LegacyVacationMode::Check, LegacyVacationMode::Apply] {
        let report = run(test, mode).await;
        assert_receipt(&report, account_id, document_id, kind);
        assert_eq!(report.converted, 0);
        assert!(convert_legacy_vacation(&fresh(test), mode).await.is_err());
    }
    assert_eq!(before, snapshot(test, account_id).await, "{kind:?}");
}

async fn assert_clean(test: &TestServer) {
    let report = run(test, LegacyVacationMode::Check).await;
    assert_eq!(
        (report.candidates, report.conflicts.len()),
        (0, 0),
        "{:?}",
        report.conflicts
    );
}

/// The five settings and the flag, read back through JMAP.
async fn assert_readback(account: &Account, name: &str, is_enabled: bool) {
    let expected = case(name);
    let response = account
        .jmap_client()
        .await
        .vacation_response_get(None::<Vec<VacationProperty>>)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.is_enabled(), is_enabled, "{name}");
    assert_eq!(
        response.from_date(),
        timestamp(&expected["fromDate"]),
        "{name}"
    );
    assert_eq!(response.to_date(), timestamp(&expected["toDate"]), "{name}");
    assert_eq!(response.subject(), expected["subject"].as_str(), "{name}");
    assert_eq!(
        response.text_body(),
        expected["textBody"].as_str(),
        "{name}"
    );
    assert_eq!(
        response.html_body(),
        expected["htmlBody"].as_str(),
        "{name}"
    );
}

async fn deliver(from: &str, to: &str) {
    let mut lmtp = SmtpConnection::connect().await;
    lmtp.ingest(
        from,
        &[to],
        &format!(
            "From: {from}\r\nTo: {to}\r\nSubject: Are you there?\r\nMessage-ID: <{:016x}@remote.org>\r\n\r\nHello.\r\n",
            store::rand::random::<u64>()
        ),
    )
    .await;
    lmtp.quit().await;
}

/// Deactivates and destroys every script of the account (the managed one
/// included) and deletes its Sieve seen ids. Global scripts are removed by
/// the case that creates them, mailboxes at the end of the module.
async fn clear(test: &TestServer, account: &Account) {
    let client = account.jmap_client().await;
    client.sieve_script_deactivate().await.unwrap();
    let mut request = client.build();
    request.query_sieve_script();
    for id in request.send_query_sieve_script().await.unwrap().take_ids() {
        client.sieve_script_destroy(&id).await.unwrap();
    }
    let account_id = account.id().document_id();
    let (from, to) = SeenIdHash::account_range(account_id);
    test.server.store().delete_range(from, to).await.unwrap();
    assert!(archive(test, account_id, 0).await.is_none());
    assert_eq!(active_id(test, account_id).await, None);
}

pub async fn upgrade_legacy_vacation_conversion(
    test: &TestServer,
    smtp_rx: &mut mpsc::Receiver<MockMessage>,
) {
    println!("Running legacy vacation conversion tests...");
    let a = test.account("jane.smith@example.com");
    let b = test.account("bill@example.com");
    assert_clean(test).await;

    conflict_on_another_account(test, a, b, smtp_rx).await;
    conflicts(test, a).await;
    includes(test, a).await;
    reserved_name(test, a).await;
    instruction_limit(test, a, b).await;
    transactions(test, a, smtp_rx).await;
    selections(test, a, smtp_rx).await;
    recompile_and_suppression(test, a, smtp_rx).await;

    assert_clean(test).await;
    for account in [a, b] {
        test.destroy_all_mailboxes(account).await;
    }
}

/// A conflict on one account blocks every account's `apply` and leaves the
/// valid account untouched; once the conflict is gone, `apply` converts the
/// valid account, delivered mail is answered once per sender, and a rerun
/// changes nothing.
async fn conflict_on_another_account(
    test: &TestServer,
    a: &Account,
    b: &Account,
    smtp_rx: &mut mpsc::Receiver<MockMessage>,
) {
    println!("legacy vacation: a conflict on another account");
    let (a_id, b_id) = (a.id().document_id(), b.id().document_id());
    let valid = plant(
        test,
        a_id,
        Plant::legacy(&golden("default"), fields("default"), true),
    )
    .await;
    let bad = plant(
        test,
        b_id,
        Plant::legacy(
            &golden("subject-linebreak"),
            fields("subject-linebreak"),
            true,
        ),
    )
    .await;
    let a_before = snapshot(test, a_id).await;
    assert_conflict(test, b_id, bad, LegacyVacationConflict::Unrepresentable).await;
    let report = run(test, LegacyVacationMode::Check).await;
    assert_eq!(report.candidates, 1);
    assert_eq!(a_before, snapshot(test, a_id).await);
    clear(test, b).await;

    // Clean now: apply converts the valid account.
    let report = run(test, LegacyVacationMode::Apply).await;
    assert_eq!((report.candidates, report.converted), (1, 1));
    assert!(report.conflicts.is_empty());
    assert!(archive(test, a_id, valid).await.is_none());
    assert!(archive(test, a_id, 0).await.is_some());
    assert_eq!(active_id(test, a_id).await, Some(0));
    assert_readback(a, "default", true).await;

    // A post-commit rerun changes nothing.
    let after = snapshot(test, a_id).await;
    assert!(
        after
            .links
            .iter()
            .all(|(key, _)| key[BLOB_HASH_LEN + 5..] != valid.to_be_bytes()),
        "the legacy script's blob link survived"
    );
    let rerun = run(test, LegacyVacationMode::Apply).await;
    assert_eq!((rerun.candidates, rerun.converted), (0, 0));
    assert_eq!(after, snapshot(test, a_id).await);

    // A fresh sender is answered once.
    let sender = "legacy-other-fresh@remote.org";
    deliver(sender, a.name()).await;
    assert_message_delivery(
        smtp_rx,
        MockMessage::new("<>", [format!("<{sender}>").as_str()], "@I am away."),
    )
    .await;
    deliver(sender, a.name()).await;
    expect_nothing(smtp_rx).await;
    clear(test, a).await;
}

/// Each conflict kind refuses `check` and `apply` with its fixed receipt,
/// and leaves the stored source and the managed configuration unchanged.
async fn conflicts(test: &TestServer, a: &Account) {
    println!("legacy vacation: conflicts");
    let a_id = a.id().document_id();
    let server = &test.server;

    // The source's blob is gone.
    let legacy = plant(
        test,
        a_id,
        Plant::legacy(&golden("absent-bodies"), fields("absent-bodies"), true),
    )
    .await;
    // A golden no other case plants: blobs are shared by hash.
    let source = golden("absent-bodies");
    server
        .blob_store()
        .delete_blob(BlobHash::generate(&source).as_ref())
        .await
        .unwrap();
    assert_conflict(test, a_id, legacy, LegacyVacationConflict::MissingSource).await;
    clear(test, a).await;

    // The source is not what the released writer emitted for the settings.
    let legacy = plant(
        test,
        a_id,
        Plant::legacy(&golden("default"), fields("dates"), true),
    )
    .await;
    assert_conflict(test, a_id, legacy, LegacyVacationConflict::SourceMismatch).await;
    clear(test, a).await;

    // The destination does not decode.
    plant_undecodable_destination(test, a_id).await;
    let legacy = plant(
        test,
        a_id,
        Plant::legacy(&golden("text-only"), fields("text-only"), false),
    )
    .await;
    assert_conflict(
        test,
        a_id,
        legacy,
        LegacyVacationConflict::UnreadableDestination,
    )
    .await;
    clear(test, a).await;

    // A managed vacation response exists, disabled.
    let client = a.jmap_client().await;
    let mut request = client.build();
    request
        .set_vacation_response()
        .update("singleton")
        .is_enabled(false)
        .subject(Some("Managed already"));
    request
        .send_single::<VacationResponseSetResponse>()
        .await
        .unwrap()
        .updated("singleton")
        .unwrap();
    assert!(archive(test, a_id, 0).await.is_some());
    let legacy = plant(
        test,
        a_id,
        Plant::legacy(&golden("default"), fields("default"), true),
    )
    .await;
    assert_conflict(
        test,
        a_id,
        legacy,
        LegacyVacationConflict::ExistingManagedVacation,
    )
    .await;
    clear(test, a).await;

    // Settings the managed writer cannot represent, inactive.
    let legacy = plant(
        test,
        a_id,
        Plant::legacy(&golden("disabled"), fields("disabled"), false),
    )
    .await;
    assert_conflict(test, a_id, legacy, LegacyVacationConflict::Unrepresentable).await;
    clear(test, a).await;

    // A lower-numbered script took the name: the released writer would have
    // found that one, so the legacy script is not the responder.
    let other = plant(
        test,
        a_id,
        Plant {
            name: "Vacation",
            source: b"keep;\r\n",
            fields: None,
            active: false,
            stale: false,
        },
    )
    .await;
    let legacy = plant(
        test,
        a_id,
        Plant::legacy(&golden("default"), fields("default"), true),
    )
    .await;
    assert!(other < legacy);
    assert_conflict(test, a_id, legacy, LegacyVacationConflict::Repurposed).await;
    clear(test, a).await;

    // Two scripts carry the field.
    plant(
        test,
        a_id,
        Plant::legacy(&golden("default"), fields("default"), true),
    )
    .await;
    let second = plant(
        test,
        a_id,
        Plant {
            name: "vacation-copy",
            ..Plant::legacy(&golden("default"), fields("default"), false)
        },
    )
    .await;
    assert_conflict(test, a_id, second, LegacyVacationConflict::MultipleLegacy).await;
    clear(test, a).await;

    // A script of the same name without the field is no candidate and is
    // left alone.
    plant(
        test,
        a_id,
        Plant {
            name: LEGACY,
            source: b"keep;\r\n",
            fields: None,
            active: true,
            stale: false,
        },
    )
    .await;
    let before = snapshot(test, a_id).await;
    assert_clean(test).await;
    let report = run(test, LegacyVacationMode::Apply).await;
    assert_eq!((report.candidates, report.converted), (0, 0));
    assert_eq!(before, snapshot(test, a_id).await);
    clear(test, a).await;

    // Dormant managed rules: a blocked-sender list the active legacy script
    // keeps from running would start running with the managed script.
    let access_token = AccessToken::new_maybe_invalid(server.access_token(a_id).await.unwrap());
    let mut state = server.managed_script_load(a_id).await.unwrap();
    state
        .script
        .blocked_senders
        .insert("blocked@remote.org")
        .unwrap();
    server
        .managed_script_save(&access_token, a_id, state)
        .await
        .unwrap()
        .unwrap();
    let legacy = plant(
        test,
        a_id,
        Plant::legacy(&golden("default"), fields("default"), true),
    )
    .await;
    assert_conflict(test, a_id, legacy, LegacyVacationConflict::DormantRules).await;
    clear(test, a).await;
}

/// The active script's reachable includes, resolved as the runtime resolves
/// them, never change target: an include of the legacy script (any case,
/// optional, through a global script and back), an include of `managed`
/// while document 0 is absent and no script carries the name, and an include
/// whose name is computed, are conflicts.
async fn includes(test: &TestServer, a: &Account) {
    println!("legacy vacation: includes");
    let a_id = a.id().document_id();
    let admin = test.account("admin@example.com");
    let client = a.jmap_client().await;

    for (script, kind) in [
        (
            "require \"include\";\r\ninclude :optional \"VaCation\";\r\nkeep;\r\n",
            LegacyVacationConflict::IncludedLegacy,
        ),
        (
            "require \"include\";\r\ninclude :optional \"MANAGED\";\r\nkeep;\r\n",
            LegacyVacationConflict::IncludedManaged,
        ),
        (
            "require [\"include\", \"variables\"];\r\nset \"n\" \"vacation\";\r\ninclude \"${n}\";\r\n",
            LegacyVacationConflict::UnsafeInclude,
        ),
    ] {
        client
            .sieve_script_create("legacy-main", script, true)
            .await
            .unwrap();
        let legacy = plant(
            test,
            a_id,
            Plant::legacy(&golden("text-only"), fields("text-only"), false),
        )
        .await;
        assert_conflict(test, a_id, legacy, kind).await;
        clear(test, a).await;
    }

    // Personal, then global, then personal again: the last includes the
    // legacy script, mixed case and `:once`.
    admin
        .registry_create_object(SieveUserScript {
            contents: "require \"include\";\r\ninclude :personal :optional \"Legacy-Next\";\r\n"
                .into(),
            description: None,
            is_active: true,
            name: "legacy-hop".into(),
        })
        .await;
    admin.reload_settings().await;
    client
        .sieve_script_create(
            "legacy-next",
            "require \"include\";\r\ninclude :once \"VACATION\";\r\n",
            false,
        )
        .await
        .unwrap();
    client
        .sieve_script_create(
            "legacy-main",
            "require \"include\";\r\ninclude :global \"legacy-hop\";\r\nkeep;\r\n",
            true,
        )
        .await
        .unwrap();
    let legacy = plant(
        test,
        a_id,
        Plant::legacy(&golden("text-only"), fields("text-only"), false),
    )
    .await;
    assert_conflict(test, a_id, legacy, LegacyVacationConflict::IncludedLegacy).await;
    clear(test, a).await;

    // A chain that resolves without reaching the legacy script converts:
    // personal, global, personal again, and `managed` while document 0
    // exists. The active script stays active.
    admin
        .registry_create_object(SieveUserScript {
            contents: "require \"include\";\r\ninclude :personal \"Legacy-Last\";\r\n".into(),
            description: None,
            is_active: true,
            name: "legacy-hop-two".into(),
        })
        .await;
    admin.reload_settings().await;
    let server = &test.server;
    let access_token = AccessToken::new_maybe_invalid(server.access_token(a_id).await.unwrap());
    let mut state = server.managed_script_load(a_id).await.unwrap();
    state
        .script
        .blocked_senders
        .insert("blocked@remote.org")
        .unwrap();
    server
        .managed_script_save(&access_token, a_id, state)
        .await
        .unwrap()
        .unwrap();
    assert!(archive(test, a_id, 0).await.is_some());
    client
        .sieve_script_create("legacy-last", "keep;\r\n", false)
        .await
        .unwrap();
    client
        .sieve_script_create(
            "legacy-next",
            "require \"include\";\r\ninclude :global \"legacy-hop-two\";\r\n",
            false,
        )
        .await
        .unwrap();
    let main = client
        .sieve_script_create(
            "legacy-main",
            "require \"include\";\r\ninclude \"legacy-next\";\r\ninclude \"managed\";\r\nkeep;\r\n",
            true,
        )
        .await
        .unwrap()
        .take_id();
    let legacy = plant(
        test,
        a_id,
        Plant::legacy(&golden("text-only"), fields("text-only"), false),
    )
    .await;
    let report = run(test, LegacyVacationMode::Apply).await;
    assert_eq!(
        (report.candidates, report.converted, report.conflicts.len()),
        (1, 1, 0),
        "{:?}",
        report.conflicts
    );
    assert!(archive(test, a_id, legacy).await.is_none());
    assert_eq!(active_id(test, a_id).await, Some(jmap_client_id(&main)));
    assert_readback(a, "text-only", false).await;
    clear(test, a).await;
    admin
        .registry_destroy_all(ObjectType::SieveUserScript)
        .await;
    admin.reload_settings().await;

    // The active script's program does not load and its source does not
    // compile: its includes cannot be read.
    let main = plant(
        test,
        a_id,
        Plant {
            name: "legacy-main",
            source: b"this is not sieve\r\n",
            fields: None,
            active: true,
            stale: true,
        },
    )
    .await;
    assert_eq!(active_id(test, a_id).await, Some(main));
    let legacy = plant(
        test,
        a_id,
        Plant::legacy(&golden("text-only"), fields("text-only"), false),
    )
    .await;
    assert_conflict(
        test,
        a_id,
        legacy,
        LegacyVacationConflict::UncompilableScript,
    )
    .await;
    clear(test, a).await;
}

/// A nonzero script named `managed` in any case is a conflict for every
/// account: 1.2.3 resolves every personal include of the name to document 0
/// and refuses to rename or update the script. It is reported whether or
/// not the account has a legacy responder, an include reaches the script or
/// document 0 exists, and `check` and `apply` refuse with nothing written.
/// The script is planted, as 1.2.3 refuses the name.
async fn reserved_name(test: &TestServer, a: &Account) {
    println!("legacy vacation: the reserved name `managed`");
    let a_id = a.id().document_id();
    let client = a.jmap_client().await;
    let user_script = |name| {
        Plant {
        name,
        source: b"require \"fileinto\";\r\nif header :contains \"subject\" \"file-me\" {\r\n  fileinto \"Filed\";\r\n}\r\n",
        fields: None,
        active: false,
        stale: false,
    }
    };

    // No legacy responder; the active script includes the user's script.
    let managed = plant(test, a_id, user_script("MaNaGeD")).await;
    client
        .sieve_script_create(
            "legacy-main",
            "require \"include\";\r\ninclude \"managed\";\r\nkeep;\r\n",
            true,
        )
        .await
        .unwrap();
    assert!(archive(test, a_id, 0).await.is_none());
    assert_conflict(test, a_id, managed, LegacyVacationConflict::ReservedName).await;
    clear(test, a).await;

    // No legacy responder and no include.
    let managed = plant(test, a_id, user_script("MaNaGeD")).await;
    assert_conflict(test, a_id, managed, LegacyVacationConflict::ReservedName).await;
    clear(test, a).await;

    // Document 0 exists (a managed rule saved by a 1.2.3 start), a legacy
    // responder is a candidate otherwise, and the active script's include of
    // `managed` now resolves to document 0: the user's script is still
    // reported.
    let server = &test.server;
    let access_token = AccessToken::new_maybe_invalid(server.access_token(a_id).await.unwrap());
    let mut state = server.managed_script_load(a_id).await.unwrap();
    state
        .script
        .blocked_senders
        .insert("blocked@remote.org")
        .unwrap();
    server
        .managed_script_save(&access_token, a_id, state)
        .await
        .unwrap()
        .unwrap();
    assert!(archive(test, a_id, 0).await.is_some());
    let managed = plant(test, a_id, user_script("Managed")).await;
    client
        .sieve_script_create(
            "legacy-main",
            "require \"include\";\r\ninclude \"MANAGED\";\r\nkeep;\r\n",
            true,
        )
        .await
        .unwrap();
    plant(
        test,
        a_id,
        Plant::legacy(&golden("text-only"), fields("text-only"), false),
    )
    .await;
    assert_conflict(test, a_id, managed, LegacyVacationConflict::ReservedName).await;
    clear(test, a).await;
}

/// The managed writer's instruction count for the legacy settings `name`,
/// as a vacation-only managed script.
fn managed_instructions(test: &TestServer, name: &str) -> usize {
    let legacy = fields(name);
    let mut script = ManagedScript::default();
    script.set_vacation(ManagedVacation {
        is_enabled: true,
        from_date: legacy.from_date,
        to_date: legacy.to_date,
        subject: legacy.subject,
        text_body: legacy.text_body,
        html_body: legacy.html_body,
    });
    let compiled = test
        .server
        .core
        .sieve
        .untrusted_compiler
        .compile(script.emit(None, &[], None).as_bytes())
        .unwrap();
    script.verify(&compiled).unwrap()
}

async fn set_cpu_limit(test: &TestServer, max_cpu_cycles: u64) {
    let admin = test.account("admin@example.com");
    admin
        .registry_update_setting(
            SieveUserInterpreter {
                max_cpu_cycles,
                ..Default::default()
            },
            &[Property::MaxCpuCycles],
        )
        .await;
    admin.reload_settings().await;
    assert_eq!(
        fresh(test).core.sieve.untrusted_runtime.cpu_limit() as u64,
        max_cpu_cycles
    );
}

/// The preflight applies the managed writer's instruction limit: with the
/// user scripts' `maxCpuCycles` at a short responder's instruction count,
/// below a date-guarded one's, `check` and `apply` both report the longer one
/// as `unrepresentable` during the scan, and neither account changes. With
/// the setting restored both convert.
async fn instruction_limit(test: &TestServer, a: &Account, b: &Account) {
    println!("legacy vacation: the instruction limit");
    let (a_id, b_id) = (a.id().document_id(), b.id().document_id());
    let short = managed_instructions(test, "text-only");
    let long = managed_instructions(test, "dates");
    assert!(short < long, "{short} {long}");
    let original = fresh(test).core.sieve.untrusted_runtime.cpu_limit() as u64;
    assert!(original >= long as u64, "{original} {long}");

    plant(
        test,
        a_id,
        Plant::legacy(&golden("text-only"), fields("text-only"), true),
    )
    .await;
    let legacy = plant(
        test,
        b_id,
        Plant::legacy(&golden("dates"), fields("dates"), true),
    )
    .await;
    let before = (snapshot(test, a_id).await, snapshot(test, b_id).await);
    set_cpu_limit(test, short as u64).await;
    for mode in [LegacyVacationMode::Check, LegacyVacationMode::Apply] {
        let report = run(test, mode).await;
        assert_receipt(
            &report,
            b_id,
            legacy,
            LegacyVacationConflict::Unrepresentable,
        );
        assert_eq!((report.candidates, report.converted), (1, 0), "{mode:?}");
        assert!(convert_legacy_vacation(&fresh(test), mode).await.is_err());
    }
    assert_eq!(
        before,
        (snapshot(test, a_id).await, snapshot(test, b_id).await)
    );

    // Restored: both convert.
    set_cpu_limit(test, original).await;
    let report = run(test, LegacyVacationMode::Apply).await;
    assert_eq!(
        (report.candidates, report.converted, report.conflicts.len()),
        (2, 2, 0),
        "{:?}",
        report.conflicts
    );
    assert_readback(a, "text-only", true).await;
    assert_readback(b, "dates", true).await;
    clear(test, a).await;
    clear(test, b).await;
}

/// The conversion is one transaction: an edit raced into it fails its
/// assertions and the retry converts the edited state; an interruption
/// before the commit leaves every row as it was; the retry converts; a
/// rerun after the commit changes nothing.
async fn transactions(test: &TestServer, a: &Account, smtp_rx: &mut mpsc::Receiver<MockMessage>) {
    println!("legacy vacation: transactions");
    let a_id = a.id().document_id();

    // An interruption before the commit, then the retry and a rerun.
    let legacy = plant(
        test,
        a_id,
        Plant::legacy(&golden("multipart"), fields("multipart"), true),
    )
    .await;
    let before = snapshot(test, a_id).await;
    test_hooks::set_commit_fail_once(Some(a_id));
    assert!(
        legacy_vacation_report(&fresh(test), LegacyVacationMode::Apply)
            .await
            .is_err()
    );
    test_hooks::set_commit_fail_once(None);
    assert_eq!(before, snapshot(test, a_id).await, "after the interruption");
    let report = run(test, LegacyVacationMode::Apply).await;
    assert_eq!(report.converted, 1);
    let converted = snapshot(test, a_id).await;
    assert!(archive(test, a_id, legacy).await.is_none());
    assert_eq!(active_id(test, a_id).await, Some(0));
    let managed_size = archive(test, a_id, 0)
        .await
        .unwrap()
        .unarchive::<SieveScript>()
        .unwrap()
        .size
        .to_native();
    assert_eq!(
        converted.quota,
        before.quota - golden("multipart").len() as i64 + i64::from(managed_size),
        "the quota does not follow the scripts"
    );
    assert!(
        converted
            .indexes
            .iter()
            .all(|key| !key.ends_with(&legacy.to_be_bytes())),
        "the legacy name index survived"
    );
    assert!(converted.logs.len() > before.logs.len(), "no change record");
    assert_readback(a, "multipart", true).await;
    let rerun = run(test, LegacyVacationMode::Apply).await;
    assert_eq!((rerun.candidates, rerun.converted), (0, 0));
    assert_eq!(converted, snapshot(test, a_id).await, "after the rerun");
    clear(test, a).await;

    // An edit raced between the conversion's reads and its commit: the
    // responder is deactivated, so the first commit fails its assertion and
    // the retry imports it disabled.
    let legacy = plant(
        test,
        a_id,
        Plant::legacy(&golden("multipart"), fields("multipart"), true),
    )
    .await;
    let pause = test_hooks::Pause::new(a_id);
    test_hooks::set_commit_pause(Some(pause.clone()));
    let server = fresh(test);
    let task =
        tokio::spawn(
            async move { legacy_vacation_report(&server, LegacyVacationMode::Apply).await },
        );
    tokio::time::timeout(Duration::from_secs(30), pause.arrived.notified())
        .await
        .expect("the conversion reached its commit");
    a.jmap_client()
        .await
        .sieve_script_deactivate()
        .await
        .unwrap();
    pause.release.notify_one();
    let report = task.await.unwrap().unwrap();
    test_hooks::set_commit_pause(None);
    assert_eq!(report.converted, 1);
    assert!(archive(test, a_id, legacy).await.is_none());
    assert_eq!(active_id(test, a_id).await, None);
    assert_readback(a, "multipart", false).await;
    let raced = snapshot(test, a_id).await;
    assert!(
        raced
            .links
            .iter()
            .all(|(key, _)| key[BLOB_HASH_LEN + 5..] != legacy.to_be_bytes()),
        "the legacy script's blob link survived"
    );
    clear(test, a).await;

    // The legacy archive rewritten in the window (a delivery recompiles the
    // responder's stale program): the delete's archive assertion fails and
    // the retry converts the recompiled archive.
    let legacy = plant(
        test,
        a_id,
        Plant {
            stale: true,
            ..Plant::legacy(&golden("text-only"), fields("text-only"), true)
        },
    )
    .await;
    let (report, ()) = apply_raced(test, a_id, async {
        let sender = "legacy-raced-recompile@remote.org";
        deliver(sender, a.name()).await;
        assert_message_delivery(
            smtp_rx,
            MockMessage::new("<>", [format!("<{sender}>").as_str()], "@a CRLF line."),
        )
        .await;
        let recompiled = archive(test, a_id, legacy).await.unwrap();
        assert_ne!(
            recompiled
                .unarchive::<SieveScript>()
                .unwrap()
                .script
                .as_slice(),
            b"stale bytecode",
            "not recompiled in the window"
        );
    })
    .await;
    assert_eq!((report.converted, report.conflicts.len()), (1, 0));
    assert!(archive(test, a_id, legacy).await.is_none());
    assert_eq!(active_id(test, a_id).await, Some(0));
    assert_readback(a, "text-only", true).await;
    clear(test, a).await;

    // Document 0 created in the window (a disabled managed vacation): the
    // conversion's assertion that it is absent fails and the retry reports
    // the existing managed vacation; nothing of the legacy script changes.
    let legacy = plant(
        test,
        a_id,
        Plant::legacy(&golden("text-only"), fields("text-only"), false),
    )
    .await;
    let legacy_before = archive(test, a_id, legacy).await.unwrap();
    let (report, ()) = apply_raced(test, a_id, async {
        let client = a.jmap_client().await;
        let mut request = client.build();
        request
            .set_vacation_response()
            .update("singleton")
            .is_enabled(false)
            .subject(Some("Managed in the window"));
        request
            .send_single::<VacationResponseSetResponse>()
            .await
            .unwrap()
            .updated("singleton")
            .unwrap();
        assert!(archive(test, a_id, 0).await.is_some());
    })
    .await;
    assert_receipt(
        &report,
        a_id,
        legacy,
        LegacyVacationConflict::ExistingManagedVacation,
    );
    assert_eq!(report.converted, 0);
    assert_eq!(
        archive(test, a_id, legacy).await.unwrap().version,
        legacy_before.version
    );
    assert_eq!(active_id(test, a_id).await, None);
    clear(test, a).await;

    // The active script edited in the window to include the legacy script:
    // the walked script's archive assertion fails and the retry reports the
    // include.
    let client = a.jmap_client().await;
    let main = client
        .sieve_script_create("legacy-main", UNRELATED, true)
        .await
        .unwrap()
        .take_id();
    let legacy = plant(
        test,
        a_id,
        Plant::legacy(&golden("text-only"), fields("text-only"), false),
    )
    .await;
    let (report, ()) = apply_raced(test, a_id, async {
        client
            .sieve_script_replace(
                &main,
                "require \"include\";\r\ninclude :optional \"vacation\";\r\nkeep;\r\n",
                false,
            )
            .await
            .unwrap();
    })
    .await;
    assert_receipt(
        &report,
        a_id,
        legacy,
        LegacyVacationConflict::IncludedLegacy,
    );
    assert_eq!(report.converted, 0);
    assert!(archive(test, a_id, legacy).await.is_some());
    assert!(archive(test, a_id, 0).await.is_none());
    assert_eq!(active_id(test, a_id).await, Some(jmap_client_id(&main)));
    clear(test, a).await;

    // Every attempt loses an assertion: the conversion gives up after its
    // retries with an error, and nothing changes; without the conflict, the
    // next run converts.
    plant(
        test,
        a_id,
        Plant::legacy(&golden("default"), fields("default"), true),
    )
    .await;
    let before = snapshot(test, a_id).await;
    test_hooks::set_commit_conflict(Some(a_id));
    assert!(
        legacy_vacation_report(&fresh(test), LegacyVacationMode::Apply)
            .await
            .is_err()
    );
    assert!(
        convert_legacy_vacation(&fresh(test), LegacyVacationMode::Apply)
            .await
            .is_err()
    );
    test_hooks::set_commit_conflict(None);
    assert_eq!(before, snapshot(test, a_id).await, "after the lost retries");
    assert_eq!(run(test, LegacyVacationMode::Apply).await.converted, 1);
    assert_readback(a, "default", true).await;
    clear(test, a).await;
}

/// Runs `apply` held at its commit, runs `edit` in the window, releases it
/// and returns its report.
async fn apply_raced<T>(
    test: &TestServer,
    account_id: u32,
    edit: impl std::future::Future<Output = T>,
) -> (LegacyVacationReport, T) {
    let pause = test_hooks::Pause::new(account_id);
    test_hooks::set_commit_pause(Some(pause.clone()));
    let server = fresh(test);
    let task =
        tokio::spawn(
            async move { legacy_vacation_report(&server, LegacyVacationMode::Apply).await },
        );
    tokio::time::timeout(Duration::from_secs(30), pause.arrived.notified())
        .await
        .expect("the conversion reached its commit");
    let edited = edit.await;
    pause.release.notify_one();
    let report = task.await.unwrap().unwrap();
    test_hooks::set_commit_pause(None);
    (report, edited)
}

/// The active selection decides the imported flag and is kept: an enabled
/// responder makes the managed script active, a disabled one keeps no
/// script active, and an unrelated active script stays active. Document
/// ids of other scripts are unchanged, and delivery behaves as before.
async fn selections(test: &TestServer, a: &Account, smtp_rx: &mut mpsc::Receiver<MockMessage>) {
    println!("legacy vacation: selections");
    let a_id = a.id().document_id();
    let client = a.jmap_client().await;

    // Enabled: answered before and after, the managed script active.
    let other = client
        .sieve_script_create("legacy-other", "keep;\r\n", false)
        .await
        .unwrap()
        .take_id();
    let legacy = plant(
        test,
        a_id,
        Plant::legacy(&golden("subject-escaped"), fields("subject-escaped"), true),
    )
    .await;
    let sender = "legacy-enabled-before@remote.org";
    deliver(sender, a.name()).await;
    assert_message_delivery(
        smtp_rx,
        MockMessage::new("<>", [format!("<{sender}>").as_str()], "@Plain body."),
    )
    .await;
    assert_eq!(run(test, LegacyVacationMode::Apply).await.converted, 1);
    assert_eq!(active_id(test, a_id).await, Some(0));
    assert!(archive(test, a_id, legacy).await.is_none());
    let other_id = jmap_client_id(&other);
    assert!(
        archive(test, a_id, other_id).await.is_some(),
        "another script moved"
    );
    assert_readback(a, "subject-escaped", true).await;
    let sender = "legacy-enabled-after@remote.org";
    deliver(sender, a.name()).await;
    assert_message_delivery(
        smtp_rx,
        MockMessage::new("<>", [format!("<{sender}>").as_str()], "@Plain body."),
    )
    .await;
    clear(test, a).await;

    // Disabled: never answered, no script active afterwards.
    let legacy = plant(
        test,
        a_id,
        Plant::legacy(&golden("dates"), fields("dates"), false),
    )
    .await;
    deliver("legacy-disabled-before@remote.org", a.name()).await;
    expect_nothing(smtp_rx).await;
    assert_eq!(run(test, LegacyVacationMode::Apply).await.converted, 1);
    assert_eq!(active_id(test, a_id).await, None);
    assert!(archive(test, a_id, legacy).await.is_none());
    assert_readback(a, "dates", false).await;
    deliver("legacy-disabled-after@remote.org", a.name()).await;
    expect_nothing(smtp_rx).await;
    clear(test, a).await;

    // An unrelated active script (its include unresolved) stays active.
    let main = client
        .sieve_script_create("legacy-main", UNRELATED, true)
        .await
        .unwrap()
        .take_id();
    let main_id = jmap_client_id(&main);
    let legacy = plant(
        test,
        a_id,
        Plant::legacy(&golden("text-only"), fields("text-only"), false),
    )
    .await;
    deliver("legacy-unrelated-before@remote.org", a.name()).await;
    expect_nothing(smtp_rx).await;
    assert_eq!(run(test, LegacyVacationMode::Apply).await.converted, 1);
    assert_eq!(active_id(test, a_id).await, Some(main_id));
    assert!(archive(test, a_id, legacy).await.is_none());
    assert_readback(a, "text-only", false).await;
    deliver("legacy-unrelated-after@remote.org", a.name()).await;
    expect_nothing(smtp_rx).await;
    clear(test, a).await;
}

/// The document id of a JMAP script id.
fn jmap_client_id(id: &str) -> u32 {
    id.parse::<types::id::Id>().unwrap().document_id()
}

/// A responder whose released bytecode does not load is recompiled at the
/// first delivery with the flag unset; the recompile keeps the settings, so
/// the conversion still finds them. Each rewrite of the responder's archive
/// (the recompile, then the conversion) lets a sender answered before it get
/// exactly one more reply; a fresh sender gets exactly one.
async fn recompile_and_suppression(
    test: &TestServer,
    a: &Account,
    smtp_rx: &mut mpsc::Receiver<MockMessage>,
) {
    println!("legacy vacation: recompile and suppression");
    let a_id = a.id().document_id();
    let legacy = plant(
        test,
        a_id,
        Plant {
            stale: true,
            ..Plant::legacy(&golden("text-only"), fields("text-only"), true)
        },
    )
    .await;
    let answered = "legacy-answered@remote.org";
    deliver(answered, a.name()).await;
    assert_message_delivery(
        smtp_rx,
        MockMessage::new("<>", [format!("<{answered}>").as_str()], "@a CRLF line."),
    )
    .await;
    // The delivery that recompiled records its reply under the released
    // archive's hash, and the recompiled archive has another (upstream's
    // `sieve_script_recompile` returns the version it read, and every
    // delivery loads the stored archive), so the sender is answered exactly
    // once more, then never.
    deliver(answered, a.name()).await;
    assert_message_delivery(
        smtp_rx,
        MockMessage::new("<>", [format!("<{answered}>").as_str()], "@a CRLF line."),
    )
    .await;
    deliver(answered, a.name()).await;
    expect_nothing(smtp_rx).await;
    let recompiled = archive(test, a_id, legacy).await.unwrap();
    let recompiled = recompiled.unarchive::<SieveScript>().unwrap();
    assert_ne!(
        recompiled.script.as_slice(),
        b"stale bytecode",
        "not recompiled"
    );
    assert!(
        recompiled._vacation.is_some(),
        "the recompile dropped the settings"
    );

    assert_eq!(run(test, LegacyVacationMode::Apply).await.converted, 1);
    assert_readback(a, "text-only", true).await;

    // Previously answered: the managed script's archive has another hash,
    // so exactly one more reply, then none.
    deliver(answered, a.name()).await;
    assert_message_delivery(
        smtp_rx,
        MockMessage::new("<>", [format!("<{answered}>").as_str()], "@a CRLF line."),
    )
    .await;
    deliver(answered, a.name()).await;
    expect_nothing(smtp_rx).await;

    // Fresh: one reply, then none.
    let fresh = "legacy-fresh@remote.org";
    deliver(fresh, a.name()).await;
    assert_message_delivery(
        smtp_rx,
        MockMessage::new("<>", [format!("<{fresh}>").as_str()], "@a CRLF line."),
    )
    .await;
    deliver(fresh, a.name()).await;
    expect_nothing(smtp_rx).await;
    clear(test, a).await;
}
