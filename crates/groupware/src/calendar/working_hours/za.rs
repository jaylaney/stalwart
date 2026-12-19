/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! Upgrade design, "Calendars, availability and side effects": a protected
//! account's working hours are deferred. Its writes are refused, the one
//! commit both writers share is fenced on the owner's vault absence, and its
//! saved hours are withheld from every read.

use common::{Server, auth::AccountCache};
use jmap_proto::error::set::SetError;
use registry::{
    schema::{
        prelude::{Object, ObjectInner, ObjectType, Property},
        structs::WorkingHours,
    },
    types::id::ObjectId,
};
use store::registry::write::{RegistryWrite, RegistryWriteResult};
use trc::AddContext;
use types::{collection::Collection, field::PrincipalField, id::Id};

/// The refusal both writers answer for a protected owner: JMAP `forbidden`
/// with this description, DAV 403. It names no working-hours content.
pub const ZA_WORKING_HOURS_REFUSED: &str =
    "Working hours are unavailable for zero-access accounts.";

/// The policy outcome of the shared working-hours commit: the fenced write
/// lost its vault-absence assertion and the owner reads protected (setup
/// won). It travels beside upstream's `RegistryWriteResult`, never inside
/// it, so every upstream result keeps upstream's meaning on both writers
/// (the shape of Task 2's `save_registry_object`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZaWorkingHoursRefused;

/// What `WorkingHoursHandler::write_calendar_settings` answers: upstream's
/// registry result, or the policy refusal.
pub type ZaWorkingHoursWrite = Result<RegistryWriteResult, ZaWorkingHoursRefused>;

/// The JMAP form of the refusal: `forbidden` with `ZA_WORKING_HOURS_REFUSED`.
pub fn za_working_hours_forbidden() -> SetError<Property> {
    SetError::forbidden().with_description(ZA_WORKING_HOURS_REFUSED)
}

/// Whether `account_id`'s working hours are deferred: an enrolled or pending
/// key account, read fresh (`za_is_protected_account`).
///
/// Invariant 9 cost, for every account: both writers call this on every
/// write and every no-op that reaches it (`x:CalendarSettings/set` after its
/// patch and schedule validation, the DAV `calendar-availability` PROPPATCH
/// after the handler's validation). It is a fresh read of the owner's vault
/// key and, when no vault record exists (every ordinary account), an
/// uncached Account registry read.
pub async fn za_working_hours_refused(server: &Server, account_id: u32) -> trc::Result<bool> {
    server.za_is_protected_account(account_id).await
}

/// Whether a read of `account`'s working hours is withheld: a key account
/// (enrolled or pending with its marker), from the cached classification,
/// so an ordinary account's read costs no store access.
pub fn za_working_hours_withheld(account: &AccountCache) -> bool {
    account.is_key_account()
}

/// The working-hours registry commit of `account_id`, shared by the DAV
/// `calendar-availability` PROPPATCH and `x:CalendarSettings/set`. The batch
/// asserts the owner's vault record is absent, so a write that classified the
/// owner as ordinary loses to setup-token issuance.
///
/// On a lost assertion the protected state is read again, and the write ends
/// one of three ways:
/// - the owner now reads protected (a vault record, pending or enrolled, or
///   the marker): `Err(ZaWorkingHoursRefused)`, which JMAP answers
///   `forbidden` and DAV 403, with nothing stored;
/// - the owner reads ordinary: the assertion error propagates unchanged. It
///   is either upstream's own revision conflict (a stale revision on update,
///   or a concurrent first insert), or a vault assertion lost to a pending
///   record that was withdrawn before the re-read (issuance aborted on
///   another blocker, `za_abort_written_issuance`). Both take upstream's
///   revision-conflict surface: DAV replays the whole request within its
///   retry limit, and JMAP fails the method with a server error;
/// - the re-read itself fails: its store error replaces the assertion error,
///   so DAV does not replay and JMAP fails the method.
///
/// Invariant 9 exception, for every account, ordinary ones included: one
/// vault-absence assertion read per commit chunk of the working-hours
/// registry write (it is one chunk), plus the classification above on a lost
/// assertion. Each write and no-op also pays `za_working_hours_refused`
/// before it gets here.
pub(super) async fn za_commit_working_hours(
    server: &Server,
    account_id: u32,
    write: RegistryWrite<'_>,
) -> trc::Result<ZaWorkingHoursWrite> {
    let vault_absence = (
        account_id,
        Collection::Principal,
        0,
        PrincipalField::ZeroAccessVault.into(),
    );
    #[cfg(feature = "test_mode")]
    common::za::test_hooks::working_hours_commit_pause_point(account_id).await;
    match server.registry().write_fenced(write, &vault_absence).await {
        Err(err)
            if err.is_assertion_failure()
                && server
                    .za_is_protected_account(account_id)
                    .await
                    .caused_by(trc::location!())? =>
        {
            Ok(Err(ZaWorkingHoursRefused))
        }
        result => result.map(Ok),
    }
}

/// `za_working_hours_withheld` by account id, for a reader that holds no
/// cached account: the cached classification (`za_is_key_account`).
pub async fn za_working_hours_withheld_id(server: &Server, account_id: u32) -> trc::Result<bool> {
    server.za_is_key_account(account_id).await
}

/// Setup's working-hours blocker: whether `account_id` holds saved private
/// working hours, any `CalendarSettings` record whose `working_hours` is not
/// the default value (disabled slots and an explicit time zone count; a
/// default record does not). Reads the stored record fresh.
pub async fn za_has_working_hours(server: &Server, account_id: u32) -> trc::Result<bool> {
    Ok(
        match server
            .registry()
            .get_fresh(ObjectId::new(
                ObjectType::CalendarSettings,
                Id::from(account_id),
            ))
            .await
            .caused_by(trc::location!())?
        {
            Some(Object {
                inner: ObjectInner::CalendarSettings(settings),
                ..
            }) => settings.working_hours != WorkingHours::default(),
            _ => false,
        },
    )
}
