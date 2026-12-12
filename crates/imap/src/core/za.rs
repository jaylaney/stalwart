/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! Mail spec 6.3, ruling R34: a key account's mailboxes are listed only in
//! its own sessions. A token cached before the account was provisioned, or
//! one routed through a group's grant, still names the account among its
//! shared accounts; the session's list leaves it out at every sync.

use super::{MailboxChange, MailboxSync, Session, SessionData, State};
use common::{auth::AccessToken, network::SessionStream};
use imap_proto::protocol::MailboxObjectId;
use std::sync::atomic::Ordering;
use tokio::io::AsyncWriteExt;
use trc::AddContext;

impl<T: SessionStream> SessionData<T> {
    /// Drops every foreign key account (`za_foreign_key_account`) from the
    /// session's list, its mailboxes reported as deleted in `changes` (as
    /// upstream reports an account whose grant is gone). The
    /// session's own account stays listed (the list's first entry), an
    /// impersonated key account included: every use of its mailboxes is
    /// refused (ruling R35).
    pub(crate) async fn za_unlist_key_accounts(
        &self,
        access_token: &AccessToken,
        changes: &mut Option<MailboxSync>,
    ) -> trc::Result<()> {
        let listed = self
            .mailboxes
            .lock()
            .iter()
            .map(|account| account.account_id)
            .filter(|account_id| *account_id != self.account_id)
            .collect::<Vec<_>>();
        for account_id in listed {
            if self
                .server
                .za_foreign_key_account(access_token, account_id)
                .await
                .caused_by(trc::location!())?
            {
                let mut mailboxes = self.mailboxes.lock();
                if let Some(pos) = mailboxes
                    .iter()
                    .position(|account| account.account_id == account_id)
                {
                    let account = mailboxes.remove(pos);
                    if let Some(changes) = changes {
                        changes
                            .deleted
                            .extend(account.names.into_iter().map(|entry| MailboxChange {
                                account_id,
                                name: entry.name,
                                objectid: MailboxObjectId::Empty,
                            }));
                    }
                }
            }
        }
        Ok(())
    }
}

impl<T: SessionStream> SessionData<T> {
    /// Task 5 fix wave 2, F2: ends a session whose key-account renewal an
    /// operation's own refresh (`refresh_access_token`) refused, as a
    /// refusal at the access check ends one. The operation may run outside
    /// the client loop, and its error is written by
    /// `SessionData::write_error`, which never closes the session; so the
    /// BYE is followed by the write half's shutdown (the connection ends
    /// for the client), and `za_refused` refuses every later command at the
    /// access check (`za_assert_not_refused`), whose security error closes
    /// the session and so releases its keys.
    pub(crate) async fn za_end_refused(&self, err: trc::Error) -> trc::Error {
        if !self.za_refused.swap(true, Ordering::SeqCst) {
            let mut stream_tx = self.stream_tx.lock().await;
            self.write_bytes_to(&mut stream_tx, super::SESSION_REVOKED_BYE)
                .await
                .ok();
            stream_tx.shutdown().await.ok();
        }
        trc::SecurityEvent::Unauthorized
            .into_err()
            .account_id(self.account_id)
            .caused_by(err)
    }

    /// The access check's refusal of a session `za_end_refused` ended.
    pub(crate) fn za_assert_not_refused(&self) -> trc::Result<()> {
        if self.za_refused.load(Ordering::SeqCst) {
            Err(trc::SecurityEvent::Unauthorized
                .into_err()
                .account_id(self.account_id)
                .details("zero-access: session renewal refused"))
        } else {
            Ok(())
        }
    }
}

/// Upgrade design, "Credentials and open sessions", ruling R48 (Task 5,
/// wave C): an authenticated read is traced only while the session's token
/// is current. `za_note_read` decides it once per read, when the read
/// arrives, and nothing clears it before the next read, a successful
/// renewal included: while a stale read is processed, its raw input (each
/// fragment, every pipelined command, a decompressed COMPRESS read) and
/// everything written through `Session` (`Session::write_bytes` and
/// `Session::write_error`: the parser's diagnostics, the client loop's
/// error responses, and the answers a handler writes on the session
/// itself, such as NOOP's, CAPABILITY's and IDLE's completions) are traced
/// redacted, before and after a renewal alike. Output written through
/// `SessionData` (`SessionData::write_bytes` and `SessionData::write_error`:
/// the responses most mailbox and message commands write, spawned
/// operations included) is traced as upstream traces it, unless the
/// session is a key account's, which is masked throughout (mail spec 10).
impl<T: SessionStream> Session<T> {
    /// Task 5 fix wave, review R3: keeps a renewal that IDLE checked (at a
    /// wake or at DONE) as the session's token, so the next command takes
    /// upstream's fast path instead of renewing again. As upstream's
    /// `is_allowed` stores its renewal, only while the session holds the
    /// data's sole reference.
    pub(crate) fn za_keep_renewed(&mut self, renewed: Option<AccessToken>) {
        if let Some(renewed) = renewed
            && let State::Authenticated { data } | State::Selected { data, .. } = &mut self.state
            && let Some(data) = std::sync::Arc::get_mut(data)
        {
            data.access_token = renewed;
        }
    }

    /// Notes, once per read, whether the session's token is stale.
    pub(crate) fn za_note_read(&mut self) {
        self.za_stale_read = match &self.state {
            State::Authenticated { data } | State::Selected { data, .. } => {
                self.server.za_trace_stale(&data.access_token)
            }
            State::NotAuthenticated { .. } => false,
        };
    }

    /// Whether the session's traces are redacted: before authentication
    /// (issue #20), throughout a key account's session (mail spec 10), and
    /// for a read that arrived while the token was stale (R48).
    pub(crate) fn za_trace_masked(&self) -> bool {
        matches!(self.state, State::NotAuthenticated { .. })
            || self.za_key_session()
            || self.za_stale_read
    }
}
