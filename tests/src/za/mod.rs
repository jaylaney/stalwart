/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use crate::utils::server::{TestServer, TestServerBuilder};
use ::registry::schema::{
    enums::{ClientIpSource, NetworkListenerProtocol, Permission},
    prelude::Property,
    structs::{Expression, Http, Imap, MtaStageAuth, Rate},
};
use ::registry::types::duration::Duration;
use common::za::test_hooks;

pub mod app_password;
pub mod cache_swap;
pub mod caches;
pub mod cors;
pub mod dav_gate;
pub mod dav_seal;
pub mod disabled;
pub mod drain;
pub mod drain_limits;
pub mod expansion;
#[cfg(feature = "sqlite")]
pub mod external_directory;
pub mod fanout;
pub mod gating;
pub mod imip;
pub mod inbox;
pub mod index_task;
pub mod jmap_calendar;
pub mod leak;
pub mod leak_search;
pub mod mail;
pub mod pairs;
pub mod password;
pub mod pinning;
pub mod raw_input;
pub mod registry;
pub mod reply;
pub mod search_bench;
pub mod setup;
pub mod sharing;
pub mod sharing_move_atomic;
pub mod sharing_races;
pub mod sharing_review;
pub mod sharing_tombstones;
pub mod sweep;
pub mod tokens;
pub mod totp;
pub mod tracing;
pub mod uid_lease;
mod upgrade_http_auth_cache;
mod upgrade_open_session_renewal;
mod upgrade_passkey_masked;
mod upgrade_stream_renewal;
mod upgrade_working_hours;
pub mod websocket;

pub const STRONG: &str = "correct horse battery staple 1";

/// Origin of the account page, allowed by CORS on `/api/vault/*`.
pub const ACCOUNT_PAGE_ORIGIN: &str = "https://account.example.com";

#[tokio::test(flavor = "multi_thread")]
pub async fn za_tests() {
    let mut test = TestServerBuilder::new("za_tests")
        .await
        .with_default_listeners()
        .await
        // Submission over implicit TLS, for the raw-input trace tests.
        .with_listener(
            NetworkListenerProtocol::Smtp,
            "submissions",
            raw_input::SUBMISSION_PORT,
            true,
        )
        .await
        .build()
        .await;

    let admin = test.create_admin_account("admin@example.com").await;
    // An ordinary account with a password, used as the ineligible case and
    // as the non-admin caller.
    let plain = admin
        .create_user_account(
            "plain@example.com",
            "plain secret with entropy 9",
            "Plain User",
            &[],
            vec![Permission::UnlimitedRequests, Permission::UnlimitedUploads],
        )
        .await;
    // Forwarded addresses let the fail2ban test use its own client address.
    // The vault modules send well over upstream's default of 100 anonymous
    // requests per minute from one address; raise the limit for the suite.
    admin
        .registry_update_setting(
            Http {
                client_ip_source: ClientIpSource::XForwardedFor,
                rate_limit_anonymous: Some(Rate {
                    count: 10000,
                    period: Duration::from_millis(60000),
                }),
                ..Default::default()
            },
            &[Property::ClientIpSource, Property::RateLimitAnonymous],
        )
        .await;
    // The cache module logs a key account in over plain-text IMAP.
    admin
        .registry_update_setting(
            Imap {
                allow_plain_text_auth: true,
                ..Default::default()
            },
            &[Property::AllowPlainTextAuth],
        )
        .await;
    // The mail modules deliver over the LMTP listener without authenticating
    // (`mail::deliver`); every other listener keeps upstream's requirement.
    admin
        .registry_update_setting(
            MtaStageAuth {
                require: Expression {
                    else_: "local_port != 25 && local_port != 11200".to_string(),
                    ..Default::default()
                },
                ..Default::default()
            },
            &[Property::Require],
        )
        .await;
    // Release 5: every recipient outside the local domains goes to the
    // suite's SMTP sink (iMIP spec 8.2).
    imip::route_outside_mail(&admin, &test.server).await;
    admin.reload_settings().await;
    test.insert_account(plain);
    test.insert_account(admin);
    // Plan 10: the drain runs on every DAV request of a key account. The
    // plan 8 and 9 modules read pending items at store level, so the suite
    // skips every account's drain; the drain modules turn it on (`DrainOn`).
    test_hooks::set_drain_skip(test_hooks::DRAIN_SKIP_ALL);

    upgrade_passkey_masked::upgrade_passkey_and_masked_setup(&test).await;
    upgrade_working_hours::upgrade_working_hours_setup_and_availability(&test).await;
    setup::test(&mut test).await;
    setup::test_data_check(&mut test).await;
    setup::test_grants_die_with_the_marker(&mut test).await;
    setup::test_setup_token_concurrency(&mut test).await;
    disabled::test(&mut test).await;
    password::test(&mut test).await;
    app_password::test(&mut test).await;
    totp::test(&mut test).await;
    registry::test(&mut test).await;
    #[cfg(feature = "sqlite")]
    external_directory::test(&mut test).await;
    cors::test(&mut test).await;
    upgrade_http_auth_cache::test(&mut test).await;
    caches::test(&mut test).await;
    dav_gate::test(&mut test).await;
    dav_seal::test(&mut test).await;
    dav_seal::test_reports(&mut test).await;
    dav_seal::test_collections(&mut test).await;
    dav_seal::test_conditional(&mut test).await;
    dav_seal::test_legacy(&mut test).await;
    dav_seal::test_dead_properties(&mut test).await;
    dav_seal::split_metadata_only_update_keeps_sealed_content(&mut test).await;
    fanout::test_task_queue(&mut test).await;
    fanout::test(&mut test).await;
    fanout::test_failures(&mut test).await;
    fanout::test_plain_owner(&mut test).await;
    fanout::test_storage_guards(&mut test).await;
    reply::test(&mut test).await;
    uid_lease::test(&mut test).await;
    drain::test(&mut test).await;
    drain::test_reply(&mut test).await;
    drain::test_adoption(&mut test).await;
    drain::test_lease(&mut test).await;
    drain::test_cursor(&mut test).await;
    drain::test_errors(&mut test).await;
    drain::incoming_timezone_update_survives_seal(&mut test).await;
    drain_limits::test(&mut test).await;
    pinning::test(&mut test).await;
    imip::inbound::test(&mut test).await;
    imip::outbound::test(&mut test).await;
    imip::oracle::test(&mut test).await;
    imip::traces::test(&mut test).await;
    sharing_move_atomic::test(&mut test).await;
    sharing_tombstones::test(&mut test).await;
    sharing_review::test(&mut test).await;
    sharing::test(&mut test).await;
    sharing::sharing_class_differential(&mut test).await;
    sharing::sharing_class_inbound(&mut test).await;
    sharing::cleanup_cannot_restore_revoked_ring(&mut test).await;
    sharing::revoke_cleanup_does_not_rewrite_sealed_event(&mut test).await;
    sharing::conversion_carries_dead_property_containers(&mut test).await;
    sharing_races::test(&mut test).await;
    tokens::test(&mut test).await;
    jmap_calendar::pipeline::test(&mut test).await;
    jmap_calendar::events::test(&mut test).await;
    jmap_calendar::calendars::test(&mut test).await;
    jmap_calendar::query::test(&mut test).await;
    jmap_calendar::scheduling::test(&mut test).await;
    jmap_calendar::sharing::test(&mut test).await;
    jmap_calendar::refusals::test(&mut test).await;
    jmap_calendar::oracle::test(&mut test).await;
    sweep::test(&mut test).await;
    tracing::test(&mut test).await;
    raw_input::test(&mut test).await;
    expansion::test(&mut test).await;
    gating::test(&mut test).await;
    gating::test_scheduling(&mut test).await;
    gating::test_metadata(&mut test).await;
    websocket::test(&mut test).await;
    pairs::test(&mut test).await;
    inbox::test(&mut test).await;
    inbox::test_sync(&mut test).await;
    inbox::test_expiry(&mut test).await;
    leak::test_drain(&mut test).await;
    leak::test_pins(&mut test).await;
    leak::test_mail(&mut test).await;
    leak_search::test(&mut test).await;
    leak::test_imip(&mut test).await;
    leak::test_jmap_calendars(&mut test).await;
    leak::test_codec(&mut test).await;
    leak::test(&mut test).await;
    leak::test_index_control(&mut test).await;
    index_task::test(&mut test).await;
    index_task::test_sealed_archive(&mut test).await;
    index_task::test_destroyed_stub(&mut test).await;
    index_task::test_reindex(&mut test).await;
    index_task::test_attachment_indexer(&mut test).await;
    index_task::test_blob_recode_keeps_sealed(&mut test).await;
    index_task::test_index_retry(&mut test).await;
    index_task::test_mid_pass_provisioning(&mut test).await;
    mail::login::test(&mut test).await;
    upgrade_open_session_renewal::test(&mut test).await;
    upgrade_stream_renewal::test(&mut test).await;
    mail::delivery::test(&mut test).await;
    mail::writes::test(&mut test).await;
    mail::fence::test(&mut test).await;
    mail::reads::test(&mut test).await;
    mail::uploads::test(&mut test).await;
    mail::gates::test(&mut test).await;
    mail::search::test(&mut test).await;
    mail::threads::test(&mut test).await;
    mail::cache_idle::test(&mut test).await;
    mail::index::test(&mut test).await;
    mail::differential::test(&mut test).await;
    mail::traces::test(&mut test).await;
    mail::gateway::test(&mut test).await;
    // Last: part 6a expects this case to reproduce a recorded residual (the
    // destroy window), and a failure here loses no other module.
    index_task::test_mid_pass_deletion(&mut test).await;

    let mut search_inventories = Vec::new();
    for account in test
        .accounts
        .values()
        .filter(|account| account.recovery_key.is_some())
    {
        let id = account.id().document_id();
        let links = crate::utils::za::principal_blob_links(&test, id).await;
        if !links.is_empty() {
            assert!(crate::utils::za::manifest_bytes(&test, id).await.is_some());
            search_inventories.push((id, links));
        }
    }
    assert!(!search_inventories.is_empty());
    destroy_key_accounts(&test).await;
    crate::utils::za::expire_and_purge_blobs(&test, test.account("admin@example.com")).await;
    leak::purge_blobs(&test).await;
    for (id, links) in search_inventories {
        assert!(crate::utils::za::manifest_bytes(&test, id).await.is_none());
        assert!(
            crate::utils::za::principal_blob_links(&test, id)
                .await
                .is_empty()
        );
        for (hash, _) in links {
            assert!(
                test.server
                    .get_blob(hash.as_slice(), 0..usize::MAX)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
    }
    test.assert_is_empty().await;
    test_hooks::clear_drain_skip(test_hooks::DRAIN_SKIP_ALL);

    if test.is_reset() {
        test.temp_dir.delete();
    }
}

pub fn user_permissions() -> Vec<Permission> {
    vec![
        Permission::UnlimitedRequests,
        Permission::UnlimitedUploads,
        Permission::DavPrincipalList,
        Permission::DavPrincipalSearch,
    ]
}

/// `assert_is_empty` allows a vault record only while its account exists;
/// destroying every key account at the end checks that none outlives it.
pub async fn destroy_key_accounts(test: &TestServer) {
    let admin = test.account("admin@example.com");
    let accounts: Vec<_> = test
        .accounts
        .values()
        .filter(|a| a.recovery_key.is_some())
        .cloned()
        .collect();
    for account in accounts {
        admin.destroy_account(account).await;
    }
    test.wait_for_tasks().await;
}
