/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! Upgrade design, "Credentials and open sessions", ruling R48 (Task 5,
//! wave C): an authenticated read is traced only while the session's token
//! is current. `za_note_read` decides it once per read, when the read
//! arrives, and nothing clears it before the next read, a successful
//! renewal included. Every byte the session writes goes through
//! `Session::write` (and its BAD errors through `Session::write_error`), so
//! after a stale read the raw input and all output written while that read
//! is processed, before and after its command's renewal alike, are traced
//! redacted, until the next read finds the token current.

use super::{Session, State};
use tokio::io::{AsyncRead, AsyncWrite};

impl<T: AsyncRead + AsyncWrite> Session<T> {
    /// Notes, once per read, whether the session's token is stale.
    pub(crate) fn za_note_read(&mut self) {
        self.za_stale_read = match &self.state {
            State::Authenticated { access_token, .. } => self.server.za_trace_stale(access_token),
            State::NotAuthenticated { .. } => false,
        };
    }

    /// Whether this read's traces are redacted: before authentication
    /// (issue #20), or while the token is stale (R48).
    pub(crate) fn za_trace_masked(&self) -> bool {
        matches!(self.state, State::NotAuthenticated { .. }) || self.za_stale_read
    }
}
