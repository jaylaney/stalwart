/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! Zero-access fork (the Stalwart 1.2.3 upgrade, Task 7): the startup
//! conversion of the vacation responders the released fork (1.0.3 base)
//! wrote into a nonzero `vacation` Sieve script, whose archive carries the
//! five settings in `_vacation`. 1.2.3 reads and writes the vacation
//! response only in the managed script (document 0), so a legacy responder
//! would keep replying while `VacationResponse/get` answered with defaults.
//!
//! `STALWART_CONVERT_LEGACY_VACATION=check|apply` (no alias) runs the
//! conversion after schema verification and before services and listeners;
//! bootstrap and recovery ignore it. `check` scans every account read-only
//! and exits; `apply` scans every account read-only first, refuses to start
//! on any conflict, then converts each candidate in one transaction of the
//! managed writer and continues startup. Output carries counts, account and
//! script ids and fixed conflict kinds only: never script source, reply
//! text, subject, addresses or dates. Vacation and Sieve are keyless routes,
//! so ordinary and key accounts convert alike. The flag and this module go
//! when no supported upgrade source predates 1.2.3 (CLAUDE.md records the
//! removal condition and the invariant 9 exception).

mod html;

use super::{
    ArchivedSieveScript, SieveScript, VacationResponse as LegacyFields,
    delete::sieve_script_delete_ops,
    ingest::SieveScriptIngest,
    rules::{
        ManagedScript, VacationResponse, is_managed_script,
        managed::{
            LegacyConversion, ManagedScriptState, SaveError, emit_managed, managed_script_convert,
            managed_state_stored,
        },
    },
};
use common::{Server, auth::AccessToken};
use jmap_proto::types::date::UTCDate;
use mail_builder::MessageBuilder;
use registry::schema::prelude::ObjectType;
use sieve::{
    Sieve,
    bytecode::view::{Op, Value},
};
use std::{borrow::Cow, collections::HashSet, fmt, process::ExitCode};
use store::{
    ValueKey,
    registry::RegistryQuery,
    roaring::RoaringBitmap,
    write::{Archive, ArchiveBytes, BatchBuilder},
};
use trc::{AddContext, StoreEvent};
use types::{collection::Collection, field::SieveField};

/// The operator interface. It takes no alias.
pub const LEGACY_VACATION_ENV: &str = "STALWART_CONVERT_LEGACY_VACATION";

/// How often an account's conversion rereads and retries after a concurrent
/// change failed one of its assertions.
const CONVERT_ATTEMPTS: usize = 3;

const LEGACY_NAME: &str = "vacation";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LegacyVacationMode {
    Check,
    Apply,
}

impl LegacyVacationMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "check" => Some(Self::Check),
            "apply" => Some(Self::Apply),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Check => "check",
            Self::Apply => "apply",
        }
    }
}

/// Why an account's legacy responder cannot be converted as it stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LegacyVacationConflict {
    /// More than one nonzero script carries legacy settings.
    MultipleLegacy,
    /// The legacy script is no longer the one the released writer would
    /// find under the name `vacation` (renamed, or a lower-numbered script
    /// of that name exists).
    Repurposed,
    /// The script's source blob is missing.
    MissingSource,
    /// The stored source is not what the released writer emitted for the
    /// archived settings.
    SourceMismatch,
    /// The settings do not survive a managed emit and decode unchanged.
    Unrepresentable,
    /// Document 0 holds a managed script the writer cannot decode.
    UnreadableDestination,
    /// Document 0 already holds a managed vacation response.
    ExistingManagedVacation,
    /// The legacy responder is active and activating document 0 would start
    /// rules or sender lists that are dormant today.
    DormantRules,
    /// A script reachable from the active one includes the legacy script.
    IncludedLegacy,
    /// A script reachable from the active one includes the managed script,
    /// which the conversion would create.
    IncludedManaged,
    /// A reachable include cannot be resolved safely (a dynamic name, or a
    /// script that cannot be read or compiled).
    UnsafeInclude,
}

impl LegacyVacationConflict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MultipleLegacy => "multiple_legacy",
            Self::Repurposed => "repurposed",
            Self::MissingSource => "missing_source",
            Self::SourceMismatch => "source_mismatch",
            Self::Unrepresentable => "unrepresentable",
            Self::UnreadableDestination => "unreadable_destination",
            Self::ExistingManagedVacation => "existing_managed_vacation",
            Self::DormantRules => "dormant_rules",
            Self::IncludedLegacy => "included_legacy",
            Self::IncludedManaged => "included_managed",
            Self::UnsafeInclude => "unsafe_include",
        }
    }
}

/// One conflict receipt: ids and a fixed kind, nothing else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LegacyVacationReceipt {
    pub account_id: u32,
    pub document_id: u32,
    pub kind: LegacyVacationConflict,
}

impl fmt::Display for LegacyVacationReceipt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "legacy vacation conflict: account {} script {} kind {}",
            self.account_id,
            self.document_id,
            self.kind.as_str()
        )
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LegacyVacationReport {
    pub accounts: u64,
    pub candidates: u64,
    pub converted: u64,
    pub conflicts: Vec<LegacyVacationReceipt>,
}

impl LegacyVacationReport {
    fn summary(&self, mode: LegacyVacationMode) -> String {
        format!(
            "legacy vacation {}: accounts {} candidates {} converted {} conflicts {}",
            mode.as_str(),
            self.accounts,
            self.candidates,
            self.converted,
            self.conflicts.len()
        )
    }
}

/// The startup hook: `None` continues startup, `Some` exits with the code.
pub async fn legacy_vacation_startup(server: &Server, skip: bool) -> Option<ExitCode> {
    let value = std::env::var(LEGACY_VACATION_ENV).ok()?;
    if skip {
        eprintln!("{LEGACY_VACATION_ENV} is ignored in bootstrap and recovery mode.");
        return None;
    }
    let Some(mode) = LegacyVacationMode::parse(value.trim()) else {
        eprintln!("{LEGACY_VACATION_ENV} must be \"check\" or \"apply\".");
        trc::event!(
            Server(trc::ServerEvent::StartupError),
            Details = "Invalid legacy vacation conversion mode, aborting startup.",
        );
        return Some(ExitCode::FAILURE);
    };
    match (convert_legacy_vacation(server, mode).await, mode) {
        (Ok(()), LegacyVacationMode::Check) => Some(ExitCode::SUCCESS),
        (Ok(()), LegacyVacationMode::Apply) => None,
        (Err(_), _) => Some(ExitCode::FAILURE),
    }
}

/// Scans every account (`Check`), or scans and then converts (`Apply`).
/// Returns an error on any conflict or read failure; `Apply` writes nothing
/// unless the whole scan is clean.
pub async fn convert_legacy_vacation(server: &Server, mode: LegacyVacationMode) -> trc::Result<()> {
    let result = legacy_vacation_report(server, mode).await;
    match &result {
        Ok(report) => {
            for receipt in &report.conflicts {
                eprintln!("{receipt}");
            }
            let summary = report.summary(mode);
            println!("{summary}");
            trc::event!(
                Server(if report.conflicts.is_empty() {
                    trc::ServerEvent::Startup
                } else {
                    trc::ServerEvent::StartupError
                }),
                Details = "Legacy vacation conversion",
                Value = summary,
            );
        }
        Err(err) => {
            let account_id = err.value(trc::Key::AccountId).and_then(|v| v.to_uint());
            eprintln!(
                "legacy vacation {}: read failure on account {}",
                mode.as_str(),
                account_id.map_or_else(|| "unknown".to_string(), |id| id.to_string())
            );
            trc::event!(
                Server(trc::ServerEvent::StartupError),
                Details = "Legacy vacation conversion failed",
                AccountId = account_id,
            );
        }
    }
    match result {
        Ok(report) if report.conflicts.is_empty() => Ok(()),
        Ok(_) => Err(StoreEvent::UnexpectedError
            .into_err()
            .details("Legacy vacation conflicts")),
        Err(err) => Err(err),
    }
}

/// The scan and, in `Apply` with a clean scan, the conversion; the report is
/// fixed-format.
pub async fn legacy_vacation_report(
    server: &Server,
    mode: LegacyVacationMode,
) -> trc::Result<LegacyVacationReport> {
    let accounts = server
        .registry()
        .query::<RoaringBitmap>(RegistryQuery::new(ObjectType::Account))
        .await
        .caused_by(trc::location!())?;
    let mut report = LegacyVacationReport {
        accounts: accounts.len(),
        ..Default::default()
    };
    let mut candidates = Vec::new();
    for account_id in &accounts {
        match inspect(server, account_id)
            .await
            .map_err(|err| err.account_id(account_id))?
        {
            Inspection::Clean => {}
            Inspection::Conflict(receipt) => report.conflicts.push(receipt),
            Inspection::Candidate(_) => candidates.push(account_id),
        }
    }
    report.candidates = candidates.len() as u64;
    if mode == LegacyVacationMode::Check || !report.conflicts.is_empty() {
        return Ok(report);
    }
    for account_id in candidates {
        match convert_account(server, account_id)
            .await
            .map_err(|err| err.account_id(account_id))?
        {
            Converted::Done => report.converted += 1,
            Converted::Nothing => {}
            Converted::Conflict(receipt) => report.conflicts.push(receipt),
        }
    }
    Ok(report)
}

enum Converted {
    Done,
    Nothing,
    Conflict(LegacyVacationReceipt),
}

async fn convert_account(server: &Server, account_id: u32) -> trc::Result<Converted> {
    let changed_by = AccessToken::new_maybe_invalid(
        server
            .access_token(account_id)
            .await
            .caused_by(trc::location!())?,
    )
    .changed_by();
    for _ in 0..CONVERT_ATTEMPTS {
        let candidate = match inspect(server, account_id).await? {
            Inspection::Clean => return Ok(Converted::Nothing),
            Inspection::Conflict(receipt) => return Ok(Converted::Conflict(receipt)),
            Inspection::Candidate(candidate) => candidate,
        };
        let Candidate {
            document_id,
            archive,
            vacation,
            selection,
            mut state,
        } = *candidate;
        state.script.set_vacation(vacation.clone());
        let conversion = LegacyConversion {
            document_id,
            archive,
            selection,
        };
        match managed_script_convert(server, changed_by, account_id, state, conversion).await? {
            Ok(_) => {
                verify_converted(server, account_id, document_id, &vacation).await?;
                return Ok(Converted::Done);
            }
            Err(SaveError::Conflict) => continue,
            // The writer's message can quote the script: only the kind leaves.
            Err(SaveError::Invalid(_)) => {
                return Ok(Converted::Conflict(LegacyVacationReceipt {
                    account_id,
                    document_id,
                    kind: LegacyVacationConflict::Unrepresentable,
                }));
            }
        }
    }
    Err(StoreEvent::AssertValueFailed
        .into_err()
        .details("Concurrent changes kept the legacy vacation conversion from committing")
        .caused_by(trc::location!()))
}

async fn verify_converted(
    server: &Server,
    account_id: u32,
    document_id: u32,
    expected: &VacationResponse,
) -> trc::Result<()> {
    let legacy = server
        .store()
        .get_value::<Archive<ArchiveBytes>>(ValueKey::archive(
            account_id,
            Collection::SieveScript,
            document_id,
        ))
        .await
        .caused_by(trc::location!())?;
    let state = managed_state_stored(server, account_id).await?;
    if legacy.is_none() && state.script.vacation.as_ref() == Some(expected) {
        Ok(())
    } else {
        Err(StoreEvent::UnexpectedError
            .into_err()
            .details("The converted vacation response reads back differently")
            .caused_by(trc::location!()))
    }
}

enum Inspection {
    Clean,
    Conflict(LegacyVacationReceipt),
    Candidate(Box<Candidate>),
}

struct Candidate {
    document_id: u32,
    archive: Archive<ArchiveBytes>,
    vacation: VacationResponse,
    selection: Option<u32>,
    state: ManagedScriptState,
}

/// The read-only preflight of one account.
async fn inspect(server: &Server, account_id: u32) -> trc::Result<Inspection> {
    let document_ids = server
        .document_ids(account_id, Collection::SieveScript, SieveField::Name)
        .await
        .caused_by(trc::location!())?;
    let mut legacy = None;
    for document_id in document_ids.iter().filter(|id| *id != 0) {
        let Some(archive) = read_archive(server, account_id, document_id).await? else {
            continue;
        };
        let fields = legacy_fields(
            archive
                .unarchive::<SieveScript>()
                .caused_by(trc::location!())?,
        );
        if let Some(fields) = fields {
            if legacy.is_some() {
                return Ok(conflict(
                    account_id,
                    document_id,
                    LegacyVacationConflict::MultipleLegacy,
                ));
            }
            legacy = Some((document_id, archive, fields));
        }
    }
    let Some((document_id, archive, fields)) = legacy else {
        return Ok(Inspection::Clean);
    };
    let fail = |kind| Ok(conflict(account_id, document_id, kind));

    // The released writer found its script as the lowest-numbered one named
    // `vacation` (the name index is lowercase).
    let lookup = server
        .document_ids_matching(
            account_id,
            Collection::SieveScript,
            SieveField::Name,
            LEGACY_NAME.as_bytes(),
        )
        .await
        .caused_by(trc::location!())?
        .min();
    if lookup != Some(document_id) {
        return fail(LegacyVacationConflict::Repurposed);
    }

    let script = archive
        .unarchive::<SieveScript>()
        .caused_by(trc::location!())?;
    let Some(source) = server
        .get_blob(script.blob_hash.0.as_ref(), 0..usize::MAX)
        .await
        .caused_by(trc::location!())?
    else {
        return fail(LegacyVacationConflict::MissingSource);
    };
    if usize::try_from(script.size.to_native()).ok() != Some(source.len())
        || !legacy_source_matches(&fields, &source)
    {
        return fail(LegacyVacationConflict::SourceMismatch);
    }

    let selection = server
        .sieve_script_get_active_id(account_id)
        .await
        .caused_by(trc::location!())?;
    let is_enabled = selection == Some(document_id);
    let vacation = VacationResponse {
        is_enabled,
        from_date: fields.from_date,
        to_date: fields.to_date,
        subject: fields.subject,
        text_body: fields.text_body,
        html_body: fields.html_body,
    };

    let state = managed_state_stored(server, account_id).await?;
    if state.is_undecodable() {
        return fail(LegacyVacationConflict::UnreadableDestination);
    }
    if state.script.vacation.is_some() {
        return fail(LegacyVacationConflict::ExistingManagedVacation);
    }
    if !representable(server, account_id, &state.script, &vacation).await? {
        return fail(LegacyVacationConflict::Unrepresentable);
    }
    if is_enabled && state.script.runs_anything() {
        return fail(LegacyVacationConflict::DormantRules);
    }
    if let Some(active) = selection.filter(|id| *id != document_id && *id != 0)
        && let Some(kind) = walk_includes(server, account_id, active, document_id).await?
    {
        return fail(kind);
    }

    Ok(Inspection::Candidate(Box::new(Candidate {
        document_id,
        archive,
        vacation,
        selection,
        state,
    })))
}

fn conflict(account_id: u32, document_id: u32, kind: LegacyVacationConflict) -> Inspection {
    Inspection::Conflict(LegacyVacationReceipt {
        account_id,
        document_id,
        kind,
    })
}

async fn read_archive(
    server: &Server,
    account_id: u32,
    document_id: u32,
) -> trc::Result<Option<Archive<ArchiveBytes>>> {
    server
        .store()
        .get_value::<Archive<ArchiveBytes>>(ValueKey::archive(
            account_id,
            Collection::SieveScript,
            document_id,
        ))
        .await
        .caused_by(trc::location!())
}

/// The five settings survive the managed writer's canonical form, emit,
/// compile and decode unchanged, as the writer's own verification requires.
async fn representable(
    server: &Server,
    account_id: u32,
    current: &ManagedScript,
    vacation: &VacationResponse,
) -> trc::Result<bool> {
    let mut script = current.clone();
    script.set_vacation(vacation.clone());
    if script.vacation.as_ref() != Some(vacation) {
        return Ok(false);
    }
    let (_, text) = emit_managed(server, account_id, &script).await?;
    Ok(server
        .core
        .sieve
        .untrusted_compiler
        .compile(text.as_bytes())
        .ok()
        .is_some_and(|compiled| {
            script.verify(&compiled).is_ok()
                && ManagedScript::decode(&compiled)
                    .is_ok_and(|decoded| decoded.vacation.as_ref() == Some(vacation))
        }))
}

#[derive(Clone, Hash, PartialEq, Eq)]
enum Node {
    Personal(u32),
    Global(String),
}

/// Walks the includes reachable from the active script, resolved as the
/// runtime resolves them (personal: `managed` in any case is document 0,
/// any other name the lowest-numbered script of that lowercase name; global:
/// the configured untrusted scripts), with a visited set per namespace.
/// Optional and unresolved edges are followed when they resolve. The
/// conversion must not change what any reachable include resolves to.
async fn walk_includes(
    server: &Server,
    account_id: u32,
    active: u32,
    legacy: u32,
) -> trc::Result<Option<LegacyVacationConflict>> {
    let managed_exists = read_archive(server, account_id, 0).await?.is_some();
    let mut visited = HashSet::new();
    let mut stack = vec![Node::Personal(active)];
    while let Some(node) = stack.pop() {
        if !visited.insert(node.clone()) {
            continue;
        }
        let mut edges = Vec::new();
        let readable = match &node {
            Node::Personal(document_id) => {
                let Some(bytecode) = personal_bytecode(server, account_id, *document_id).await?
                else {
                    return Ok(Some(LegacyVacationConflict::UnsafeInclude));
                };
                Sieve::from_bytes(&bytecode)
                    .ok()
                    .is_some_and(|sieve| collect_includes(&sieve, &mut edges))
            }
            Node::Global(name) => server
                .core
                .sieve
                .untrusted_script(name)
                .is_some_and(|sieve| collect_includes(sieve, &mut edges)),
        };
        if !readable {
            return Ok(Some(LegacyVacationConflict::UnsafeInclude));
        }
        for edge in edges {
            match edge {
                Edge::Dynamic => return Ok(Some(LegacyVacationConflict::UnsafeInclude)),
                Edge::Global(name) => {
                    if server.core.sieve.untrusted_script(&name).is_some() {
                        stack.push(Node::Global(name));
                    }
                }
                Edge::Personal(name) if is_managed_script(&name) => {
                    if !managed_exists {
                        return Ok(Some(LegacyVacationConflict::IncludedManaged));
                    }
                }
                Edge::Personal(name) => {
                    let target = server
                        .document_ids_matching(
                            account_id,
                            Collection::SieveScript,
                            SieveField::Name,
                            name.to_lowercase().as_bytes(),
                        )
                        .await
                        .caused_by(trc::location!())?
                        .min();
                    match target {
                        Some(id) if id == legacy => {
                            return Ok(Some(LegacyVacationConflict::IncludedLegacy));
                        }
                        Some(id) => stack.push(Node::Personal(id)),
                        None => {}
                    }
                }
            }
        }
    }
    Ok(None)
}

enum Edge {
    Personal(String),
    Global(String),
    Dynamic,
}

fn collect_includes(sieve: &Sieve<'_>, edges: &mut Vec<Edge>) -> bool {
    for op in sieve.ops() {
        match op {
            Ok((_, Op::Include { global, name, .. })) => edges.push(match name {
                Value::Text(name) if global => Edge::Global(name.to_string()),
                Value::Text(name) => Edge::Personal(name.to_string()),
                _ => Edge::Dynamic,
            }),
            Ok(_) => {}
            Err(_) => return false,
        }
    }
    true
}

/// The script's bytecode without writing: the stored program when it loads,
/// otherwise a compilation of its source in memory.
async fn personal_bytecode(
    server: &Server,
    account_id: u32,
    document_id: u32,
) -> trc::Result<Option<Vec<u8>>> {
    let Some(archive) = read_archive(server, account_id, document_id).await? else {
        return Ok(None);
    };
    let script = archive
        .unarchive::<SieveScript>()
        .caused_by(trc::location!())?;
    if Sieve::from_bytes(script.script.as_ref()).is_ok() {
        return Ok(Some(script.script.to_vec()));
    }
    let Some(source) = server
        .get_blob(script.blob_hash.0.as_ref(), 0..usize::MAX)
        .await
        .caused_by(trc::location!())?
    else {
        return Ok(None);
    };
    Ok(server
        .core
        .sieve
        .untrusted_compiler
        .compile(&source)
        .ok()
        .map(|sieve| sieve.to_bytes()))
}

/// The archived legacy settings, kept by `sieve_script_recompile`.
pub(crate) fn legacy_fields(script: &ArchivedSieveScript) -> Option<LegacyFields> {
    script._vacation.as_ref().map(|v| LegacyFields {
        from_date: v.from_date.as_ref().map(|v| v.to_native()),
        to_date: v.to_date.as_ref().map(|v| v.to_native()),
        subject: v.subject.as_ref().map(|v| v.to_string()),
        text_body: v.text_body.as_ref().map(|v| v.to_string()),
        html_body: v.html_body.as_ref().map(|v| v.to_string()),
    })
}

/// The source the released writer emitted for these settings
/// (`adb417777`'s `crates/jmap/src/vacation/set.rs::build_script`), with a
/// fresh MIME boundary when the response has an HTML part.
pub(crate) fn legacy_source(fields: &LegacyFields) -> Vec<u8> {
    let mut script = Vec::with_capacity(1024);
    script.extend_from_slice(b"require [\"vacation\", \"relational\", \"date\"];\r\n\r\n");
    let mut num_blocks = 0;
    for (relation, date) in [("ge", fields.from_date), ("le", fields.to_date)] {
        if let Some(value) = date {
            script.extend_from_slice(b"if currentdate :value \"");
            script.extend_from_slice(relation.as_bytes());
            script.extend_from_slice(b"\" \"iso8601\" \"");
            script.extend_from_slice(UTCDate::from(value).to_string().as_bytes());
            script.extend_from_slice(b"\" {\r\n");
            num_blocks += 1;
        }
    }
    script.extend_from_slice(b"vacation :mime ");
    if let Some(value) = &fields.subject {
        script.extend_from_slice(b":subject \"");
        for &ch in value.as_bytes() {
            match ch {
                b'\\' | b'"' => script.push(b'\\'),
                b'\r' | b'\n' => continue,
                _ => (),
            }
            script.push(ch);
        }
        script.extend_from_slice(b"\" ");
    }
    let html_body = fields.html_body.as_deref().map(Cow::from);
    let text_body = match (&html_body, &fields.text_body) {
        (_, Some(text)) => Some(Cow::from(text.as_str())),
        (Some(html), None) => Some(Cow::from(html::legacy_html_to_text(html))),
        (None, None) => Some(Cow::from("I am away.")),
    };
    let mut builder = MessageBuilder::new();
    if let Some(html_body) = html_body {
        builder = builder.html_body(html_body);
    }
    if let Some(text_body) = text_body {
        builder = builder.text_body(text_body);
    }
    let mut message_body = Vec::with_capacity(256);
    builder.write_body(&mut message_body).ok();
    script.push(b'"');
    for ch in message_body {
        if ch == b'\\' || ch == b'"' {
            script.push(b'\\');
        }
        script.push(ch);
    }
    script.extend_from_slice(b"\";\r\n");
    for _ in 0..num_blocks {
        script.extend_from_slice(b"}\r\n");
    }
    script
}

const BOUNDARY_PARAM: &[u8] = b"boundary=\\\"";

/// Whether `stored` is the released writer's source for `fields`, exactly,
/// except that a multipart response keeps its original boundary, which must
/// be a well-formed generated boundary and appear at the generated
/// positions only.
pub(crate) fn legacy_source_matches(fields: &LegacyFields, stored: &[u8]) -> bool {
    if fields.html_body.is_none() {
        return legacy_source(fields) == stored;
    }
    for _ in 0..8 {
        let expected = legacy_source(fields);
        let Some(generated) = generated_boundary(&expected) else {
            return false;
        };
        let positions = occurrences(&expected, generated);
        if positions.len() != 4 {
            continue;
        }
        let start = positions[0];
        if stored.get(..start) != expected.get(..start) {
            return false;
        }
        let run = boundary_run(stored.get(start..).unwrap_or_default());
        let original = &stored[start..start + run];
        if !is_generated_boundary(original) {
            return false;
        }
        let mut rebuilt = Vec::with_capacity(stored.len());
        let mut at = 0;
        for position in positions {
            rebuilt.extend_from_slice(&expected[at..position]);
            rebuilt.extend_from_slice(original);
            at = position + generated.len();
        }
        rebuilt.extend_from_slice(&expected[at..]);
        return rebuilt == stored;
    }
    false
}

fn generated_boundary(script: &[u8]) -> Option<&[u8]> {
    let start = script
        .windows(BOUNDARY_PARAM.len())
        .position(|window| window == BOUNDARY_PARAM)?
        + BOUNDARY_PARAM.len();
    let run = boundary_run(&script[start..]);
    (run > 0).then(|| &script[start..start + run])
}

fn boundary_run(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .take_while(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(*b) || **b == b'_')
        .count()
}

fn occurrences(haystack: &[u8], needle: &[u8]) -> Vec<usize> {
    let mut positions = Vec::new();
    let mut at = 0;
    while let Some(found) = haystack
        .get(at..)
        .and_then(|rest| rest.windows(needle.len()).position(|w| w == needle))
    {
        positions.push(at + found);
        at += found + needle.len();
    }
    positions
}

/// mail-builder 2.0.1's boundary: three lowercase hexadecimal fields of one
/// to sixteen digits without leading zeros, joined by `_`.
fn is_generated_boundary(boundary: &[u8]) -> bool {
    let fields = boundary.split(|b| *b == b'_').collect::<Vec<_>>();
    fields.len() == 3
        && fields.iter().all(|field| {
            (1..=16).contains(&field.len())
                && field
                    .iter()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
                && (field.len() == 1 || field[0] != b'0')
        })
}

/// Runs before the conversion's commit: the conversion is one transaction.
pub(crate) async fn before_commit(batch: &BatchBuilder, account_id: u32) -> trc::Result<()> {
    if batch.has_commit_points() {
        return Err(StoreEvent::UnexpectedError
            .into_err()
            .account_id(account_id)
            .details("The legacy vacation conversion does not fit one transaction")
            .caused_by(trc::location!()));
    }
    #[cfg(feature = "test_mode")]
    test_hooks::before_commit(account_id).await?;
    Ok(())
}

/// Appends the legacy script's deletion, from the archive the preflight
/// observed (its assertion), to the conversion's batch, without a commit
/// point.
pub(crate) async fn retire_legacy(
    server: &Server,
    batch: &mut BatchBuilder,
    changed_by: common::auth::ChangedBy,
    account_id: u32,
    conversion: &LegacyConversion,
) -> trc::Result<()> {
    let script = conversion
        .archive
        .to_unarchived::<SieveScript>()
        .caused_by(trc::location!())?;
    sieve_script_delete_ops(
        server,
        account_id,
        conversion.document_id,
        script,
        changed_by,
        batch,
    )
    .await
}

/// Test-mode hooks (absent from the shipping build), keyed by account id
/// and one-shot: `COMMIT_PAUSE` holds a conversion after its batch is built
/// and before its commit, so a test can race an edit; `COMMIT_FAIL_ONCE`
/// fails it there, as an interruption before the commit would.
#[cfg(feature = "test_mode")]
pub mod test_hooks {
    use std::sync::{Arc, Mutex};
    use tokio::sync::Notify;

    pub struct Pause {
        pub account_id: u32,
        pub arrived: Notify,
        pub release: Notify,
    }

    impl Pause {
        pub fn new(account_id: u32) -> Arc<Self> {
            Arc::new(Pause {
                account_id,
                arrived: Notify::new(),
                release: Notify::new(),
            })
        }
    }

    pub static COMMIT_PAUSE: Mutex<Option<Arc<Pause>>> = Mutex::new(None);
    pub static COMMIT_FAIL_ONCE: Mutex<Option<u32>> = Mutex::new(None);

    pub fn set_commit_pause(pause: Option<Arc<Pause>>) {
        *COMMIT_PAUSE.lock().unwrap_or_else(|e| e.into_inner()) = pause;
    }

    pub fn set_commit_fail_once(account_id: Option<u32>) {
        *COMMIT_FAIL_ONCE.lock().unwrap_or_else(|e| e.into_inner()) = account_id;
    }

    pub(super) async fn before_commit(account_id: u32) -> trc::Result<()> {
        let pause = {
            let mut slot = COMMIT_PAUSE.lock().unwrap_or_else(|e| e.into_inner());
            if slot.as_ref().is_some_and(|p| p.account_id == account_id) {
                slot.take()
            } else {
                None
            }
        };
        if let Some(pause) = pause {
            pause.arrived.notify_one();
            pause.release.notified().await;
        }
        let fail = {
            let mut slot = COMMIT_FAIL_ONCE.lock().unwrap_or_else(|e| e.into_inner());
            if *slot == Some(account_id) {
                slot.take().is_some()
            } else {
                false
            }
        };
        if fail {
            return Err(trc::StoreEvent::UnexpectedError
                .into_err()
                .details("Injected failure before the legacy vacation commit"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CASES: &str =
        include_str!("../../../../tests/resources/jmap/sieve/upgrade-vacation/cases.json");

    fn golden(name: &str) -> Vec<u8> {
        let path = format!(
            "{}/../../tests/resources/jmap/sieve/upgrade-vacation/{name}.sieve",
            env!("CARGO_MANIFEST_DIR")
        );
        std::fs::read(path).unwrap()
    }

    fn fields(name: &str) -> LegacyFields {
        let cases: serde_json::Value = serde_json::from_str(CASES).unwrap();
        let case = cases["cases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|case| case["case"] == name)
            .unwrap();
        let v = &case["vacationResponse"];
        let date = |key: &str| {
            v[key]
                .as_str()
                .map(|s| u64::try_from(s.parse::<UTCDate>().unwrap().timestamp()).unwrap())
        };
        let text = |key: &str| v[key].as_str().map(str::to_string);
        LegacyFields {
            from_date: date("fromDate"),
            to_date: date("toDate"),
            subject: text("subject"),
            text_body: text("textBody"),
            html_body: text("htmlBody"),
        }
    }

    #[test]
    fn upgrade_legacy_vacation_source() {
        for name in [
            "default",
            "dates",
            "subject-escaped",
            "text-only",
            "html-only",
            "multipart",
            "absent-bodies",
            "subject-linebreak",
            "disabled",
        ] {
            let fields = fields(name);
            let stored = golden(name);
            assert!(legacy_source_matches(&fields, &stored), "{name}: golden");

            // Any one-byte edit is refused.
            for at in [0, stored.len() / 3, stored.len() / 2, stored.len() - 3] {
                let mut edited = stored.clone();
                edited[at] ^= 0x01;
                assert!(
                    !legacy_source_matches(&fields, &edited),
                    "{name}: edit at {at}"
                );
            }
            let mut longer = stored.clone();
            longer.push(b'\n');
            assert!(!legacy_source_matches(&fields, &longer), "{name}: appended");

            // Other settings never match.
            let mut other = fields.clone();
            other.subject = Some("Other".into());
            assert!(
                !legacy_source_matches(&other, &stored),
                "{name}: other subject"
            );
        }

        for name in ["html-only", "multipart"] {
            let fields = fields(name);
            let stored = golden(name);
            let original = generated_boundary(&stored).unwrap().to_vec();
            let positions = occurrences(&stored, &original);
            assert_eq!(positions.len(), 4, "{name}");
            let third = original.iter().rposition(|b| *b == b'_').unwrap() + 1;
            let mut substitute = original.clone();
            let last = substitute.len() - 1;
            substitute[last] = if substitute[last] == b'7' { b'8' } else { b'7' };
            let substitute = substitute.as_slice();

            // A boundary substituted at one generated position only.
            for position in &positions {
                let mut edited = stored.clone();
                edited[*position..*position + original.len()].copy_from_slice(substitute);
                assert!(
                    !legacy_source_matches(&fields, &edited),
                    "{name}: at {position}"
                );
            }
            // The same well-formed boundary at every generated position is
            // the writer's own output with another boundary.
            let mut all = stored.clone();
            for position in &positions {
                all[*position..*position + original.len()].copy_from_slice(substitute);
            }
            assert!(
                legacy_source_matches(&fields, &all),
                "{name}: whole substitution"
            );
            // A malformed boundary is refused even when consistent.
            let mut upper = original.clone();
            upper[third] = b'C';
            let mut leading_zero = original.clone();
            leading_zero[third] = b'0';
            let mut two_fields = original.clone();
            two_fields[third - 1] = b'a';
            for bad in [upper, leading_zero, two_fields] {
                let mut malformed = stored.clone();
                for position in &positions {
                    malformed[*position..*position + original.len()].copy_from_slice(&bad);
                }
                assert!(
                    !legacy_source_matches(&fields, &malformed),
                    "{name}: malformed"
                );
            }
            // The boundary inserted somewhere else in the body.
            let mut inserted = stored.clone();
            let body = positions[1]
                + stored[positions[1]..]
                    .windows(4)
                    .position(|w| w == b"\r\n\r\n")
                    .unwrap()
                + 4;
            inserted.splice(body..body, original.iter().copied());
            assert!(
                !legacy_source_matches(&fields, &inserted),
                "{name}: inserted"
            );
        }
    }
}
