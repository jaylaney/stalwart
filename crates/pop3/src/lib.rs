/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

#![warn(clippy::large_futures)]

use std::{net::IpAddr, sync::Arc};

use common::{
    Inner, Server,
    auth::AccessToken,
    network::{ServerInstance, SessionStream, limiter::InFlight},
};
use mailbox::Mailbox;
use protocol::request::Parser;

pub mod client;
pub mod mailbox;
pub mod op;
pub mod protocol;
pub mod session;

static SERVER_GREETING: &str = "+OK Stalwart POP3 at your service.\r\n";

#[derive(Clone)]
pub struct Pop3SessionManager {
    pub inner: Arc<Inner>,
}

impl Pop3SessionManager {
    pub fn new(inner: Arc<Inner>) -> Self {
        Self { inner }
    }
}

pub struct Session<T: SessionStream> {
    pub server: Server,
    pub instance: Arc<ServerInstance>,
    pub receiver: Parser,
    pub state: State,
    pub stream: T,
    pub in_flight: InFlight,
    pub remote_addr: IpAddr,
    pub session_id: u64,
}

pub enum State {
    NotAuthenticated {
        auth_failures: u32,
        username: Option<String>,
        sasl_failure: Option<trc::Error>,
    },
    Authenticated {
        mailbox: Mailbox,
        in_flight: Option<InFlight>,
        access_token: AccessToken,
    },
}

impl State {
    pub fn take_sasl_failure(&mut self) -> Option<trc::Error> {
        match self {
            State::NotAuthenticated { sasl_failure, .. } => sasl_failure.take(),
            _ => None,
        }
    }

    pub fn mailbox(&self) -> &Mailbox {
        match self {
            State::Authenticated { mailbox, .. } => mailbox,
            _ => unreachable!(),
        }
    }

    pub fn mailbox_mut(&mut self) -> &mut Mailbox {
        match self {
            State::Authenticated { mailbox, .. } => mailbox,
            _ => unreachable!(),
        }
    }

    pub fn access_token(&self) -> &AccessToken {
        match self {
            State::Authenticated { access_token, .. } => access_token,
            _ => unreachable!(),
        }
    }

    /// Mail spec 3.3: whether this session is logged in with its account's
    /// keys.
    pub fn za_key_session(&self) -> bool {
        match self {
            State::Authenticated { access_token, .. } => access_token
                .za_keys_for(access_token.account_id())
                .is_some(),
            State::NotAuthenticated { .. } => false,
        }
    }

    /// Whether a read's traces are redacted: before authentication (issue
    /// #20), throughout a key account's session (mail spec 10), and while
    /// the session's token is stale (R48, Task 5: until a command renews it
    /// or the renewal closes the session).
    pub fn za_trace_masked(&self, server: &common::Server) -> bool {
        match self {
            State::Authenticated { access_token, .. } => {
                self.za_key_session() || server.za_trace_stale(access_token)
            }
            State::NotAuthenticated { .. } => true,
        }
    }
}
