/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use common::{
    Server,
    auth::{AccessToken, AccountCache, oauth::scope::OAuthScopes},
};
use jmap_proto::request::capability::{
    Account, BaseCapabilities, Capabilities, Capability, CapabilityIds, EmptyCapabilities,
    PrincipalOwnerCapabilities, Session,
};
use registry::schema::enums::Permission;
use std::future::Future;
use trc::AddContext;
use types::id::Id;
use utils::map::vec_map::VecMap;

pub trait SessionHandler: Sync + Send {
    fn handle_session_resource(
        &self,
        base_url: String,
        access_token: &AccessToken,
    ) -> impl Future<Output = trc::Result<Session>> + Send;
}

pub trait JmapAccount {
    fn jmap_account(&self, access_token: &AccessToken, account_id: u32, name: String) -> Account;

    fn jmap_account_capabilities(
        &self,
        access_token: &AccessToken,
        account_id: u32,
    ) -> impl Iterator<Item = (Capability, Capabilities)>;
}

impl JmapAccount for Server {
    fn jmap_account(&self, access_token: &AccessToken, account_id: u32, name: String) -> Account {
        let mut account_capabilities =
            VecMap::with_capacity(self.core.jmap.capabilities.account.len() + 1);
        account_capabilities.extend(self.jmap_account_capabilities(access_token, account_id));
        account_capabilities.append(
            Capability::PrincipalsOwner,
            Capabilities::PrincipalsOwner(PrincipalOwnerCapabilities {
                account_id_for_principal: Id::from(access_token.account_id()),
                principal_id: Id::from(account_id),
            }),
        );
        Account {
            name,
            is_personal: account_id == access_token.account_id(),
            is_read_only: access_token.is_read_only(account_id),
            account_capabilities,
        }
    }

    fn jmap_account_capabilities(
        &self,
        access_token: &AccessToken,
        account_id: u32,
    ) -> impl Iterator<Item = (Capability, Capabilities)> {
        let base_capabilities = &self.core.jmap.capabilities;
        let is_owner = access_token.is_member(account_id);
        let current_user_principal_id = Some(Id::from(access_token.account_id()));
        let supports_private = access_token.has_permission(Permission::JmapMetadataPrivate);
        let capability_ids = access_token
            .account_capabilities(base_capabilities)
            .filter(|capability| {
                is_owner
                    || !matches!(
                        capability,
                        Capability::Submission
                            | Capability::Mdn
                            | Capability::VacationResponse
                            | Capability::Sieve
                            | Capability::Quota
                            | Capability::EmailPush
                            | Capability::Stalwart
                    )
            })
            .collect::<CapabilityIds>();

        Capability::all_capabilities()
            .iter()
            .copied()
            .filter(move |capability| capability_ids.contains(*capability))
            .filter_map(move |capability| {
                let create_permission = match capability {
                    Capability::Mail => Some(Permission::JmapMailboxCreate),
                    Capability::Contacts => Some(Permission::JmapAddressBookCreate),
                    Capability::Calendars => Some(Permission::JmapCalendarCreate),
                    Capability::FileNode => Some(Permission::JmapFileNodeCreate),
                    _ => None,
                };
                let may_create = is_owner
                    && create_permission
                        .is_none_or(|permission| access_token.has_permission(permission));
                let capabilities = match base_capabilities.account.get(&capability) {
                    Some(Capabilities::Metadata(metadata)) => Capabilities::Metadata(
                        metadata.to_account_capabilities(capability_ids, supports_private)?,
                    ),
                    Some(capabilities) => {
                        capabilities.to_account_capabilities(current_user_principal_id, may_create)
                    }
                    None => Capabilities::Empty(EmptyCapabilities::default()),
                };
                Some((capability, capabilities))
            })
    }
}

impl SessionHandler for Server {
    async fn handle_session_resource(
        &self,
        base_url: String,
        access_token: &AccessToken,
    ) -> trc::Result<Session> {
        let mut session = Session::new(base_url, &self.core.jmap.capabilities);
        session.set_state(access_token.session_state());
        if access_token.oauth_scopes().is_some() {
            for capability in Capability::all_capabilities() {
                if !access_token.allows_oauth_scopes(capability_scopes(*capability)) {
                    session.capabilities.remove(capability);
                }
            }
        }

        // Set primary account
        let account = self
            .account(access_token.account_id())
            .await
            .caused_by(trc::location!())?;
        session.username = account.name().to_string();
        let account_id = Id::from(access_token.account_id());
        // Task 6: no object metadata for key accounts; the 1.2.3 upgrade: no
        // MDN for a protected caller (`za_hidden_capability`).
        let primary_is_key = account.is_key_account();
        let caller_protected =
            za_mdn_protected(self, primary_is_key, access_token.account_id()).await?;
        let mut primary_account = self.jmap_account(
            access_token,
            access_token.account_id(),
            account.name().to_string(),
        );
        za_trim_account(
            &mut primary_account,
            primary_is_key,
            primary_is_key,
            caller_protected,
        );
        for capability in access_token
            .account_capabilities(&self.core.jmap.capabilities)
            .filter(|capability| {
                !za_hidden_capability(
                    primary_is_key,
                    primary_is_key,
                    caller_protected,
                    *capability,
                )
            })
        {
            if capability != Capability::Metadata
                || primary_account
                    .account_capabilities
                    .contains_key(&Capability::Metadata)
            {
                session.primary_accounts.append(capability, account_id);
            }
        }
        session.accounts.append(account_id, primary_account);

        // Add secondary accounts
        for &account_id in access_token.secondary_ids() {
            let Some(account) = self
                .try_account(account_id)
                .await
                .caused_by(trc::location!())?
            else {
                trc::event!(
                    Auth(trc::AuthEvent::Warning),
                    AccountId = account_id,
                    Reason = "Skipping orphan secondary account id in session",
                );
                continue;
            };
            let mut secondary =
                self.jmap_account(access_token, account_id, account.name().to_string());
            let mdn_hidden = caller_protected
                || za_mdn_account_protected(
                    self,
                    access_token,
                    &account,
                    secondary
                        .account_capabilities
                        .contains_key(&Capability::Mdn),
                )
                .await?;
            za_trim_account(
                &mut secondary,
                account.is_key_account(),
                primary_is_key,
                mdn_hidden,
            );
            session.accounts.append(Id::from(account_id), secondary);
        }

        if !session.accounts.values().any(|account| {
            account
                .account_capabilities
                .contains_key(&Capability::Metadata)
        }) {
            session.capabilities.remove(&Capability::Metadata);
        }

        Ok(session)
    }
}

trait AccountCapabilities {
    fn account_capabilities(
        &self,
        base_capabilities: &BaseCapabilities,
    ) -> impl Iterator<Item = Capability>;
}

impl AccountCapabilities for AccessToken {
    fn account_capabilities(
        &self,
        base_capabilities: &BaseCapabilities,
    ) -> impl Iterator<Item = Capability> {
        Capability::all_capabilities()
            .iter()
            .filter(move |capability| {
                let permission = match capability {
                    Capability::Mail | Capability::MailShare | Capability::EmailPush => {
                        Permission::JmapEmailGet
                    }
                    Capability::Submission | Capability::Mdn => {
                        Permission::JmapEmailSubmissionCreate
                    }
                    Capability::VacationResponse => Permission::JmapVacationResponseGet,
                    Capability::Contacts => Permission::JmapContactCardGet,
                    Capability::ContactsParse => Permission::JmapContactCardParse,
                    Capability::Calendars => Permission::JmapCalendarEventGet,
                    Capability::CalendarsParse => Permission::JmapCalendarEventParse,
                    Capability::Sieve => Permission::JmapSieveScriptGet,
                    Capability::Blob => Permission::JmapBlobGet,
                    Capability::Quota => Permission::JmapQuotaGet,
                    Capability::FileNode => Permission::JmapFileNodeGet,
                    Capability::Metadata
                        if base_capabilities
                            .account
                            .contains_key(&Capability::Metadata) =>
                    {
                        Permission::JmapMetadataGet
                    }
                    Capability::WebSocket
                    | Capability::Principals
                    | Capability::PrincipalsAvailability
                    | Capability::Stalwart => return true,
                    Capability::Core
                    | Capability::PrincipalsOwner
                    | Capability::WebPushVapid
                    | Capability::Metadata => {
                        return false;
                    }
                };
                self.has_permission(permission)
            })
            .filter(|capability| self.allows_oauth_scopes(capability_scopes(**capability)))
            .copied()
    }
}

pub fn capability_scopes(capability: Capability) -> OAuthScopes {
    match capability {
        Capability::Core => OAuthScopes::INTEROPERABLE | OAuthScopes::STALWART,
        Capability::Blob
        | Capability::Quota
        | Capability::Principals
        | Capability::PrincipalsOwner
        | Capability::WebSocket
        | Capability::WebPushVapid
        | Capability::Metadata => OAuthScopes::INTEROPERABLE,
        Capability::Mail
        | Capability::Submission
        | Capability::VacationResponse
        | Capability::Sieve
        | Capability::MailShare
        | Capability::EmailPush
        | Capability::Mdn => OAuthScopes::MAIL,
        Capability::Contacts | Capability::ContactsParse => OAuthScopes::CONTACTS,
        Capability::Calendars | Capability::CalendarsParse | Capability::PrincipalsAvailability => {
            OAuthScopes::CALENDARS
        }
        Capability::FileNode => OAuthScopes::FILES,
        Capability::Stalwart => OAuthScopes::STALWART,
    }
}

pub fn allowed_capabilities(access_token: &AccessToken, using: CapabilityIds) -> CapabilityIds {
    if access_token.oauth_scopes().is_none() {
        return using;
    }
    Capability::all_capabilities()
        .iter()
        .copied()
        .filter(|capability| {
            using.contains(*capability)
                && access_token.allows_oauth_scopes(capability_scopes(*capability))
        })
        .collect()
}

/// Whether an account object leaves `capability` out:
/// - Task 6: object metadata is refused for key accounts, as owner or as
///   caller (`api::metadata::za_metadata_refused`), so it is not offered when
///   the account is a key account (`account_is_key`) or the session's or
///   principal's caller is one (`caller_is_key`); when no account offers it,
///   upstream's rule drops the session's own metadata capability.
/// - The 1.2.3 upgrade (design, MDN row): `MDN/send` and `MDN/parse` answer
///   `forbidden` when the caller or the request account is protected,
///   pending or enrolled, so MDN is not offered either (`mdn_hidden`: the
///   caller is protected, or the account is, by `za_mdn_protected` and
///   `za_mdn_account_protected`). The session's own MDN capability stays:
///   the design restricts the account capabilities and `primaryAccounts`,
///   and upstream drops a session capability for want of an account only
///   for metadata, so a protected caller's session still names MDN while no
///   account object offers it.
pub(crate) fn za_hidden_capability(
    account_is_key: bool,
    caller_is_key: bool,
    mdn_hidden: bool,
    capability: Capability,
) -> bool {
    match capability {
        Capability::Metadata => account_is_key || caller_is_key,
        Capability::Mdn => mdn_hidden,
        _ => false,
    }
}

/// Removes the capabilities `za_hidden_capability` leaves out from a
/// session's account object.
fn za_trim_account(
    account: &mut Account,
    account_is_key: bool,
    caller_is_key: bool,
    mdn_hidden: bool,
) {
    for capability in Capability::all_capabilities() {
        if za_hidden_capability(account_is_key, caller_is_key, mdn_hidden, *capability) {
            account.account_capabilities.remove(capability);
        }
    }
}

/// Whether MDN's advertisement treats `account_id` as protected, as the MDN
/// methods do (`Server::za_is_protected_account`): the cached key flag, or,
/// when it is false, one fresh read of the account's vault record (a pending
/// record whose marker is not written, or a cache that has not seen it).
pub(crate) async fn za_mdn_protected(
    server: &Server,
    is_key: bool,
    account_id: u32,
) -> trc::Result<bool> {
    if is_key {
        Ok(true)
    } else {
        server.za_has_vault_record(account_id).await
    }
}

/// Whether an account object other than the caller's hides MDN because of
/// its own account. Upstream offers MDN only on an account the caller
/// `is_member` of: its own, a group (never pending or enrolled, since setup
/// is for user accounts only) or, for a holder of `Impersonate`, any account.
/// So the vault is read only for a user account other than the caller's
/// whose object still offers MDN (`offers_mdn`) and that is not cached as a
/// key account.
pub(crate) async fn za_mdn_account_protected(
    server: &Server,
    access_token: &AccessToken,
    account: &AccountCache,
    offers_mdn: bool,
) -> trc::Result<bool> {
    if account.is_key_account() {
        Ok(true)
    } else if offers_mdn
        && account.is_user_account()
        && account.account_id() != access_token.account_id()
    {
        server.za_has_vault_record(account.account_id()).await
    } else {
        Ok(false)
    }
}
