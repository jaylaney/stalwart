/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! Upgrade design, "Credentials and open sessions": an open session renews
//! from the credential that verified it. Each login's token carries a
//! `ZaSession`: the target's credential version when the login was admitted
//! and, for a key account's own login, the nonsecret `VerifiedCredential`
//! taken from the vault record (and published wrap, or signed bearer) that
//! verified it. Upstream's renewal (`renew_session`) runs first; then
//! `za_renewal_check` reads the vault record once and refuses:
//!
//! - a session admitted at credential version zero whose account is now a
//!   key account (a pre-setup master-user session included);
//! - a session renewed through a secondary credential (an app password or
//!   API key) without a verifying credential, not impersonated, whose
//!   account is now a key account (whole-branch review A1);
//! - a primary-password session whose D19 binding changed;
//! - an app-password session whose exact publication left the vault, even
//!   while its registry credential remains or its ID was reused;
//! - a fork bearer session past its signed expiry, after its grant's
//!   revocation, or across a D19 change;
//! - any key-account session whose vault record is missing, unreadable or
//!   unusable (fail closed).
//!
//! Any other error of a key account's renewal (the account token's load,
//! which reads the vault record, or the grant's scope) is a refusal too
//! (`za_renewal_outcome`, task 5 fix wave R1): fail closed.
//!
//! A refusal is an `Auth` error, which every session's access check turns
//! into its close (and so its keys' release). The shared account-token
//! cache never supplies provenance: it lives on the per-login token only.
//! Ordinary accounts' logins carry no credential and take upstream's
//! renewal unchanged.

use crate::{
    Server,
    auth::{AccessToken, AccessTokenInner, vault::is_vault_unusable},
};
use std::{net::IpAddr, sync::Arc};
use store::write::now;
use vault::{
    record::{VaultState, WrapState, za_session_binding},
    session::VerifiedCredential,
};

/// The provenance of one login, carried by every renewal of it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ZaSession {
    /// The target account's credential version when the login was admitted
    /// (a master-user login's target included). Never refreshed by renewal.
    admitted_version: u64,
    /// The key account's verifying credential; `None` for every ordinary
    /// account's login and for keyless logins (a master user, a token
    /// without the fork's grant).
    credential: Option<VerifiedCredential>,
    /// Whether this copy passed `za_renewal_check` since it was built: a
    /// fresh login's token or a renewal not yet checked renews before
    /// upstream's fast path may serve it.
    checked: bool,
}

impl ZaSession {
    /// A token built from `inner`: its admission version, no credential.
    pub(crate) fn admitted(inner: &Arc<AccessTokenInner>) -> Self {
        ZaSession {
            admitted_version: inner.credential_version,
            credential: None,
            checked: false,
        }
    }

    /// The same login's provenance on a renewed token, to be checked again.
    pub(crate) fn carried(self) -> Self {
        ZaSession {
            checked: false,
            ..self
        }
    }

    fn fast_path_allowed(&self) -> bool {
        match self.credential {
            None => true,
            Some(VerifiedCredential::Bearer { signed_expiry, .. }) => {
                self.checked && now() < signed_expiry
            }
            Some(_) => self.checked,
        }
    }

    /// Whether this login's own provenance lets R48 trace its reads: a
    /// login just verified counts as fresh (a renewal check is not needed
    /// for tracing, only for upstream's fast path); a bearer only before
    /// its signed expiry.
    fn trace_fresh(&self) -> bool {
        match self.credential {
            Some(VerifiedCredential::Bearer { signed_expiry, .. }) => now() < signed_expiry,
            _ => true,
        }
    }
}

impl AccessToken {
    /// Attaches the credential that verified this login, before its keys are
    /// opened into the session or the token is considered for any cache.
    pub fn with_za_credential(mut self, credential: VerifiedCredential) -> Self {
        self.za_session.credential = Some(credential);
        self
    }

    /// The verifying credential this login carries, if any.
    pub fn za_credential(&self) -> Option<VerifiedCredential> {
        self.za_session.credential
    }

    /// Whether upstream's fast path (a token built from the current account
    /// inner) may serve this token without renewal: always for a login that
    /// carries no credential; for a key account's login once a renewal of it
    /// passed `za_renewal_check`, and for a bearer only before its signed
    /// expiry.
    pub fn za_fast_path_allowed(&self) -> bool {
        self.za_session.fast_path_allowed()
    }

    /// Task 5 fix wave, review R1: the outcome of a renewal of this token.
    /// For a key account's login, which carries its verifying credential,
    /// an error that is not already `Auth` or `Security` (a transient vault
    /// or grant read, say) becomes a refusal, so the session closes (fail
    /// closed, owner decision A4); a login without a credential keeps
    /// upstream's handling.
    pub fn za_renewal_outcome<T>(&self, result: trc::Result<T>) -> trc::Result<T> {
        match result {
            Err(err)
                if self.za_session.credential.is_some()
                    && !matches!(
                        err.as_ref(),
                        trc::EventType::Auth(_) | trc::EventType::Security(_)
                    ) =>
            {
                Err(refusal(self.account_id(), "renewal unreadable").caused_by(err))
            }
            result => result,
        }
    }

    /// Whether a long-lived stream (a JMAP WebSocket) ends on this renewal
    /// error: upstream ends it on an `Auth` or `Security` error; a key
    /// account's login, which carries its verifying credential, also on
    /// any other error, so a renewal that could not be checked never lets
    /// a dispatch or a push through (fail closed).
    pub fn za_stream_refused(&self, err: &trc::Error) -> bool {
        matches!(
            err.as_ref(),
            trc::EventType::Auth(_) | trc::EventType::Security(_)
        ) || self.za_session.credential.is_some()
    }
}

impl Server {
    /// The fork's renewal rules, applied to `renewed`, a token upstream's
    /// `renew_session` produced from a session's token (whose provenance it
    /// carries). The account inner was loaded before this call, so a vault
    /// write that committed before it is seen here. `fresh_grant` names the
    /// grant whose scope the renewal itself just read into `renewed` (task 5
    /// fix wave, review R12), so a bearer's check does not read it again.
    pub async fn za_renewal_check(
        &self,
        mut renewed: AccessToken,
        fresh_grant: Option<u64>,
    ) -> trc::Result<AccessToken> {
        let account_id = renewed.account_id();
        let session = renewed.za_session;

        // Version zero: Setup requires an account without credentials, and
        // D19 is never 0, so a login admitted at version zero predates the
        // account's setup. Only a token whose version moved from zero looks
        // the account up, and only a lookup that says key account refuses
        // (task 5 fix wave, review R6). A failed lookup refuses a login that
        // carries a credential (fail closed). For one without a credential
        // it is returned unchanged (fix wave 2, F1): no renewal, so the
        // session's token stays stale and its next command looks again.
        //
        // A secondary credential (whole-branch review A1): upstream renews a
        // session of an app password or API key by its numeric credential
        // ID alone, without the version check scope 0 gets, so an ordinary
        // account's secondary-credential session would outlive the
        // account's setup once a new credential reuses the ID (setup
        // requires none, and IDs are max + 1). A key account's own
        // secondary-credential login always carries its verifying
        // credential (`VerifiedCredential::AppPassword`; the registry
        // refuses a key account's API keys), so a renewal through a
        // secondary scope without one, not impersonated, predates the
        // account's setup once the account is a key account. The lookup
        // fails as the version-zero rule's does for a login without a
        // credential: the error is returned, the token stays stale and the
        // next command looks again.
        let version_zero = session.admitted_version == 0 && renewed.credential_version() != 0;
        let secondary = session.credential.is_none()
            && !renewed.za_is_impersonated()
            && renewed.is_secondary_credential();
        if version_zero || secondary {
            match self.account(account_id).await {
                Ok(account) if account.is_key_account() => {
                    return Err(refusal(
                        account_id,
                        if version_zero {
                            "session admitted before the account's setup"
                        } else {
                            "secondary credential session admitted before the account's setup"
                        },
                    ));
                }
                Ok(_) => (),
                Err(err) if session.credential.is_some() => {
                    return Err(refusal(account_id, "account lookup failed").caused_by(err));
                }
                Err(err) => return Err(err),
            }
        }

        let Some(credential) = session.credential else {
            return Ok(renewed);
        };

        if let VerifiedCredential::Bearer { signed_expiry, .. } = credential
            && now() >= signed_expiry
        {
            return Err(refusal(account_id, "bearer token expired"));
        }

        #[cfg(feature = "test_mode")]
        crate::za::test_hooks::renewal_check_pause_point(account_id).await;

        // One read of the vault record, the sole login authority.
        let record = match self.za_vault_record(account_id).await {
            Ok(Some(read)) if read.record.state == VaultState::Active => read.record,
            Ok(_) => return Err(refusal(account_id, "vault record missing")),
            Err(err) if is_vault_unusable(&err) => {
                return Err(refusal(account_id, "vault record unusable"));
            }
            Err(err) => {
                return Err(refusal(account_id, "vault record unreadable").caused_by(err));
            }
        };
        let binding = za_session_binding(&record).max(1);

        match credential {
            VerifiedCredential::Primary { binding: verified } => {
                if verified != binding {
                    return Err(refusal(account_id, "primary credential changed"));
                }
            }
            VerifiedCredential::AppPassword {
                credential_id,
                publication_id,
            } => {
                if !record.app_wraps.iter().any(|wrap| {
                    wrap.credential_id == credential_id
                        && wrap.publication_id == publication_id
                        && wrap.state == WrapState::Published
                }) {
                    return Err(refusal(account_id, "app password no longer published"));
                }
            }
            VerifiedCredential::Bearer {
                grant_id,
                credential_version,
                ..
            } => {
                if credential_version != binding {
                    return Err(refusal(account_id, "bearer credential version changed"));
                }
                // The grant's current scope, unless the renewal just read it;
                // a revoked grant refuses.
                if fresh_grant != Some(grant_id) {
                    let scope =
                        self.oauth_grant_scope(grant_id, account_id)
                            .await
                            .map_err(|err| {
                                if matches!(err.as_ref(), trc::EventType::Auth(_)) {
                                    err
                                } else {
                                    refusal(account_id, "grant unreadable").caused_by(err)
                                }
                            })?;
                    renewed = renewed.with_token_scope(Some(scope));
                }
            }
        }

        renewed.za_session.checked = true;
        Ok(renewed)
    }

    /// Admission of a JMAP WebSocket or EventSource (Task 5, wave C), and
    /// the WebSocket's check again before it subscribes: a token that
    /// carries a verifying credential is served only once a renewal of it
    /// passed `za_renewal_check` against the current vault record, so a
    /// login crossed by a credential change (or a cached login whose
    /// publication left the vault) is refused before the stream exists. A
    /// token already current is returned as it is; one that carries no
    /// credential takes upstream's path unchanged.
    pub async fn za_stream_admit(
        &self,
        token: AccessToken,
        remote_ip: IpAddr,
    ) -> trc::Result<AccessToken> {
        if token.za_credential().is_none() || self.is_access_token_current(&token) {
            Ok(token)
        } else {
            self.renew_access_token(&token, remote_ip).await
        }
    }

    /// R48 (Task 5, wave C): whether an authenticated session's raw read is
    /// traced redacted because its token is not current: upstream's
    /// currentness test (the account inner it was built from is still
    /// cached, no grant revocation is pending, it has not expired) and, for
    /// a bearer, its signed expiry. Unlike `is_access_token_current` it does
    /// not require a renewal check: a freshly verified login is fresh. Any
    /// invalidation or eviction of the account, a provisioning commit's
    /// included, makes it stale until the session renews it or the renewal
    /// closes the session.
    pub fn za_trace_stale(&self, token: &AccessToken) -> bool {
        token.is_grant_revocation_pending(&self.inner.cache.grant_revocations)
            || token.has_expired()
            || !token.za_session.trace_fresh()
            || !self
                .inner
                .cache
                .access_tokens
                .get(&token.account_id())
                .is_some_and(|inner| token.is_built_from(&inner))
    }
}

/// A refused renewal: an `Auth` error, which the session access checks turn
/// into the session's close. Fixed reasons only.
fn refusal(account_id: u32, reason: &'static str) -> trc::Error {
    trc::AuthEvent::Failed
        .into_err()
        .account_id(account_id)
        .details("zero-access: session renewal refused")
        .reason(reason)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{AccessScope, Permissions};
    use ::vault::{keys::Secret, session::SessionKeys};
    use registry::schema::enums::Permission;
    use std::net::IpAddr;

    const IP: IpAddr = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);

    fn inner(account_id: u32, credential_version: u64) -> Arc<AccessTokenInner> {
        let mut permissions = Permissions::new();
        permissions.set(Permission::Authenticate as usize);
        Arc::new(AccessTokenInner {
            account_id,
            scopes: Box::new([AccessScope::new(permissions, u32::MAX)]),
            credential_version,
            ..Default::default()
        })
    }

    const PRIMARY: VerifiedCredential = VerifiedCredential::Primary { binding: 41 };

    #[test]
    fn provenance_survives_every_renewal_step() {
        let login = AccessToken::new(inner(7, 41), IP)
            .unwrap()
            .with_za_credential(PRIMARY)
            .with_za_impersonation()
            .with_session_keys(Arc::new(SessionKeys::new(
                7,
                1,
                Secret::from_bytes([1; 32]),
            )));
        assert!(!login.za_fast_path_allowed(), "a fresh login renews once");
        assert!(
            login.za_session.trace_fresh(),
            "a fresh login is traced (R48) before its first renewal"
        );

        // Stripping the keys (`authenticate`) keeps the provenance.
        let keyless = login.clone().without_session_keys();
        assert!(keyless.session_keys().is_none());
        assert_eq!(keyless.za_session, login.za_session);

        // Upstream's renewal from a new inner, with another D19: the login's
        // admission version and credential, never the inner's.
        let renewed = keyless.renew_session(inner(7, 42), None, IP);
        assert!(
            renewed.is_err(),
            "upstream refuses scope 0's version change"
        );
        let renewed = keyless
            .renew_session(inner(7, 41), None, IP)
            .unwrap()
            .za_carry_impersonation(&keyless);
        assert_eq!(renewed.za_credential(), Some(PRIMARY));
        assert_eq!(renewed.za_session.admitted_version, 41);
        assert!(renewed.za_is_impersonated(), "R35's marker survives");
        assert!(
            !renewed.za_fast_path_allowed(),
            "unchecked until the vault read"
        );

        let mut checked = renewed.clone();
        checked.za_session.checked = true;
        assert!(checked.za_fast_path_allowed());
        let again = checked
            .renew_session(inner(7, 41), None, IP)
            .unwrap()
            .za_carry_impersonation(&checked);
        assert_eq!(again.za_credential(), Some(PRIMARY));
        assert!(
            !again.za_fast_path_allowed(),
            "each renewal is checked again"
        );
    }

    #[test]
    fn version_zero_admission_is_kept_across_renewals() {
        // A master-user session of an account without credentials.
        let login = AccessToken::new(inner(9, 0), IP)
            .unwrap()
            .with_za_impersonation();
        assert!(
            login.za_fast_path_allowed(),
            "no credential: upstream's path"
        );
        let renewed = login
            .renew_session(inner(9, 77), None, IP)
            .unwrap()
            .za_carry_impersonation(&login);
        assert_eq!(renewed.credential_version(), 77);
        assert_eq!(renewed.za_session.admitted_version, 0);
        assert_eq!(renewed.za_credential(), None);
        assert!(renewed.za_is_impersonated());
    }

    #[test]
    fn a_credential_stream_ends_on_any_renewal_error() {
        let store = trc::StoreEvent::UnexpectedError.into_err();
        let auth = trc::AuthEvent::Failed.into_err();
        let security = trc::SecurityEvent::Unauthorized.into_err();
        let ordinary = AccessToken::new(inner(5, 3), IP).unwrap();
        assert!(ordinary.za_stream_refused(&auth));
        assert!(ordinary.za_stream_refused(&security));
        assert!(!ordinary.za_stream_refused(&store), "upstream's path");
        let keyed = ordinary.with_za_credential(PRIMARY);
        assert!(keyed.za_stream_refused(&auth));
        assert!(keyed.za_stream_refused(&store), "fail closed");
    }

    /// Task 5 fix wave, review R1: a key account's renewal error that is
    /// not already `Auth` or `Security` becomes a refusal; a login without
    /// a credential keeps upstream's error.
    #[test]
    fn a_credential_renewal_fails_closed() {
        let store = || trc::StoreEvent::UnexpectedError.into_err();
        let kind = |result: trc::Result<()>| *result.unwrap_err().as_ref();
        let ordinary = AccessToken::new(inner(5, 3), IP).unwrap();
        assert_eq!(
            kind(ordinary.za_renewal_outcome(Err(store()))),
            trc::EventType::Store(trc::StoreEvent::UnexpectedError),
            "upstream's path"
        );
        let keyed = ordinary.with_za_credential(PRIMARY);
        assert_eq!(
            kind(keyed.za_renewal_outcome(Err(store()))),
            trc::EventType::Auth(trc::AuthEvent::Failed),
            "fail closed"
        );
        assert_eq!(
            kind(keyed.za_renewal_outcome(Err(trc::SecurityEvent::Unauthorized.into_err()))),
            trc::EventType::Security(trc::SecurityEvent::Unauthorized)
        );
        assert!(keyed.za_renewal_outcome(Ok(())).is_ok());
    }

    #[test]
    fn a_bearer_leaves_the_fast_path_at_its_signed_expiry() {
        let mut token = AccessToken::new(inner(5, 3), IP).unwrap();
        token.za_session.checked = true;
        let live = token
            .clone()
            .with_za_credential(VerifiedCredential::Bearer {
                grant_id: 1,
                signed_expiry: now() + 3600,
                credential_version: 3,
            });
        let expired = token.with_za_credential(VerifiedCredential::Bearer {
            grant_id: 1,
            signed_expiry: now().saturating_sub(1),
            credential_version: 3,
        });
        assert!(live.za_fast_path_allowed());
        assert!(!expired.za_fast_path_allowed());
        assert!(live.za_session.trace_fresh());
        assert!(!expired.za_session.trace_fresh(), "R48 masks past it");
    }
}
