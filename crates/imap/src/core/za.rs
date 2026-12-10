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

/// Upgrade design, "Credentials and open sessions", ruling R48 (Task 5,
/// wave C): an authenticated read is traced only while the session's token
/// is current. After any invalidation or eviction the whole read (each
/// fragment, every pipelined command, a decompressed COMPRESS read) and the
/// parser diagnostics written before its command renews the token are traced
/// redacted, until a command renews the token or the renewal closes the
/// session. Raw output written after that renewal is traced as upstream
/// traces it (task 5 fix wave, review R11).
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
