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

use super::VacationResponse as LegacyFields;
use common::Server;
#[cfg(test)]
use jmap_proto::types::date::UTCDate;
use std::fmt;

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

/// Red-commit stub: the scan finds nothing.
pub async fn legacy_vacation_report(
    _server: &Server,
    _mode: LegacyVacationMode,
) -> trc::Result<LegacyVacationReport> {
    Ok(LegacyVacationReport::default())
}

/// Red-commit stub: the conversion does nothing.
pub async fn convert_legacy_vacation(server: &Server, mode: LegacyVacationMode) -> trc::Result<()> {
    let report = legacy_vacation_report(server, mode).await?;
    let _ = report.summary(mode);
    let _ = (CONVERT_ATTEMPTS, LEGACY_NAME);
    Ok(())
}

/// Red-commit stub: no source matches.
#[allow(dead_code)]
pub(crate) fn legacy_source_matches(_fields: &LegacyFields, _stored: &[u8]) -> bool {
    false
}

#[cfg(test)]
fn generated_boundary(_script: &[u8]) -> Option<&[u8]> {
    None
}

#[cfg(test)]
fn occurrences(_haystack: &[u8], _needle: &[u8]) -> Vec<usize> {
    Vec::new()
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

    #[allow(dead_code)]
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
