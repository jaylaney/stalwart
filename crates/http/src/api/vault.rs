/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! Zero-access account API (spec 4.1). Every state change is one conditional
//! write of the vault record; the registry is written only for the marker and
//! for app-password hashes.

use crate::{
    api::contacts,
    auth::authenticate::{Authenticator, HttpAuthenticated},
};
use ::vault::{
    ZA_MARKER,
    keys::{
        AAD_PASSWORD, AAD_PRIVATE_KEY, AAD_RECOVERY, Secret, aad, app_aad, derive_app_kek,
        derive_kek, derive_recovery_kek, derive_search_key, derive_verifier_hash, generate_keypair,
        unwrap_key, wrap_key,
    },
    record::{AppWrap, VaultRecord, VaultState, WrapState},
    recovery::RecoveryKey,
    session::SessionKeys,
};
use common::{
    Server,
    auth::{
        AccessToken, AuthRequest, BuildAccessToken,
        authentication::Authenticated,
        credential::AppPassword,
        vault::{VaultRead, ZaVaultExtra, za_argon2_params, za_derive_root},
    },
    cache::invalidate::CacheInvalidationBuilder,
    config::groupware::DISPLAY_NAME_ACCOUNT,
    ipc::CacheInvalidation,
    za::search::setup::za_setup_manifest,
};
use directory::{
    Credentials,
    core::secret::{hash_secret, verify_totp_code},
};
use email::message::za::sharing::za_mailbox_grantees;
use encodify::base64::URL_SAFE_NO_PAD;
use groupware::calendar::{ArchivedTimezone, Calendar};
use http_proto::{HttpRequest, HttpResponse, HttpSessionData};
use hyper::{
    StatusCode,
    header::{self, HeaderValue},
};
use registry::{
    schema::{
        enums::{Permission, StorageQuota},
        prelude::{Object, ObjectInner, ObjectType},
        structs::{Account, Credential, PasswordCredential, SecondaryCredential, UserAccount},
    },
    types::{datetime::UTCDateTime, list::List},
};
use sha2::{Digest, Sha256};
use std::{future::Future, net::IpAddr, sync::Arc};
use store::{
    registry::{
        RegistryObjectCounter, RegistryQuery,
        write::{RegistryWrite, RegistryWriteResult},
    },
    write::now,
};
use subtle::ConstantTimeEq;
use trc::AddContext;
use types::{
    collection::{Collection, SyncCollection},
    field::{EmailField, Field, PrincipalField},
    id::Id,
};

/// Lifetime of a setup token (spec 4.1).
pub const SETUP_TOKEN_TTL_SECS: i64 = 7 * 86400;

/// Longest app-password description, in bytes (spec 10).
pub const MAX_APP_PASSWORD_DESCRIPTION: usize = 255;

/// Longest `otp_auth` URL accepted by `totp`, in bytes. Checked before parsing.
pub const MAX_OTP_AUTH_URL: usize = 1024;

/// Attempts for publication and cleanup around a pending vault record.
const PUBLISH_RETRIES: usize = 5;

#[derive(serde::Deserialize)]
struct SetupTokenRequest {
    account: String,
}

#[derive(serde::Serialize)]
struct SetupTokenResponse {
    token: String,
    expires: i64,
}

#[derive(serde::Deserialize)]
struct SetupRequest {
    username: String,
    token: String,
    password: String,
}

#[derive(serde::Deserialize)]
struct PasswordRequest {
    username: String,
    password: String,
    #[serde(default)]
    totp: Option<String>,
    new_password: String,
}

#[derive(serde::Deserialize)]
struct RecoverRequest {
    username: String,
    recovery_key: String,
    new_password: String,
}

#[derive(serde::Deserialize)]
pub(super) struct CredentialsRequest {
    pub(super) username: String,
    pub(super) password: String,
    #[serde(default)]
    pub(super) totp: Option<String>,
}

#[derive(serde::Deserialize)]
struct AppPasswordRequest {
    username: String,
    password: String,
    #[serde(default)]
    totp: Option<String>,
    description: String,
}

#[derive(serde::Serialize)]
struct AppPasswordResponse {
    app_password: String,
    credential_id: u32,
}

#[derive(serde::Deserialize)]
struct RevokeRequest {
    username: String,
    password: String,
    #[serde(default)]
    totp: Option<String>,
    credential_id: u32,
}

#[derive(serde::Deserialize)]
struct TotpRequest {
    username: String,
    password: String,
    #[serde(default)]
    totp: Option<String>,
    /// Required: absent `None`, `null` `Some(None)` (removes TOTP), a URL
    /// `Some(Some(url))` (enrols or replaces).
    #[serde(default, deserialize_with = "deserialize_some")]
    otp_auth: Option<Option<String>>,
    /// Required with a URL: a current code generated from the new secret,
    /// proving the authenticator holds it before the old one is replaced.
    #[serde(default)]
    confirm: Option<String>,
}

/// Double option: a present field, `null` included, becomes `Some`.
pub(super) fn deserialize_some<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

#[derive(serde::Serialize)]
struct RecoveryKeyResponse {
    recovery_key: String,
}

#[derive(serde::Serialize)]
struct RecoverResponse {
    recovery_key: String,
    /// Recovery also removes TOTP: the recovery key is the stronger factor.
    totp_removed: bool,
}

#[derive(serde::Serialize)]
struct ErrorResponse {
    error: &'static str,
}

#[derive(serde::Serialize)]
struct OkResponse {
    ok: bool,
}

pub(super) fn ok() -> HttpResponse {
    json(OkResponse { ok: true })
}

pub(super) fn json<T: serde::Serialize>(value: T) -> HttpResponse {
    json_with_status(StatusCode::OK, value)
}

/// Responses carry tokens and recovery keys. The binary body and the
/// untraced flag both keep them out of the `HttpEvent::ResponseBody` trace,
/// which records text bodies verbatim.
fn json_with_status<T: serde::Serialize>(status: StatusCode, value: T) -> HttpResponse {
    HttpResponse::new(status)
        .with_content_type("application/json; charset=utf-8")
        .with_binary_body(serde_json::to_vec(&value).unwrap_or_default())
        .with_no_store()
        .with_untraced_body()
}

/// 409: wrong state, ineligible account, or a lost revision check (spec 10).
pub(super) fn conflict(error: &'static str) -> HttpResponse {
    json_with_status(StatusCode::CONFLICT, ErrorResponse { error })
}

fn token_hash(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

pub(super) fn bad_request(details: impl Into<String>) -> trc::Error {
    trc::ResourceEvent::BadParameters
        .into_err()
        .details(details.into())
}

/// The request body carries passwords, tokens and recovery keys, and serde's
/// messages can quote input values, so only the error category and position
/// are reported.
fn parse<T: serde::de::DeserializeOwned>(body: &[u8]) -> trc::Result<T> {
    serde_json::from_slice::<T>(body).map_err(|err| {
        bad_request(format!(
            "Invalid JSON request ({:?} error at line {}, column {}).",
            err.classify(),
            err.line(),
            err.column()
        ))
    })
}

/// True for `/api/vault` and every path below it: the responses whose
/// allowed origin is the account page's (spec 4.1, invariant 9).
pub fn za_is_vault_path(path: &str) -> bool {
    let mut segments = path.split('/');
    segments.next();
    segments.next() == Some("api") && segments.next() == Some("vault")
}

/// CORS preflight on `/api/vault/*` (spec 4.1). Without a configured
/// account-page origin this is upstream's bare 204.
pub fn za_cors_preflight(origin: Option<&HeaderValue>) -> HttpResponse {
    let response = HttpResponse::new(StatusCode::NO_CONTENT);
    if origin.is_none() {
        return response;
    }
    za_with_cors(response, origin)
        .with_header(header::ACCESS_CONTROL_ALLOW_METHODS, "POST, OPTIONS")
        .with_header(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            "Content-Type, Authorization",
        )
        .with_header(header::ACCESS_CONTROL_MAX_AGE, "600")
}

/// Every `/api/vault/*` response allows the configured account-page origin
/// (spec 4.1); without one the response is unchanged.
pub fn za_with_cors(response: HttpResponse, origin: Option<&HeaderValue>) -> HttpResponse {
    match origin {
        Some(origin) => response
            .with_header(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin.clone())
            .with_header(header::VARY, "Origin"),
        None => response,
    }
}

pub trait VaultApi: Sync + Send {
    fn handle_vault_request(
        &self,
        req: &HttpRequest,
        session: &HttpSessionData,
        endpoint: &str,
        sub: Option<&str>,
        body: Vec<u8>,
    ) -> impl Future<Output = trc::Result<HttpResponse>> + Send;
}

impl VaultApi for Server {
    async fn handle_vault_request(
        &self,
        req: &HttpRequest,
        session: &HttpSessionData,
        endpoint: &str,
        sub: Option<&str>,
        body: Vec<u8>,
    ) -> trc::Result<HttpResponse> {
        if endpoint == "setup-token" && sub.is_none() {
            // Hold the concurrency slot until the handler returns.
            let HttpAuthenticated {
                in_flight: _in_flight,
                access_token,
                ..
            } = self.authenticate_headers(req, session).await?;
            access_token.enforce_permission(Permission::SysAccountUpdate)?;
            return za_setup_token(self, parse(&body)?).await;
        }

        // Credentials travel in the body; rate-limit like the other anonymous endpoints.
        self.is_http_anonymous_request_allowed(session.remote_ip)
            .await?;

        match (endpoint, sub) {
            ("setup", None) => za_setup(self, session, parse(&body)?).await,
            ("password", None) => za_password(self, session, parse(&body)?).await,
            ("recover", None) => za_recover(self, session, parse(&body)?).await,
            ("recovery-key", None) => za_recovery_key(self, session, parse(&body)?).await,
            ("app-password", None) => za_app_password(self, session, parse(&body)?).await,
            ("app-password", Some("revoke")) => {
                za_app_password_revoke(self, session, parse(&body)?).await
            }
            ("totp", None) => za_totp(self, session, parse(&body)?).await,
            ("shares", None) => super::shares::za_shares(self, session, parse(&body)?).await,
            ("shares", Some("grant")) => {
                super::shares::za_shares_grant(self, session, parse(&body)?).await
            }
            ("shares", Some("revoke")) => {
                super::shares::za_shares_revoke(self, session, parse(&body)?).await
            }
            // Key pinning spec 6.
            ("contacts", None) => contacts::za_contacts(self, session, parse(&body)?).await,
            ("contacts", Some("lookup")) => {
                contacts::za_contacts_lookup(self, session, parse(&body)?).await
            }
            ("contacts", Some("pin")) => {
                contacts::za_contacts_pin(self, session, parse(&body)?).await
            }
            ("contacts", Some("forget")) => {
                contacts::za_contacts_forget(self, session, parse(&body)?).await
            }
            _ => Err(trc::ResourceEvent::NotFound.into_err()),
        }
    }
}

struct RegistryAccount {
    account: UserAccount,
    revision: u64,
}

impl RegistryAccount {
    fn has_marker(&self) -> bool {
        self.account
            .password_credential()
            .is_some_and(|credential| credential.secret == ZA_MARKER)
    }
}

async fn za_registry_account(
    server: &Server,
    account_id: u32,
) -> trc::Result<Option<RegistryAccount>> {
    let Some(object) = server.za_read_account(account_id).await? else {
        return Ok(None);
    };
    let revision = object.revision;
    match object.inner {
        ObjectInner::Account(account) => match *account {
            Account::User(account) => Ok(Some(RegistryAccount { account, revision })),
            _ => Ok(None),
        },
        _ => Ok(None),
    }
}

/// Names the rejection without its payload: validation errors can quote
/// credential values.
fn registry_rejection(result: &RegistryWriteResult) -> &'static str {
    match result {
        RegistryWriteResult::Success(_) => "success",
        RegistryWriteResult::CannotDeleteLinked { .. } => "cannot delete linked",
        RegistryWriteResult::InvalidSingletonId => "invalid singleton id",
        RegistryWriteResult::CannotDeleteSingleton => "cannot delete singleton",
        RegistryWriteResult::NotFound { .. } => "not found",
        RegistryWriteResult::InvalidForeignKey { .. } => "invalid foreign key",
        RegistryWriteResult::ForeignKeyOutOfScope { .. } => "foreign key out of scope",
        RegistryWriteResult::PrimaryKeyConflict { .. } => "primary key conflict",
        RegistryWriteResult::ValidationError { .. } => "validation error",
        RegistryWriteResult::NotSupported => "not supported",
    }
}

/// Direct registry write (bypasses the JMAP mapping validators, which is
/// how the `$za$` marker gets stored). On a shared store, a marker is
/// conditional on its exact pending issuance as well as the Account
/// revision. Returns false on a registry rejection or lost assertion.
async fn za_registry_update(
    server: &Server,
    account_id: u32,
    old: &RegistryAccount,
    new: UserAccount,
    pending_issuance: Option<&VaultRead>,
) -> trc::Result<bool> {
    let object = Object::new(ObjectInner::Account(Box::new(Account::User(new))));
    let old_object = Object::with_revision(
        ObjectInner::Account(Box::new(Account::User(old.account.clone()))),
        old.revision,
    );
    let write = RegistryWrite::Update {
        object: &object,
        id: Id::from(account_id),
        old_object: &old_object,
    };
    let registry = server.registry();
    let result = if let Some(pending) = pending_issuance
        && server.store().is_same(registry.store())
    {
        registry
            .write_with_vault_revision(
                write,
                &(
                    account_id,
                    Collection::Principal,
                    0,
                    PrincipalField::ZeroAccessVault.into(),
                ),
                pending.cas,
            )
            .await
    } else {
        registry.write(write).await
    };
    match result {
        Ok(RegistryWriteResult::Success(_)) => Ok(true),
        Ok(other) => {
            trc::event!(
                Auth(trc::AuthEvent::Error),
                AccountId = account_id,
                Reason = "Zero-access registry write rejected",
                Details = registry_rejection(&other),
            );
            Ok(false)
        }
        Err(err) if err.is_assertion_failure() => Ok(false),
        Err(err) => Err(err),
    }
}

async fn za_delete_registry_credential(
    server: &Server,
    account_id: u32,
    credential_id: u32,
    secret_hash: &str,
) -> trc::Result<bool> {
    let Some(reg) = za_registry_account(server, account_id).await? else {
        return Ok(false);
    };
    let mut account = reg.account.clone();
    let credentials = &mut account.credentials.inner_mut().inner;
    let before = credentials.len();
    // App passwords only: no other credential type is ever deleted here.
    // The hashed secret pins the exact credential, so a replacement that
    // reused the id is never removed.
    credentials.retain(|c| {
        !(matches!(&c.value, Credential::AppPassword(app)
            if app.credential_id.document_id() == credential_id
                && app.secret == secret_hash))
    });
    if credentials.len() == before {
        return Ok(true);
    }
    za_registry_update(server, account_id, &reg, account, None).await
}

fn za_registry_secondary_ids(account: &UserAccount) -> Vec<u32> {
    account
        .credentials
        .values()
        .filter_map(|c| {
            c.as_secondary_credential()
                .map(|s| s.credential_id.document_id())
        })
        .collect()
}

/// Orphan pruning runs on every vault write (spec 4.1).
async fn za_prune(
    server: &Server,
    record: &mut VaultRecord,
    account_id: u32,
    now: i64,
) -> trc::Result<()> {
    if let Some(reg) = za_registry_account(server, account_id).await? {
        record.prune_orphans(&za_registry_secondary_ids(&reg.account), now);
    }
    Ok(())
}

/// Prunes orphans and commits vault changes after setup-token issuance
/// through `Server::za_vault_commit` (key pinning spec
/// 4.5), which sets the next revision, writes conditionally on `previous`
/// (absence when `None`) and invalidates cached classification and
/// authentication. A write on top of a state other than the verified
/// generation (`expected_revision`, invariant 8) and a lost race are both
/// 409.
async fn za_commit(
    server: &Server,
    account_id: u32,
    record: &mut VaultRecord,
    previous: Option<&VaultRead>,
    expected_revision: Option<u64>,
    now: i64,
    extra: Option<ZaVaultExtra>,
) -> trc::Result<Result<(), HttpResponse>> {
    if let Some(expected) = expected_revision
        && previous.map(|p| p.record.revision) != Some(expected)
    {
        return Ok(Err(conflict("vault changed since verification")));
    }
    za_prune(server, record, account_id, now).await?;
    match server
        .za_vault_commit(account_id, record, previous, None, extra)
        .await
    {
        Ok(()) => Ok(Ok(())),
        Err(err) if err.is_assertion_failure() => Ok(Err(conflict("conflict"))),
        Err(err) => Err(err),
    }
}

/// Invalidation after a committed write: a failure is logged, never turned
/// into an error response, so a committed `setup` still returns its one-time
/// recovery key.
async fn za_invalidate_after_commit(server: &Server, account_id: u32) {
    if let Err(err) = server.za_invalidate_account(account_id).await {
        trc::error!(
            err.account_id(account_id)
                .details("Zero-access cache invalidation failed after a committed write")
        );
    }
}

/// Mail spec 6.3, ruling R5: the access tokens of the accounts named in the
/// account's mailbox grants, which still list its mailboxes, are rebuilt
/// without them, as `refresh_acls` invalidates a changed grant's. A failure
/// is traced, not returned: the marker is written.
async fn za_invalidate_mailbox_grantees(server: &Server, account_id: u32) {
    let result = async {
        let mut changes = CacheInvalidationBuilder::default();
        for grantee in za_mailbox_grantees(server, account_id).await? {
            changes.invalidate(CacheInvalidation::AccessToken(grantee));
        }
        server.invalidate_caches(changes).await
    }
    .await;
    if let Err(err) = result {
        trc::error!(
            err.account_id(account_id)
                .details("Zero-access grantee invalidation failed after the marker write")
        );
    }
}

/// Upgrade ruling 175 (plan 13's R37 closed): the marker write is a
/// password change, so it takes upstream's credentials-changed path
/// (`process_credentials_update`, which queues `revoke_oauth_grants`). A
/// grant minted while the account had no credential (its credential version
/// 0, which its refreshes re-encode) dies with the marker. A failure is
/// traced, not returned: the marker is written.
async fn za_revoke_marker_grants(
    server: &Server,
    account_id: u32,
    before: &List<Credential>,
    after: &List<Credential>,
) {
    let mut changes = CacheInvalidationBuilder::default();
    changes.process_credentials_update(account_id, before, after);
    if let Err(err) = server.invalidate_caches(changes).await {
        trc::error!(
            err.account_id(account_id)
                .details("Zero-access grant revocation failed after the marker write")
        );
    }
}

/// Refusal with a status other than 401 (e.g. 409 on an active account):
/// counted like a failed attempt, so probing for account states is delayed,
/// rate-limited and banned like guessing credentials. A ban or a fail2ban
/// lookup error replaces `response`.
async fn za_refuse(
    server: &Server,
    remote_ip: IpAddr,
    username: &str,
    response: HttpResponse,
) -> trc::Result<HttpResponse> {
    let err = za_auth_failure(server, remote_ip, username).await;
    if err.matches(trc::EventType::Auth(trc::AuthEvent::Failed)) {
        Ok(response)
    } else {
        Err(err)
    }
}

/// Failure path for endpoints that verify something other than the primary
/// password: same delay and fail2ban accounting as `authenticate`.
async fn za_auth_failure(server: &Server, remote_ip: IpAddr, username: &str) -> trc::Error {
    server
        .authentication_failure(
            trc::AuthEvent::Failed
                .into_err()
                .ctx(trc::Key::AccountName, username.to_string())
                .details("Zero-access verification failed"),
            remote_ip,
            Some(username),
        )
        .await
}

pub(super) struct ZaVerified {
    pub(super) account_id: u32,
    pub(super) keys: Arc<SessionKeys>,
    /// The (keyless) token the verification returned, for the
    /// `SendSealed` preconditions of `contacts/pin` (key pinning spec 6.4).
    pub(super) access_token: AccessToken,
}

/// Fresh, full verification of the primary password and TOTP (spec 4.1).
/// Cached CalDAV authentication is never consulted; app passwords and
/// master logins are refused with 400.
pub(super) async fn za_verify_primary(
    server: &Server,
    session: &HttpSessionData,
    username: &str,
    password: &str,
    totp: Option<String>,
) -> trc::Result<Result<ZaVerified, HttpResponse>> {
    if username.contains('%') {
        return Err(bad_request(
            "Master-user logins are not accepted on this endpoint.",
        ));
    }
    if AppPassword::parse(password).is_some() {
        return Err(bad_request(
            "App passwords are not accepted on this endpoint.",
        ));
    }
    let (
        Authenticated {
            access_token: token,
            ..
        },
        keys,
    ) = server
        .authenticate_with_keys(&AuthRequest::from_credentials(
            Credentials::Basic {
                username: username.to_string(),
                secret: password.to_string(),
                mfa_token: totp.filter(|t| !t.is_empty()),
            },
            session.session_id,
            session.remote_ip,
        ))
        .await?;
    match keys {
        Some(keys) if keys.account_id == token.account_id() => Ok(Ok(ZaVerified {
            account_id: token.account_id(),
            keys,
            access_token: token,
        })),
        _ => Ok(Err(conflict("not a zero-access account"))),
    }
}

/// Second record read after `za_verify_primary`: the `previous` of the
/// commit, which checks it against the verified generation. Missing record
/// or a state other than Active is 409.
pub(super) async fn za_reread_verified(
    server: &Server,
    verified: &ZaVerified,
) -> trc::Result<Result<VaultRead, HttpResponse>> {
    #[cfg(feature = "test_mode")]
    crate::auth::authenticate::za_test::endpoint_pause_point(verified.account_id).await;

    let Some(read) = server.za_vault_record(verified.account_id).await? else {
        return Ok(Err(conflict("vault record missing")));
    };
    if read.record.state != VaultState::Active {
        return Ok(Err(conflict("account is not active")));
    }
    Ok(Ok(read))
}

/// Checks a new primary password: strength, and not shaped like an app
/// password, which the router would treat as one and never verify as a
/// primary password (Basic logins and these endpoints alike).
fn za_check_new_password(server: &Server, password: &str, username: &str) -> trc::Result<()> {
    if AppPassword::parse(password).is_some() {
        return Err(bad_request("password must not look like an app password"));
    }
    server
        .is_secure_password(password, &[username])
        .map_err(bad_request)
}

/// Fresh salt, Argon2 parameters, verifier hash and password wrap.
async fn za_set_password(
    record: &mut VaultRecord,
    account_id: u32,
    mk: &Secret,
    password: &str,
) -> trc::Result<()> {
    let salt = store::rand::random::<[u8; 16]>();
    let params = za_argon2_params();
    let root = za_derive_root(password, salt, params).await?;
    record.salt = salt.to_vec();
    record.set_argon2_params(params);
    record.verifier_hash = derive_verifier_hash(&root).to_vec();
    record.password_wrap = wrap_key(mk, &derive_kek(&root), &aad(AAD_PASSWORD, account_id));
    Ok(())
}

fn za_set_recovery(record: &mut VaultRecord, account_id: u32, mk: &Secret) -> RecoveryKey {
    let key = RecoveryKey::generate();
    record.recovery_wrap = wrap_key(
        mk,
        &derive_recovery_kek(key.as_bytes()),
        &aad(AAD_RECOVERY, account_id),
    );
    key
}

async fn za_setup_token(server: &Server, request: SetupTokenRequest) -> trc::Result<HttpResponse> {
    let Some(account_id) = server
        .account_id_from_email(&request.account, false)
        .await?
    else {
        return Err(trc::ResourceEvent::NotFound.into_err());
    };
    // Tenants are enterprise-only at 1.0 (`AccessToken::tenant_id` and
    // `UserAccount::member_tenant_id` sit in SEL snippets), so the 0.16
    // tenant scoping of this endpoint has no subject in the product build.
    let reg = za_registry_account(server, account_id).await?;
    let Some(reg) = reg else {
        return Ok(conflict("not a user account"));
    };
    let Some(domain) = server
        .domain_by_id(reg.account.domain_id.document_id())
        .await?
    else {
        return Ok(conflict("account domain not found"));
    };
    if server.get_directory_for_cached_domain(&domain).is_some() {
        return Ok(conflict(
            "accounts in external directories are not supported",
        ));
    }

    // Mail spec 6.1: an absent-key assertion is no fence on PostgreSQL or
    // MySQL, so key accounts are not supported there.
    #[cfg(feature = "test_mode")]
    let force_sql_store = common::za::force_sql_store();
    #[cfg(not(feature = "test_mode"))]
    let force_sql_store = false;
    if server.store().is_pg_or_mysql() || force_sql_store {
        return Ok(conflict(
            "key accounts are not supported on PostgreSQL or MySQL",
        ));
    }

    #[cfg(feature = "test_mode")]
    common::za::setup_token_account_pause_point(account_id).await;

    // State first, so an active account is refused as such.
    let previous = server.za_vault_record(account_id).await?;
    if previous
        .as_ref()
        .is_some_and(|read| read.record.state != VaultState::PendingSetup)
    {
        return Ok(conflict("account is already active"));
    }

    let has_marker = reg.has_marker();
    // Eligibility: no password credential of any kind (spec 4.1).
    let has_credentials = reg.account.credentials.values().next().is_some();

    // Data checks apply to initial issuance and to reissuance (spec 4.1). A
    // record without a marker next to data is an issuance that stopped
    // between its record write and its recheck (mail spec 6.1): it is
    // removed here as that recheck would have removed it.
    if let Some(response) = za_assert_no_data(server, account_id).await? {
        if !has_marker
            && let Some(read) = &previous
            && let Some(retry) = za_abort_issuance(server, account_id, read).await?
        {
            return Ok(retry);
        }
        return Ok(response);
    }

    let token = URL_SAFE_NO_PAD.encode(store::rand::random::<[u8; 32]>());
    let now = now() as i64;
    let expires = now + SETUP_TOKEN_TTL_SECS;

    // (1) PendingSetup record: created conditional on no record existing, or
    // a reissue that rotates the token (the old token becomes invalid).
    let mut record = match &previous {
        None if has_marker => {
            // Marker without record: data loss, operator intervention (spec 3.2).
            return Ok(conflict("marker credential without vault record"));
        }
        None if has_credentials => return Ok(conflict("account already has credentials")),
        None => VaultRecord::pending(token_hash(&token), expires),
        Some(read) if !has_marker && has_credentials => {
            // The pending attempt must leave the winning credential usable.
            if let Some(retry) = za_abort_issuance(server, account_id, read).await? {
                return Ok(retry);
            }
            return Ok(conflict("account already has credentials"));
        }
        Some(read) => {
            let mut record = read.record.clone();
            record.setup_token_hash = token_hash(&token);
            record.setup_token_expires = expires;
            record
        }
    };
    #[cfg(feature = "test_mode")]
    common::za::setup_token_pause_point(account_id).await;
    za_prune(server, &mut record, account_id, now).await?;
    match server
        .za_vault_commit_issuance(account_id, &mut record, previous.as_ref(), reg.revision)
        .await
    {
        Ok(()) => {}
        Err(err) if err.is_assertion_failure() => {
            return za_setup_token_conflict(server, account_id, "conflict").await;
        }
        Err(err) => return Err(err),
    }

    // Recheck after the pending write. Ordinary registry or data writers
    // that committed before this issuance are now visible to the scans.
    if let Some(response) = za_assert_no_data(server, account_id).await? {
        if !has_marker
            && let Some(retry) = za_abort_written_issuance(server, account_id, &record).await?
        {
            return Ok(retry);
        }
        return Ok(response);
    }

    // (2) Registry marker. A crash before this point leaves a record without
    // a marker; reissuing writes the marker (we are here).
    if !has_marker {
        #[cfg(feature = "test_mode")]
        common::za::setup_token_marker_pause_point(account_id).await;
        let Some(pending) = za_read_own_issuance(server, account_id, &record).await? else {
            // Another issuer replaced or withdrew this record. Answer the
            // blocker that withdrawal applied, or "conflict" for a rotation.
            return za_setup_token_conflict(server, account_id, "conflict").await;
        };

        let mut account = reg.account.clone();
        let credential_id = Id::from(account.next_credential_id());
        account
            .credentials
            .push(Credential::Password(PasswordCredential {
                credential_id,
                secret: ZA_MARKER.to_string(),
                ..Default::default()
            }));
        let credentials = account.credentials.clone();
        if !za_registry_update(server, account_id, &reg, account, Some(&pending)).await? {
            // In particular, passkey registration may have used the same
            // Account revision after the scan, or another issuance may have
            // replaced this pending record. Apply the same blocker order
            // before responding and preserve both winning states.
            let response = za_setup_token_conflict(
                server,
                account_id,
                "registry write failed, re-issue the token",
            )
            .await?;
            if let Some(retry) = za_abort_written_issuance(server, account_id, &record).await? {
                return Ok(retry);
            }
            return Ok(response);
        }
        za_revoke_marker_grants(server, account_id, &reg.account.credentials, &credentials).await;

        // (3) Invalidate classification and cached authentication again: the
        // marker is what classifies the account.
        za_invalidate_after_commit(server, account_id).await;
        // Mail spec 6.3, ruling R5: a grant made while the account was plain
        // stops routing once its grantees' tokens are rebuilt.
        za_invalidate_mailbox_grantees(server, account_id).await;
    }

    Ok(json(SetupTokenResponse { token, expires }))
}

async fn za_setup_token_conflict(
    server: &Server,
    account_id: u32,
    fallback: &'static str,
) -> trc::Result<HttpResponse> {
    if let Some(response) = za_assert_no_data(server, account_id).await? {
        return Ok(response);
    }
    Ok(conflict(
        if za_registry_account(server, account_id)
            .await?
            .is_some_and(|reg| !reg.has_marker() && !reg.account.credentials.is_empty())
        {
            "account already has credentials"
        } else {
            fallback
        },
    ))
}

async fn za_read_own_issuance(
    server: &Server,
    account_id: u32,
    record: &VaultRecord,
) -> trc::Result<Option<VaultRead>> {
    Ok(server.za_vault_record(account_id).await?.filter(|read| {
        read.record.state == VaultState::PendingSetup
            && read.record.revision == record.revision
            // A new pending record may reuse the revision after deletion.
            && read.record.setup_token_hash == record.setup_token_hash
    }))
}

async fn za_abort_written_issuance(
    server: &Server,
    account_id: u32,
    record: &VaultRecord,
) -> trc::Result<Option<HttpResponse>> {
    if let Some(read) = za_read_own_issuance(server, account_id, record).await? {
        return za_abort_issuance(server, account_id, &read).await;
    }
    Ok(None)
}

/// Withdraw a pending issuance only while its bytes are unchanged and the
/// current Account lacks a marker. The same-store assertion also covers a
/// marker or other Account change between the read and the delete.
async fn za_abort_issuance(
    server: &Server,
    account_id: u32,
    read: &VaultRead,
) -> trc::Result<Option<HttpResponse>> {
    for _ in 0..PUBLISH_RETRIES {
        let account = za_registry_account(server, account_id).await?;
        if account.as_ref().is_some_and(RegistryAccount::has_marker) {
            return Ok(None);
        }
        #[cfg(feature = "test_mode")]
        common::za::setup_token_withdraw_pause_point(account_id).await;
        match server
            .za_vault_withdraw_issuance(account_id, read, account.map(|reg| reg.revision))
            .await
        {
            Ok(()) => return Ok(None),
            Err(err) if err.is_assertion_failure() => {
                if server
                    .za_vault_record(account_id)
                    .await?
                    .is_none_or(|current| current.cas != read.cas)
                {
                    return Ok(None);
                }
            }
            Err(err) => return Err(err),
        }
    }
    if za_registry_account(server, account_id)
        .await?
        .is_some_and(|reg| reg.has_marker())
    {
        return Ok(None);
    }
    trc::event!(
        Auth(trc::AuthEvent::Warning),
        AccountId = account_id,
        Details = "zero-access: the Account kept changing during setup-token withdrawal",
    );
    Ok(Some(json_with_status(
        StatusCode::SERVICE_UNAVAILABLE,
        ErrorResponse {
            error: "setup-token cleanup incomplete, retry",
        },
    )))
}

/// `setup` and `recover` verify their own credential without passing through
/// `Server::authenticate`, so they enforce its enabled-state rule themselves: an
/// account (or its tenant) without `Authenticate` is disabled. Called after the
/// credential check and before any write.
async fn za_assert_enabled(server: &Server, account_id: u32) -> trc::Result<()> {
    let token = server.access_token(account_id).await?.build();
    if token.has_permission(Permission::Authenticate) {
        Ok(())
    } else {
        Err(trc::SecurityEvent::Unauthorized
            .into_err()
            .details("zero-access: account disabled")
            .account_id(account_id))
    }
}

/// Refuses setup while the account holds ordinary plaintext, pending
/// tasks, passkey credentials, or masked addresses. A sole default calendar
/// created by the server (`create_default_calendar`) with
/// untouched preferences is not user data and is ignored; it is sealed by
/// its first write (spec 7.3).
async fn za_assert_no_data(server: &Server, account_id: u32) -> trc::Result<Option<HttpResponse>> {
    for collection in [
        Collection::CalendarEvent,
        Collection::CalendarEventNotification,
    ] {
        if server.za_has_documents(account_id, collection).await? {
            return Ok(Some(conflict("account already holds calendar data")));
        }
    }
    if za_has_user_calendars(server, account_id).await? {
        return Ok(Some(conflict("account already holds calendar data")));
    }
    // Mail ruling R46: a destroyed message's metadata archive (field 71),
    // blob link and search document stay until its unindex task runs, so
    // until then the account still holds that message's plaintext. The
    // search document is deleted in a separate, later write, which can fail
    // or be skipped after field 71 is gone; ruling R51 checks it below by
    // its `Document` key, the ground truth on the internal search store.
    if server
        .za_has_documents(account_id, Collection::Email)
        .await?
        || server
            .za_has_property(account_id, Collection::Email, EmailField::Metadata)
            .await?
    {
        return Ok(Some(conflict("account already holds mail")));
    }
    // Mail ruling R54: an index, unindex, thread-merge or iTIP task of the
    // account is still in the queue (pending, retrying, in flight or
    // failed). An index write in flight lands after the scans below, and a
    // retained merge task holds a short subject verbatim. Before R51's scan
    // on purpose: a worker that writes its document and clears its task
    // between the two scans would otherwise pass both. Setup never deletes
    // a task; the operator waits for pending ones and destroys failed ones.
    if server.za_has_tasks(account_id).await? {
        return Ok(Some(conflict("account has unfinished tasks")));
    }
    // Ruling 66 (the Task 6 review's F1): 1.0's object-metadata containers
    // (`Collection::Metadata`) of the account, in the clear: a mailbox's,
    // message's, Sieve script's or calendar's container, a server-level IMAP
    // annotation, any private container on its objects, one orphaned on a
    // destroyed document, and its own private containers on other accounts'
    // objects (address books, cards and files keep DAV's plaintext dead
    // properties). After R54's term, like the data scans below: a task that
    // wrote a container and cleared its queue entry between the two scans
    // would otherwise pass both. The request writers carry the
    // vault-absence assertion (`za_metadata_fence`), so none commits after
    // the pending record this check guards.
    if server.za_has_object_metadata(account_id).await? {
        return Ok(Some(conflict("account already holds object metadata")));
    }
    // Mail ruling R52: a sample written while the account was plain keeps
    // the message's blob linked and its sender and subject in the registry
    // until it expires; the operator deletes the account's samples first.
    if server.za_has_spam_samples(account_id).await? {
        return Ok(Some(conflict(
            "account already holds spam training samples",
        )));
    }
    // Mail ruling R51: an Email search document of the account outlived its
    // message. Internal search store only: any search store other than the
    // internal one (ElasticSearch, MeiliSearch, or a PostgreSQL or MySQL
    // search store) is not checked, a recorded limit.
    if server.za_has_email_search_documents(account_id).await? {
        return Ok(Some(conflict("account already holds mail")));
    }
    // Mail ruling R60: R51's scan for calendar documents, in the same
    // position after R54's queue term, so R54's ordering argument holds for
    // a calendar event's index write too (its document holds the summary,
    // description, location and participants). The same recorded limit.
    if server.za_has_calendar_search_documents(account_id).await? {
        return Ok(Some(conflict("account already holds calendar data")));
    }
    // Mail ruling R62: a Term or Index key of the account outlived its search
    // document (R51's `Document` key is not the whole index). After R60's (so
    // after R54's queue term); same recorded limit.
    if server.za_has_email_search_terms(account_id).await? {
        return Ok(Some(conflict("account already holds mail")));
    }
    if server.za_has_calendar_search_terms(account_id).await? {
        return Ok(Some(conflict("account already holds calendar data")));
    }
    // Passkeys and masked addresses. The passkey check reads the Account
    // fresh; the masked-record query is not a fresh read on FoundationDB, the
    // class of ruling R62's A4 limit, same recorded limit.
    if za_registry_account(server, account_id)
        .await?
        .is_some_and(|reg| reg.account.passkeys().next().is_some())
    {
        return Ok(Some(conflict("account already has credentials")));
    }
    if server
        .registry()
        .query::<RegistryObjectCounter>(
            RegistryQuery::new(ObjectType::MaskedEmail)
                .with_account(account_id)
                .with_limit(1),
        )
        .await?
        .0
        != 0
    {
        return Ok(Some(conflict("account already holds masked addresses")));
    }
    // Saved private working hours (Task 4), read fresh: a default record passes.
    if groupware::calendar::working_hours::za::za_has_working_hours(server, account_id).await? {
        return Ok(Some(conflict("account already holds working hours")));
    }
    Ok(None)
}

/// The display names `create_default_calendar` gives an account's default
/// calendar from the configured template: v1.2.3's, the template with
/// `{account}` replaced by the account name, and the released fork 0.4.0's
/// (base 1.0.3), `"{template} ({account})"`, which an account created before
/// the upgrade and still pending setup holds (Task 3 review C10). The two
/// agree for the generated defaults (0.4.0's "Stalwart Calendar", v1.2.3's
/// "Stalwart Calendar ({account})"), and differ for an operator's template
/// or a template a 0.4.0 store persisted.
fn za_default_display_names(template: &str, account: &str) -> [String; 2] {
    [
        template.replace(DISPLAY_NAME_ACCOUNT, account),
        format!("{template} ({account})"),
    ]
}

/// True when the account holds any calendar document other than a sole
/// untouched default calendar: the name `create_default_calendar` gives it,
/// no ACLs or dead properties, and at most the one preferences entry it
/// writes (display name as v1.2.3 or 0.4.0 wrote it, no description, color, default alerts or
/// time zone; a custom `calendar-timezone` is sealed material, spec 7.2).
async fn za_has_user_calendars(server: &Server, account_id: u32) -> trc::Result<bool> {
    let Some(default_name) = server.core.groupware.default_calendar_name.as_deref() else {
        return server
            .za_has_documents(account_id, Collection::Calendar)
            .await;
    };
    let Some(account) = server.try_account(account_id).await? else {
        return server
            .za_has_documents(account_id, Collection::Calendar)
            .await;
    };
    // The display names `create_default_calendar` writes, at v1.2.3 and at
    // the released fork 0.4.0.
    let expected_display = za_default_display_names(
        server
            .core
            .groupware
            .default_calendar_display_name
            .as_deref()
            .unwrap_or(default_name),
        account.name(),
    );
    let mut count = 0u32;
    let mut user_data = false;
    let mut default_id = None;
    server
        .archives(
            account_id,
            Collection::Calendar,
            Field::ARCHIVE,
            &(),
            |document_id, archive| {
                count += 1;
                let calendar = archive.unarchive::<Calendar>()?;
                let untouched = calendar.name.as_str() == default_name
                    && calendar.acls.is_empty()
                    && match calendar.preferences.as_slice() {
                        [] => true,
                        [prefs] => {
                            expected_display
                                .iter()
                                .any(|name| name.as_str() == prefs.name.as_str())
                                && prefs.description.is_none()
                                && prefs.color.is_none()
                                && prefs.default_alerts.is_empty()
                                && matches!(prefs.time_zone, ArchivedTimezone::Default)
                        }
                        _ => false,
                    };
                if untouched {
                    default_id = Some(document_id);
                } else {
                    user_data = true;
                }
                Ok(count < 2 && !user_data)
            },
        )
        .await
        .caused_by(trc::location!())?;
    if user_data || count > 1 {
        return Ok(true);
    }
    // 1.0 keeps a calendar's dead properties outside its archive, in its
    // shared metadata container (`Collection::Metadata`): the untouched
    // default calendar has none.
    match default_id {
        Some(document_id) => Ok(server
            .metadata_container(account_id, Collection::Calendar, document_id)
            .await?
            .is_some()),
        None => Ok(false),
    }
}

async fn za_setup(
    server: &Server,
    session: &HttpSessionData,
    request: SetupRequest,
) -> trc::Result<HttpResponse> {
    let Some(account_id) = server
        .account_id_from_email(&request.username, false)
        .await?
    else {
        return Err(za_auth_failure(server, session.remote_ip, &request.username).await);
    };
    let Some(read) = server.za_vault_record(account_id).await? else {
        return Err(za_auth_failure(server, session.remote_ip, &request.username).await);
    };
    if read.record.state != VaultState::PendingSetup {
        return za_refuse(
            server,
            session.remote_ip,
            &request.username,
            conflict("account is already active"),
        )
        .await;
    }
    let now = now() as i64;
    let presented = token_hash(&request.token);
    let token_ok = read.record.setup_token_expires >= now
        && bool::from(
            presented
                .as_slice()
                .ct_eq(read.record.setup_token_hash.as_slice()),
        );
    if !token_ok {
        return Err(za_auth_failure(server, session.remote_ip, &request.username).await);
    }
    za_assert_enabled(server, account_id).await?;
    za_check_new_password(server, &request.password, &request.username)?;
    // The token may be days old: data can have arrived since issuance.
    if let Some(response) = za_assert_no_data(server, account_id).await? {
        return Ok(response);
    }

    // Generate everything (spec 3). Nothing comes from an admin-supplied password.
    let mk = Secret::random();
    let indexed_to = server
        .store()
        .get_last_change_id(account_id, SyncCollection::Email.into())
        .await?
        .unwrap_or(0);
    let extra = ZaVaultExtra {
        field: PrincipalField::ZeroAccessSearch,
        value: za_setup_manifest(&derive_search_key(&mk), indexed_to),
    };
    let mut record = read.record.clone();
    za_set_password(&mut record, account_id, &mk, &request.password).await?;
    let recovery = za_set_recovery(&mut record, account_id, &mk);
    let (public, private) = generate_keypair();
    record.public_key = public.to_vec();
    record.private_key_wrap = wrap_key(&private, &mk, &aad(AAD_PRIVATE_KEY, account_id));
    record.state = VaultState::Active;
    record.setup_token_hash.clear();
    record.setup_token_expires = 0;

    // Single use: a concurrent duplicate loses the revision check.
    if let Err(response) = za_commit(
        server,
        account_id,
        &mut record,
        Some(&read),
        None,
        now,
        Some(extra),
    )
    .await?
    {
        return Ok(response);
    }
    Ok(json(RecoveryKeyResponse {
        recovery_key: recovery.encode(),
    }))
}

/// Re-derives the password root and rewraps MK; the recovery and
/// app-password wraps are untouched (spec 4.1).
async fn za_password(
    server: &Server,
    session: &HttpSessionData,
    request: PasswordRequest,
) -> trc::Result<HttpResponse> {
    let verified = match za_verify_primary(
        server,
        session,
        &request.username,
        &request.password,
        request.totp,
    )
    .await?
    {
        Ok(verified) => verified,
        Err(response) => return Ok(response),
    };
    za_check_new_password(server, &request.new_password, &request.username)?;
    let account_id = verified.account_id;
    let read = match za_reread_verified(server, &verified).await? {
        Ok(read) => read,
        Err(response) => return Ok(response),
    };
    let mut record = read.record.clone();
    za_set_password(
        &mut record,
        account_id,
        verified.keys.mk(),
        &request.new_password,
    )
    .await?;
    // Only on top of the verified generation (invariant 8).
    if let Err(response) = za_commit(
        server,
        account_id,
        &mut record,
        Some(&read),
        Some(verified.keys.generation),
        now() as i64,
        None,
    )
    .await?
    {
        return Ok(response);
    }
    Ok(ok())
}

/// Opens MK with the recovery key, then sets the new password and a fresh
/// recovery wrap and removes TOTP in one write; the old recovery key stops
/// working.
async fn za_recover(
    server: &Server,
    session: &HttpSessionData,
    request: RecoverRequest,
) -> trc::Result<HttpResponse> {
    let Some(account_id) = server
        .account_id_from_email(&request.username, false)
        .await?
    else {
        return Err(za_auth_failure(server, session.remote_ip, &request.username).await);
    };
    let Some(read) = server.za_vault_record(account_id).await? else {
        return Err(za_auth_failure(server, session.remote_ip, &request.username).await);
    };
    if read.record.state != VaultState::Active {
        return za_refuse(
            server,
            session.remote_ip,
            &request.username,
            conflict("account is not active"),
        )
        .await;
    }
    let Some(key) = RecoveryKey::parse(&request.recovery_key) else {
        return Err(za_auth_failure(server, session.remote_ip, &request.username).await);
    };
    let Ok(mk) = unwrap_key(
        &read.record.recovery_wrap,
        &derive_recovery_kek(key.as_bytes()),
        &aad(AAD_RECOVERY, account_id),
    ) else {
        return Err(za_auth_failure(server, session.remote_ip, &request.username).await);
    };
    za_assert_enabled(server, account_id).await?;
    za_check_new_password(server, &request.new_password, &request.username)?;
    let mut record = read.record.clone();
    za_set_password(&mut record, account_id, &mk, &request.new_password).await?;
    let new_key = za_set_recovery(&mut record, account_id, &mk);
    // The recovery key is the stronger factor: recovery also removes TOTP,
    // so a lost authenticator cannot lock the account (controller ruling).
    let totp_removed = record.totp_url.take().is_some();
    // Conditional on the record whose recovery wrap was opened: a concurrent
    // recovery with the same key loses the revision check.
    if let Err(response) = za_commit(
        server,
        account_id,
        &mut record,
        Some(&read),
        None,
        now() as i64,
        None,
    )
    .await?
    {
        return Ok(response);
    }
    Ok(json(RecoverResponse {
        recovery_key: new_key.encode(),
        totp_removed,
    }))
}

/// Fresh recovery wrap; the previous recovery key stops working.
async fn za_recovery_key(
    server: &Server,
    session: &HttpSessionData,
    request: CredentialsRequest,
) -> trc::Result<HttpResponse> {
    let verified = match za_verify_primary(
        server,
        session,
        &request.username,
        &request.password,
        request.totp,
    )
    .await?
    {
        Ok(verified) => verified,
        Err(response) => return Ok(response),
    };
    let account_id = verified.account_id;
    let read = match za_reread_verified(server, &verified).await? {
        Ok(read) => read,
        Err(response) => return Ok(response),
    };
    let mut record = read.record.clone();
    let new_key = za_set_recovery(&mut record, account_id, verified.keys.mk());
    // Only on top of the verified generation (invariant 8).
    if let Err(response) = za_commit(
        server,
        account_id,
        &mut record,
        Some(&read),
        Some(verified.keys.generation),
        now() as i64,
        None,
    )
    .await?
    {
        return Ok(response);
    }
    Ok(json(RecoveryKeyResponse {
        recovery_key: new_key.encode(),
    }))
}

/// Creates an app password (spec 4.1): the secret is generated as the
/// registry generates it, and published in three steps so that a registry
/// credential never outlives its wrap: (1) Pending wrap, (2) registry
/// credential, (3) wrap Published, conditional on the same Pending entry.
async fn za_app_password(
    server: &Server,
    session: &HttpSessionData,
    request: AppPasswordRequest,
) -> trc::Result<HttpResponse> {
    let verified = match za_verify_primary(
        server,
        session,
        &request.username,
        &request.password,
        request.totp,
    )
    .await?
    {
        Ok(verified) => verified,
        Err(response) => return Ok(response),
    };
    let description = request.description.trim();
    if description.is_empty() || description.len() > MAX_APP_PASSWORD_DESCRIPTION {
        return Err(bad_request(format!(
            "Description must be between 1 and {MAX_APP_PASSWORD_DESCRIPTION} bytes."
        )));
    }
    let account_id = verified.account_id;
    let Some(reg) = za_registry_account(server, account_id).await? else {
        return Ok(conflict("not a user account"));
    };
    let quota = server.object_quota(
        server.account(account_id).await?.object_quotas(),
        StorageQuota::MaxAppPasswords,
    );
    let existing = reg
        .account
        .credentials
        .values()
        .filter(|c| matches!(c, Credential::AppPassword(_)))
        .count();
    if existing >= quota as usize {
        return Ok(conflict("app password quota exceeded"));
    }
    let credential_id = reg.account.next_credential_id() as u32;
    let app_pass = AppPassword::new(credential_id);
    let secret_hash = hash_secret(
        &server.inner.data.password_verifier,
        server.core.network.security.password_hash_algorithm,
        app_pass.secret.to_vec(),
    )
    .await
    .caused_by(trc::location!())?;
    let publication_id = store::rand::random::<u64>();

    // (1) Pending wrap, on top of the verified generation (invariant 8).
    let read = match za_reread_verified(server, &verified).await? {
        Ok(read) => read,
        Err(response) => return Ok(response),
    };
    let created = now() as i64;
    let mut record = read.record.clone();
    // Pruning first: ids are reused once the highest credential is deleted,
    // and a stale Published wrap under a reused id is an orphan. Any wrap
    // left under the id belongs to a concurrent creation and is never
    // touched (spec 4.1).
    za_prune(server, &mut record, account_id, created).await?;
    if record.app_wrap(credential_id).is_some() {
        return Ok(conflict("app password publication in progress"));
    }
    record.app_wraps.push(AppWrap {
        credential_id,
        wrap: wrap_key(
            verified.keys.mk(),
            &derive_app_kek(&app_pass.secret, credential_id),
            &app_aad(account_id, credential_id),
        ),
        state: WrapState::Pending,
        created,
        publication_id,
    });
    if let Err(response) = za_commit(
        server,
        account_id,
        &mut record,
        Some(&read),
        Some(verified.keys.generation),
        created,
        None,
    )
    .await?
    {
        return Ok(response);
    }

    #[cfg(feature = "test_mode")]
    crate::auth::authenticate::za_test::publish_pause_point(account_id).await;

    // (2) Registry credential, as the registry mapping creates it.
    let mut account = reg.account.clone();
    account
        .credentials
        .push(Credential::AppPassword(SecondaryCredential {
            credential_id: Id::from(credential_id),
            description: description.to_string(),
            secret: secret_hash.clone(),
            created_at: UTCDateTime::now(),
            ..Default::default()
        }));
    let registered = za_registry_update(server, account_id, &reg, account, None).await;
    if !matches!(registered, Ok(true)) {
        za_withdraw_pending(server, account_id, credential_id, publication_id).await;
        return registered.and(Ok(conflict("registry write failed")));
    }

    #[cfg(feature = "test_mode")]
    crate::auth::authenticate::za_test::registered_pause_point(account_id).await;

    // (3) Publish. Unless it lands, the registry credential must not live
    // on, also when a store error interrupts it (best effort, then the error).
    let published = za_publish(server, account_id, credential_id, publication_id).await;
    if matches!(published, Ok(true)) {
        return Ok(json(AppPasswordResponse {
            app_password: app_pass.build(),
            credential_id,
        }));
    }
    za_withdraw_pending(server, account_id, credential_id, publication_id).await;
    za_delete_registry_credential_logged(server, account_id, credential_id, &secret_hash).await;
    published.and(Ok(conflict("app password publication failed")))
}

/// Step (3) of the publication: Published, conditional on the same Pending
/// entry. False when the entry is gone (pruned or revoked), when the
/// commit's pruning removed it (its registry credential vanished since step
/// (2)), or when every attempt lost a race.
async fn za_publish(
    server: &Server,
    account_id: u32,
    credential_id: u32,
    publication_id: u64,
) -> trc::Result<bool> {
    for _ in 0..PUBLISH_RETRIES {
        let Some(read) = server.za_vault_record(account_id).await? else {
            return Ok(false);
        };
        let mut record = read.record.clone();
        match record.app_wrap_mut(credential_id) {
            Some(wrap)
                if wrap.state == WrapState::Pending && wrap.publication_id == publication_id =>
            {
                wrap.state = WrapState::Published;
            }
            _ => return Ok(false),
        }
        // Without an expected revision the only refusal is a lost race.
        if za_commit(
            server,
            account_id,
            &mut record,
            Some(&read),
            None,
            now() as i64,
            None,
        )
        .await?
        .is_ok()
        {
            return Ok(record
                .app_wrap(credential_id)
                .is_some_and(|w| w.state == WrapState::Published));
        }
    }
    Ok(false)
}

/// Removes this publication's Pending wrap, conditional on it still being
/// that entry. Failure is logged: the wrap cannot log in, and pruning
/// removes it after `PENDING_WRAP_MAX_AGE_SECS`.
async fn za_withdraw_pending(
    server: &Server,
    account_id: u32,
    credential_id: u32,
    publication_id: u64,
) {
    let result = async {
        for _ in 0..PUBLISH_RETRIES {
            let Some(read) = server.za_vault_record(account_id).await? else {
                return Ok(true);
            };
            let mut record = read.record.clone();
            let before = record.app_wraps.len();
            record.app_wraps.retain(|w| {
                !(w.credential_id == credential_id
                    && w.state == WrapState::Pending
                    && w.publication_id == publication_id)
            });
            if record.app_wraps.len() == before {
                return Ok(true);
            }
            if za_commit(
                server,
                account_id,
                &mut record,
                Some(&read),
                None,
                now() as i64,
                None,
            )
            .await?
            .is_ok()
            {
                return Ok(true);
            }
        }
        trc::Result::Ok(false)
    }
    .await;
    match result {
        Ok(true) => (),
        Ok(false) => {
            trc::error!(
                trc::AuthEvent::Error
                    .into_err()
                    .account_id(account_id)
                    .id(credential_id)
                    .details("Zero-access: pending app-password wrap removal kept losing")
            );
        }
        Err(err) => {
            trc::error!(
                err.account_id(account_id)
                    .id(credential_id)
                    .details("Zero-access: pending app-password wrap removal failed")
            );
        }
    }
}

/// Registry credential delete, retried on a lost revision race. Each retry
/// re-reads the registry and matches the hashed secret too, so a
/// replacement under the same id is never deleted. Failure leaves a dead
/// credential (no Published wrap, so no login): logged, and reported as
/// false.
async fn za_delete_registry_credential_logged(
    server: &Server,
    account_id: u32,
    credential_id: u32,
    secret_hash: &str,
) -> bool {
    let mut result = Ok(false);
    for _ in 0..PUBLISH_RETRIES {
        result =
            za_delete_registry_credential(server, account_id, credential_id, secret_hash).await;
        if !matches!(result, Ok(false)) {
            break;
        }
    }
    match result {
        Ok(true) => true,
        Ok(false) => {
            trc::error!(
                trc::AuthEvent::Error
                    .into_err()
                    .account_id(account_id)
                    .id(credential_id)
                    .details("Zero-access: app-password registry credential delete rejected")
            );
            false
        }
        Err(err) => {
            trc::error!(
                err.account_id(account_id)
                    .id(credential_id)
                    .details("Zero-access: app-password registry credential delete failed")
            );
            false
        }
    }
}

/// Revokes an app password (spec 4.1): the wrap goes in one conditional
/// write on top of the verified generation, then the registry credential.
async fn za_app_password_revoke(
    server: &Server,
    session: &HttpSessionData,
    request: RevokeRequest,
) -> trc::Result<HttpResponse> {
    let verified = match za_verify_primary(
        server,
        session,
        &request.username,
        &request.password,
        request.totp,
    )
    .await?
    {
        Ok(verified) => verified,
        Err(response) => return Ok(response),
    };
    let account_id = verified.account_id;
    let read = match za_reread_verified(server, &verified).await? {
        Ok(read) => read,
        Err(response) => return Ok(response),
    };
    // The registry credential's hashed secret, read before the commit: the
    // delete removes only this credential, never a replacement that reuses
    // its id afterwards.
    let registry_secret = za_registry_account(server, account_id)
        .await?
        .and_then(|reg| {
            reg.account.credentials.values().find_map(|c| match c {
                Credential::AppPassword(c)
                    if c.credential_id.document_id() == request.credential_id =>
                {
                    Some(c.secret.clone())
                }
                _ => None,
            })
        });
    let mut record = read.record.clone();
    let before = record.app_wraps.len();
    record
        .app_wraps
        .retain(|w| w.credential_id != request.credential_id);
    if record.app_wraps.len() == before {
        // No wrap: a registry credential left by a publication that failed
        // after step (2) is dead (no login without a Published wrap), but it
        // holds a quota slot until deleted.
        let Some(secret_hash) = registry_secret else {
            return Ok(conflict("unknown app password"));
        };
        return Ok(
            if za_delete_registry_credential_logged(
                server,
                account_id,
                request.credential_id,
                &secret_hash,
            )
            .await
            {
                ok()
            } else {
                conflict("conflict")
            },
        );
    }
    // The commit invalidates cached authentication; from here the
    // credential cannot log in even if the registry delete fails (spec 4.3).
    if let Err(response) = za_commit(
        server,
        account_id,
        &mut record,
        Some(&read),
        Some(verified.keys.generation),
        now() as i64,
        None,
    )
    .await?
    {
        return Ok(response);
    }
    if let Some(secret_hash) = registry_secret {
        za_delete_registry_credential_logged(
            server,
            account_id,
            request.credential_id,
            &secret_hash,
        )
        .await;
    }
    Ok(ok())
}

/// Enrols, replaces or removes TOTP (spec 4.1): the password and, when
/// enrolled, the current code are verified, a new URL must be confirmed
/// with a current code of its own, then the new URL (or its removal) is
/// committed to the vault record in one conditional write.
/// Nothing is written to the registry, whose TOTP field stays empty.
async fn za_totp(
    server: &Server,
    session: &HttpSessionData,
    request: TotpRequest,
) -> trc::Result<HttpResponse> {
    // Removal is explicit: a client that omits the field changes nothing.
    let Some(otp_auth) = request.otp_auth else {
        return Err(bad_request(
            "otp_auth is required (URL to enrol or replace, null to remove).",
        ));
    };
    if otp_auth
        .as_ref()
        .is_some_and(|url| url.len() > MAX_OTP_AUTH_URL)
    {
        return Err(bad_request(format!(
            "otp_auth must be at most {MAX_OTP_AUTH_URL} bytes."
        )));
    }
    // Enrolment and replacement prove the new secret first (controller
    // ruling): a mistyped secret would otherwise lock the account.
    let confirm = request.confirm.filter(|code| !code.is_empty());
    if otp_auth.is_some() && confirm.is_none() {
        return Err(bad_request(
            "confirm is required: a current code generated from the new otp_auth.",
        ));
    }
    let verified = match za_verify_primary(
        server,
        session,
        &request.username,
        &request.password,
        request.totp,
    )
    .await?
    {
        Ok(verified) => verified,
        Err(response) => return Ok(response),
    };
    // The URL carries the secret: the error names neither it nor the
    // parser's message. An empty string is not a URL.
    if let Some(url) = &otp_auth {
        match verify_totp_code(url, confirm.as_deref().unwrap_or_default()) {
            Ok(true) => (),
            // A wrong confirmation is a wrong credential: delay and
            // fail2ban accounting like a wrong TOTP code (controller ruling).
            Ok(false) => {
                return Err(za_auth_failure(server, session.remote_ip, &request.username).await);
            }
            Err(_) => return Err(bad_request("otp_auth is not a valid otpauth:// URL.")),
        }
    }
    let account_id = verified.account_id;
    let read = match za_reread_verified(server, &verified).await? {
        Ok(read) => read,
        Err(response) => return Ok(response),
    };
    if read.record.totp_url == otp_auth {
        // Nothing to change (e.g. removal when not enrolled): no write, no
        // generation bump, no cache drop.
        return Ok(ok());
    }
    let mut record = read.record.clone();
    record.totp_url = otp_auth;
    // A fresh salt on every second-factor change, so the session binding
    // (D19) never returns to an earlier value: removing a factor would
    // otherwise restore the binding the enrolment ended (final review
    // FA-1). Same password, same MK: every other wrap still opens.
    za_set_password(
        &mut record,
        account_id,
        verified.keys.mk(),
        &request.password,
    )
    .await?;
    // Only on top of the verified generation (invariant 8); the commit
    // invalidates cached authentication, so a password-only login cached
    // before an enrolment does not outlive it.
    if let Err(response) = za_commit(
        server,
        account_id,
        &mut record,
        Some(&read),
        Some(verified.keys.generation),
        now() as i64,
        None,
    )
    .await?
    {
        return Ok(response);
    }
    Ok(ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ORIGIN: &str = "https://account.example.com";

    fn header_of(response: &HttpResponse, name: header::HeaderName) -> Option<&str> {
        response
            .headers()
            .and_then(|headers| headers.get(name))
            .map(|value| value.to_str().unwrap())
    }

    /// A rejected registry write is traced by its kind only, never with the
    /// result's payload, which can quote credential values.
    #[test]
    fn registry_rejections_are_named_without_their_payload() {
        use registry::{schema::prelude::Property, types::id::ObjectId};
        use store::registry::write::ForeignKeyScope;

        let object_id = ObjectId::new(ObjectType::Account, Id::from(7u32));
        let cases = [
            (RegistryWriteResult::Success(Id::from(7u32)), "success"),
            (
                RegistryWriteResult::CannotDeleteLinked {
                    object_id,
                    linked_objects: vec![object_id],
                },
                "cannot delete linked",
            ),
            (
                RegistryWriteResult::InvalidSingletonId,
                "invalid singleton id",
            ),
            (
                RegistryWriteResult::CannotDeleteSingleton,
                "cannot delete singleton",
            ),
            (RegistryWriteResult::NotFound { object_id }, "not found"),
            (
                RegistryWriteResult::InvalidForeignKey { object_id },
                "invalid foreign key",
            ),
            (
                RegistryWriteResult::ForeignKeyOutOfScope {
                    object_id,
                    scope: ForeignKeyScope::Account,
                },
                "foreign key out of scope",
            ),
            (
                RegistryWriteResult::PrimaryKeyConflict {
                    property: Property::Name,
                    existing_id: object_id,
                },
                "primary key conflict",
            ),
            (
                RegistryWriteResult::ValidationError { errors: Vec::new() },
                "validation error",
            ),
            (RegistryWriteResult::NotSupported, "not supported"),
        ];
        for (result, name) in cases {
            assert_eq!(registry_rejection(&result), name);
        }
    }

    #[test]
    fn vault_paths() {
        for path in ["/api/vault", "/api/vault/", "/api/vault/password"] {
            assert!(za_is_vault_path(path), "{path}");
        }
        for path in [
            "/",
            "/api",
            "/api/auth",
            "/api/vaults/x",
            "/x/api/vault",
            "/vault",
        ] {
            assert!(!za_is_vault_path(path), "{path}");
        }
    }

    #[test]
    fn cors_unset_changes_nothing() {
        let preflight = za_cors_preflight(None);
        assert_eq!(preflight.status(), StatusCode::NO_CONTENT);
        assert!(preflight.headers().is_none_or(|headers| {
            !headers
                .keys()
                .any(|name| name.as_str().starts_with("access-control-") || name == header::VARY)
        }));
        let response = za_with_cors(ok(), None);
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            header_of(&response, header::ACCESS_CONTROL_ALLOW_ORIGIN),
            None
        );
        assert_eq!(header_of(&response, header::VARY), None);
    }

    #[test]
    fn cors_set_allows_the_account_page() {
        let origin = HeaderValue::from_static(ORIGIN);
        let preflight = za_cors_preflight(Some(&origin));
        assert_eq!(preflight.status(), StatusCode::NO_CONTENT);
        for (name, value) in [
            (header::ACCESS_CONTROL_ALLOW_ORIGIN, ORIGIN),
            (header::ACCESS_CONTROL_ALLOW_METHODS, "POST, OPTIONS"),
            (
                header::ACCESS_CONTROL_ALLOW_HEADERS,
                "Content-Type, Authorization",
            ),
            (header::ACCESS_CONTROL_MAX_AGE, "600"),
            (header::VARY, "Origin"),
        ] {
            assert_eq!(header_of(&preflight, name), Some(value));
        }
        let response = za_with_cors(conflict("conflict"), Some(&origin));
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(
            header_of(&response, header::ACCESS_CONTROL_ALLOW_ORIGIN),
            Some(ORIGIN)
        );
        assert_eq!(header_of(&response, header::VARY), Some("Origin"));
    }

    /// Task 3 review C10: an untouched default calendar's display name is
    /// either form `create_default_calendar` wrote, v1.2.3's or the released
    /// fork 0.4.0's, and nothing else.
    #[test]
    fn default_calendar_display_names_cover_both_releases() {
        // The generated defaults: 0.4.0's template and v1.2.3's agree.
        let v040 = za_default_display_names("Stalwart Calendar", "alice");
        let v123 = za_default_display_names("Stalwart Calendar ({account})", "alice");
        assert!(v040.iter().any(|name| name == "Stalwart Calendar (alice)"));
        assert!(v123.iter().any(|name| name == "Stalwart Calendar (alice)"));
        // A template a 0.4.0 store persisted, or an operator's: v1.2.3 now
        // writes the template as it stands, 0.4.0 wrote it with the account.
        assert_eq!(
            za_default_display_names("Team", "alice"),
            ["Team".to_string(), "Team (alice)".to_string()]
        );
        // An operator's template naming the account.
        assert_eq!(
            za_default_display_names("{account}'s calendar", "alice"),
            [
                "alice's calendar".to_string(),
                "{account}'s calendar (alice)".to_string()
            ]
        );
        // Any other name is user data.
        for name in ["Team (bob)", "Stalwart Calendar", "Work"] {
            assert!(
                !za_default_display_names("Team", "alice")
                    .iter()
                    .any(|candidate| candidate == name),
                "{name}"
            );
        }
    }
}
