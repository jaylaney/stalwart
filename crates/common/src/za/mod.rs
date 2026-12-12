/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! Zero-access helpers shared by the request paths and the background
//! services: the UID creation lease (invitations spec 6.3), the mail login
//! gate, the mail protocols' fixed client texts and trace details (mail
//! spec 4, 8, 10), release 5's iMIP submission seam (iMIP spec 5.3: the
//! submitter `services` registers and `za_imip_submit`) and, in test builds,
//! the pause and failure hooks of spec 11. Calendar methods have a fixed
//! keyless refusal (release 6 spec 6.1).

pub mod calendar;
pub mod imip;
pub mod lease;
pub mod mail;
pub mod metadata;
pub mod renewal;
pub mod search;
pub mod tokens;

#[cfg(test)]
mod encoding_tests;

#[cfg(feature = "test_mode")]
pub mod test_hooks;

/// Mail spec 4: the client text of a mail login refused because it yields
/// no session keys for a key account (OAuth Bearer, API key, master user).
pub const ZA_MAIL_LOGIN_REFUSED: &str =
    "Zero-access accounts log in to mail with the password or an app password.";
/// Mail spec 10: the client text of a content read refused for a token that
/// holds no keys for the key account.
pub const ZA_MAIL_KEYLESS: &str =
    "Mail in this account is encrypted at rest and is not available to this session.";
/// Release 6 spec 6.1: the client text of a calendar method refused for a
/// token that holds no keys for the key account.
pub const ZA_CALENDAR_KEYLESS: &str =
    "Calendars in this account are encrypted at rest and are not available to this session.";
/// Mail spec 8: the client text of a content search refused on a key account.
pub const ZA_MAIL_SEARCH_REFUSED: &str = "Mail in this account is encrypted at rest; the server cannot search message content. Search your local copy instead.";
/// Search spec 7.4: the client text when keyed content search is unavailable.
pub const ZA_MAIL_SEARCH_UNAVAILABLE: &str =
    "Search for this account is not available right now; try again shortly.";
/// Mail spec 10: the client text of a sealed message that does not open.
pub const ZA_MAIL_UNREADABLE: &str = "Message could not be read.";
/// Mail spec 4: the trace details of the refused keyless mail login.
pub const ZA_TRACE_MAIL_LOGIN: &str = "zero-access: mail login without session keys";
/// Mail spec 4, 10: the trace details of a content read refused without keys.
pub const ZA_TRACE_MAIL_KEYLESS: &str = "zero-access: mail access without session keys";
/// Mail spec 6.3, 9: the trace details of a message or blob copy refused
/// because one side is a key account.
pub const ZA_TRACE_MAIL_COPY: &str = "zero-access: mail copy across accounts";
/// Mail spec 6.3, 9: the trace details of a share refused on a key
/// account's mailbox.
pub const ZA_TRACE_MAIL_SHARING: &str = "zero-access: sharing refused on a key account's mailbox";

/// JMAP changes pause after the first retained-bound check.
pub async fn search_page_pause_point(account_id: u32) {
    #[cfg(feature = "test_mode")]
    test_hooks::search_page_pause_point(account_id).await;
    #[cfg(not(feature = "test_mode"))]
    let _ = account_id;
}

/// Key pinning spec 6.4: `contacts/pin`'s pause point after its last event
/// commit, before the step 5 retirement (`test_hooks::REDELIVER_CLEANUP_PAUSE`).
/// The HTTP crate calls it from its own test builds; it pauses only when
/// this crate is built with `test_mode` and is a no-op otherwise, so the
/// HTTP crate's test build does not need this crate's test mode (which
/// does not build without `enterprise`).
pub async fn redeliver_cleanup_pause_point(account_id: u32) {
    #[cfg(feature = "test_mode")]
    test_hooks::redeliver_cleanup_pause_point(account_id).await;
    #[cfg(not(feature = "test_mode"))]
    let _ = account_id;
}

/// Key pinning spec 6.4: whether `contacts/pin`'s step 5 retirement must
/// fail now (`test_hooks::PIN_WRITE_FAIL_ONCE`, cleared when taken); a
/// forwarder for the HTTP crate's test builds, as above, always `false`
/// unless this crate is built with `test_mode`.
pub fn take_pin_write_fail(account_id: u32) -> bool {
    #[cfg(feature = "test_mode")]
    {
        test_hooks::take_pin_write_fail(account_id)
    }
    #[cfg(not(feature = "test_mode"))]
    {
        let _ = account_id;
        false
    }
}

/// Key pinning spec 6.4: the test-mode override of `contacts/pin`'s batch
/// (`test_hooks::set_redeliver_batch_override`); a forwarder for the HTTP
/// crate's test builds, as above, always `None` unless this crate is built
/// with `test_mode`.
pub fn redeliver_batch_override() -> Option<usize> {
    #[cfg(feature = "test_mode")]
    {
        test_hooks::redeliver_batch_override()
    }
    #[cfg(not(feature = "test_mode"))]
    {
        None
    }
}

/// Mail spec 6.1: the provisioning fence's pause points
/// (`test_hooks::{INGEST_PAUSE, COPY_PAUSE, SETUP_TOKEN_PAUSE}`);
/// forwarders for the email and HTTP crates' test builds, as above, no-ops
/// unless this crate is built with `test_mode`.
pub async fn ingest_pause_point(account_id: u32) {
    #[cfg(feature = "test_mode")]
    test_hooks::ingest_pause_point(account_id).await;
    #[cfg(not(feature = "test_mode"))]
    let _ = account_id;
}

pub async fn copy_pause_point(to_account_id: u32) {
    #[cfg(feature = "test_mode")]
    test_hooks::copy_pause_point(to_account_id).await;
    #[cfg(not(feature = "test_mode"))]
    let _ = to_account_id;
}

pub async fn setup_token_pause_point(account_id: u32) {
    #[cfg(feature = "test_mode")]
    test_hooks::setup_token_pause_point(account_id).await;
    #[cfg(not(feature = "test_mode"))]
    let _ = account_id;
}

pub async fn setup_token_account_pause_point(account_id: u32) {
    #[cfg(feature = "test_mode")]
    test_hooks::setup_token_account_pause_point(account_id).await;
    #[cfg(not(feature = "test_mode"))]
    let _ = account_id;
}

pub async fn setup_token_withdraw_pause_point(account_id: u32) {
    #[cfg(feature = "test_mode")]
    test_hooks::setup_token_withdraw_pause_point(account_id).await;
    #[cfg(not(feature = "test_mode"))]
    let _ = account_id;
}

pub async fn setup_token_marker_pause_point(account_id: u32) {
    #[cfg(feature = "test_mode")]
    test_hooks::setup_token_marker_pause_point(account_id).await;
    #[cfg(not(feature = "test_mode"))]
    let _ = account_id;
}

pub async fn passkey_login_pause_point(account_id: u32) {
    #[cfg(feature = "test_mode")]
    test_hooks::passkey_login_pause_point(account_id).await;
    #[cfg(not(feature = "test_mode"))]
    let _ = account_id;
}

/// Mail ruling R55: the training sample's pause point
/// (`test_hooks::TRAIN_PAUSE`); a forwarder for the email crate's test
/// builds, as above.
pub async fn train_pause_point(account_id: u32) {
    #[cfg(feature = "test_mode")]
    test_hooks::train_pause_point(account_id).await;
    #[cfg(not(feature = "test_mode"))]
    let _ = account_id;
}

/// Mail spec 6.1: whether `setup-token` must answer as on PostgreSQL or
/// MySQL (`test_hooks::FORCE_SQL_STORE`); a forwarder as above, always
/// `false` unless this crate is built with `test_mode`.
pub fn force_sql_store() -> bool {
    #[cfg(feature = "test_mode")]
    {
        test_hooks::force_sql_store()
    }
    #[cfg(not(feature = "test_mode"))]
    {
        false
    }
}

/// Sharing test seams for HTTP builds; no-ops unless common's test hooks are enabled.
pub async fn share_pin_mark_pause_point(account_id: u32) {
    #[cfg(feature = "test_mode")]
    test_hooks::share_pin_mark_pause_point(account_id).await;
    #[cfg(not(feature = "test_mode"))]
    let _ = account_id;
}
pub async fn share_conflict_pause_point(account_id: u32) {
    #[cfg(feature = "test_mode")]
    test_hooks::share_conflict_pause_point(account_id).await;
    #[cfg(not(feature = "test_mode"))]
    let _ = account_id;
}

/// Sharing review observations and listing pauses for standalone HTTP test builds.
/// Like the other HTTP forwarders, these are no-ops without common's test mode.
pub fn record_share_conversion_loss(account_id: u32) {
    #[cfg(feature = "test_mode")]
    test_hooks::record_share_conversion_loss(account_id);
    #[cfg(not(feature = "test_mode"))]
    let _ = account_id;
}
pub async fn share_list_own_pause_point(account_id: u32) {
    #[cfg(feature = "test_mode")]
    test_hooks::share_list_own_pause_point(account_id).await;
    #[cfg(not(feature = "test_mode"))]
    let _ = account_id;
}
pub async fn share_list_foreign_pause_point(account_id: u32) {
    #[cfg(feature = "test_mode")]
    test_hooks::share_list_foreign_pause_point(account_id).await;
    #[cfg(not(feature = "test_mode"))]
    let _ = account_id;
}
