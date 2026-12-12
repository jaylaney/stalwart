/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! The 1.2.3 upgrade (design, "Delivery, rules and blobs", MDN row):
//! `MDN/send` and `MDN/parse` read message bytes outside the unsealing
//! reader, so neither is served to a protected caller or for a protected
//! account, pending (setup token issued) or enrolled. The whole method
//! answers `forbidden`; a parse source that names a protected account is
//! listed in `notFound` before any byte of it is read.

use common::{Server, auth::AccessToken};
use types::{blob::BlobId, id::Id};

/// The caller's own account is checked before upstream's membership or
/// access check, so a protected caller learns nothing about the target;
/// the request account after it, so no other caller learns whether an
/// account it cannot reach is protected.
pub(crate) async fn za_mdn_refuse_caller(
    server: &Server,
    access_token: &AccessToken,
) -> trc::Result<()> {
    if server
        .za_is_protected_account(access_token.account_id())
        .await?
    {
        Err(forbidden())
    } else {
        Ok(())
    }
}

/// The request account's check is skipped when it is the caller's own: the
/// caller check has just answered the same predicate for the same id.
pub(crate) async fn za_mdn_refuse_account(
    server: &Server,
    access_token: &AccessToken,
    account_id: Id,
) -> trc::Result<()> {
    let account_id = account_id.document_id();
    if account_id != access_token.account_id() && server.za_is_protected_account(account_id).await?
    {
        Err(forbidden())
    } else {
        Ok(())
    }
}

/// Whether a parse source names a protected account: its blob class's
/// account, looked up once per account. A class without an account (the
/// superuser class, a queue-issued id) is left to upstream's access check.
pub(crate) async fn za_mdn_source_protected(
    server: &Server,
    blob_id: &BlobId,
    seen: &mut Vec<(u32, bool)>,
) -> trc::Result<bool> {
    let account_id = blob_id.class.account_id();
    if account_id == u32::MAX {
        return Ok(false);
    }
    if let Some((_, protected)) = seen.iter().find(|(id, _)| *id == account_id) {
        return Ok(*protected);
    }
    let protected = server.za_is_protected_account(account_id).await?;
    seen.push((account_id, protected));
    Ok(protected)
}

fn forbidden() -> trc::Error {
    trc::JmapEvent::Forbidden
        .into_err()
        .details("MDN is not available for zero-access accounts.")
}
