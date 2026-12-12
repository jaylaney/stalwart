/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! Decision B5 (the 1.2.3 upgrade): a recipient's Sieve `reject` or
//! `ereject` reason is chosen by its script and can quote the message
//! (`${header.subject}`). For a protected recipient (pending or enrolled)
//! the delivery error's trace carries `[redacted]` in place of the reason;
//! the reason still reaches the sender in the SMTP answer or the bounce.

use common::Server;

/// The delivery error of `account_id`, its reason redacted when the
/// account is protected or its state cannot be read (fail closed).
pub async fn za_redact_rejection(server: &Server, account_id: u32, err: trc::Error) -> trc::Error {
    if !matches!(
        err.as_ref(),
        trc::EventType::MessageIngest(trc::MessageIngestEvent::Error)
    ) {
        return err;
    }
    match server.za_is_protected_account(account_id).await {
        Ok(false) => err,
        _ => err.redact(&[trc::Key::Reason, trc::Key::Details]),
    }
}
