/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! Upgrade design, "Credentials and open sessions" (Task 5, wave C): a
//! WebSocket is admitted from the credential that verified it before the
//! HTTP response (`request.rs`), and again here, after the upgrade and
//! before it subscribes to the push manager, so a revocation between the
//! two ends it before it receives anything.

use common::{Server, auth::AccessToken};
use http_proto::HttpSessionData;
use hyper::upgrade::Upgraded;
use hyper_util::rt::TokioIo;
use tokio_tungstenite::WebSocketStream;
use trc::JmapEvent;
use tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};

/// The admitted token, or `None` once the socket was closed with a policy
/// close because the check refused it.
pub(super) async fn za_admit_socket(
    server: &Server,
    stream: &mut WebSocketStream<TokioIo<Upgraded>>,
    access_token: AccessToken,
    session: &HttpSessionData,
) -> Option<AccessToken> {
    match server
        .za_stream_admit(access_token, session.remote_ip)
        .await
    {
        Ok(admitted) => Some(admitted),
        Err(err) => {
            trc::error!(err.span_id(session.session_id));
            trc::event!(
                Jmap(JmapEvent::WebsocketStop),
                SpanId = session.session_id,
                Reason = "Authorization revoked"
            );
            let _ = stream
                .close(Some(CloseFrame {
                    code: CloseCode::Policy,
                    reason: "Authorization revoked".into(),
                }))
                .await;
            None
        }
    }
}
