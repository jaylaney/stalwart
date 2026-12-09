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
use registry::{
    schema::{
        prelude::{Object, ObjectInner, ObjectType},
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

/// Whether `account_id`'s working hours are deferred: an enrolled or pending
/// key account, read fresh (`za_is_protected_account`).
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
/// owner as ordinary loses to setup-token issuance. On a lost assertion the
/// protected state is read again: a protected owner answers `NotSupported`
/// (which a stored `CalendarSettings` write never otherwise produces, and
/// both writers map to the policy refusal); otherwise the error is upstream's
/// own revision conflict and propagates unchanged.
///
/// Invariant 9 exception: this applies to every account, ordinary ones
/// included, at the cost of one assertion read per commit chunk of the
/// working-hours writer.
pub(super) async fn za_commit_working_hours(
    server: &Server,
    account_id: u32,
    write: RegistryWrite<'_>,
) -> trc::Result<RegistryWriteResult> {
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
            if err.is_assertion_failure() && server.za_is_protected_account(account_id).await? =>
        {
            Ok(RegistryWriteResult::NotSupported)
        }
        result => result,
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
