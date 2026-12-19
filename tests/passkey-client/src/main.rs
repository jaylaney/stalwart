/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use serde::{Deserialize, Serialize};
use std::{
    io::{self, BufReader},
    process::ExitCode,
};
use upgrade_passkey_client::{Assertion, CredentialState, Registration, SoftwareAuthenticator};

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "camelCase", rename_all_fields = "camelCase")]
enum Request {
    New,
    Register {
        credential: CredentialState,
        challenge: String,
        rp_id: String,
        origin: String,
    },
    Assert {
        credential: CredentialState,
        challenge: String,
        rp_id: String,
        origin: String,
        user_handle: String,
    },
}

#[derive(Serialize)]
#[serde(untagged)]
enum Response {
    New { credential: CredentialState },
    Register { registration: Registration },
    Assert { assertion: Assertion },
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), &'static str> {
    // Error messages are static because the request can contain private key material.
    let request = serde_json::from_reader(BufReader::new(io::stdin().lock()))
        .map_err(|_| "invalid passkey helper request")?;
    let response = match request {
        Request::New => Response::New {
            credential: SoftwareAuthenticator::new()?.export_state()?,
        },
        Request::Register {
            credential,
            challenge,
            rp_id,
            origin,
        } => Response::Register {
            registration: SoftwareAuthenticator::from_state(credential)?
                .register(&challenge, &rp_id, &origin)?,
        },
        Request::Assert {
            credential,
            challenge,
            rp_id,
            origin,
            user_handle,
        } => Response::Assert {
            assertion: SoftwareAuthenticator::from_state(credential)?.assert(
                &challenge,
                &rp_id,
                &origin,
                &user_handle,
            )?,
        },
    };
    serde_json::to_writer(io::stdout().lock(), &response)
        .map_err(|_| "could not write passkey helper response")
}
