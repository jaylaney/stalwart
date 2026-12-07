/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use super::{delete_masked_fixture, insert_masked_fixture};
use crate::{
    utils::{
        account::Account,
        jmap::JmapResponse,
        server::TestServer,
        smtp::SmtpConnection,
        smtp_sink::SinkMessage,
        webdav::DummyWebDavClient,
        za::{inbox_ids, new_inbox_items, trigger_drain, wait_for_delivery, wait_for_queue},
    },
    za::{
        STRONG,
        drain::DrainOn,
        fanout::NO_REPLY,
        imip::{self, event, is_request_for, itip_mail},
        mail::{self, metadata_rows},
        uid_lease::put,
        user_permissions,
    },
};
use common::{network::RcptResolution, za::imip::ZaMailClass};
use hyper::StatusCode;
use registry::{
    schema::{
        prelude::{ObjectType, Property},
        structs::EmailAlias,
    },
    types::{datetime::UTCDateTime, id::ObjectId, list::List},
};
use serde_json::{Value, json};
use store::write::now;
use types::id::Id;

pub(super) struct Address {
    pub(super) id: Id,
    email: String,
}

pub(super) async fn impersonated_writes_use_stored_owner(test: &TestServer) {
    let admin = test.account("admin@example.com");
    let ordinary = admin
        .create_user_account(
            "upgrade-masked-admin-owner@example.com",
            STRONG,
            "Ordinary masked owner",
            &[],
            user_permissions(),
        )
        .await;
    let protected = admin
        .create_key_user_account(
            "upgrade-masked-legacy-owner@example.com",
            STRONG,
            "Legacy masked owner",
            &[],
            user_permissions(),
        )
        .await;
    let ordinary_mask = create(&ordinary).await.id;
    let protected_mask = insert_masked_fixture(test, &protected, false, None).await;
    let registry = test.server.registry();
    let protected_object = ObjectId::new(ObjectType::MaskedEmail, protected_mask);
    let before = registry
        .get(protected_object)
        .await
        .unwrap()
        .unwrap()
        .revision;

    // The request account is ordinary. The two stored masks have different owners.
    let updated = admin
        .jmap_method_calls(json!([["x:MaskedEmail/set", {
        "accountId": ordinary.id(),
        "update": {
            ordinary_mask.to_string(): {"description": "Ordinary edit"},
            protected_mask.to_string(): {"description": "Inert legacy edit"},
        },
    }, "masked-update"]]))
        .await;
    assert_eq!(updated.name_at(0), "x:MaskedEmail/set");
    assert_eq!(updated.call_id_at(0), "masked-update");
    updated.updated_id(ordinary_mask);
    assert_eq!(
        updated.not_updated(&protected_mask.to_string())["type"],
        "forbidden"
    );

    let destroyed = admin
        .jmap_method_calls(json!([["x:MaskedEmail/set", {
        "accountId": ordinary.id(), "destroy": [ordinary_mask, protected_mask],
    }, "masked-destroy"]]))
        .await;
    assert_eq!(destroyed.name_at(0), "x:MaskedEmail/set");
    assert_eq!(destroyed.call_id_at(0), "masked-destroy");
    destroyed.assert_destroyed(&[ordinary_mask]);
    assert_eq!(
        destroyed.not_destroyed(&protected_mask.to_string())["type"],
        "forbidden"
    );
    assert!(
        registry
            .get(ObjectId::new(ObjectType::MaskedEmail, ordinary_mask))
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        registry
            .get(protected_object)
            .await
            .unwrap()
            .unwrap()
            .revision,
        before
    );

    delete_masked_fixture(test, protected_mask).await;
    admin.destroy_account(protected).await;
    admin.destroy_account(ordinary).await;
}

pub(super) async fn masked_catch_all_preserves_direct_address_precedence(test: &TestServer) {
    const DOMAIN: &str = "upgrade-masked-catchall.test";
    const ABSENT: &str = "absent@upgrade-masked-catchall.test";
    const DISABLED: &str = "disabled@upgrade-masked-catchall.test";
    let admin = test.account("admin@example.com");
    let domain = admin.create_domain(DOMAIN).await;
    let direct = admin
        .create_user_account(
            "direct@upgrade-masked-catchall.test",
            STRONG,
            "Direct address control",
            &[],
            user_permissions(),
        )
        .await;
    let catch_all = admin
        .create_user_account(
            "upgrade-masked-catchall-owner@example.com",
            STRONG,
            "Masked catch-all owner",
            &[],
            user_permissions(),
        )
        .await;
    let masked = create(&catch_all).await;
    admin.registry_update_object(ObjectType::Account, direct.id(), json!({
        Property::Aliases: List::from_iter([EmailAlias {
            name: "disabled".to_owned(), domain_id: domain, enable: false, description: None,
        }]),
    })).await;
    admin
        .registry_update_object(
            ObjectType::Domain,
            domain,
            json!({
                "catchAllAddress": masked.email,
            }),
        )
        .await;

    assert!(matches!(
        test.server.rcpt_resolve(ABSENT, true, 0).await.unwrap(),
        RcptResolution::Rewrite(address) if address == catch_all.name()
    ));
    assert_eq!(
        test.server.za_mail_class(ABSENT).await.unwrap(),
        ZaMailClass::Account(catch_all.id().document_id())
    );
    assert_eq!(
        test.server.za_mail_class(direct.name()).await.unwrap(),
        ZaMailClass::Account(direct.id().document_id())
    );
    assert_eq!(
        test.server.za_mail_class(DISABLED).await.unwrap(),
        ZaMailClass::Withheld
    );
    catch_all
        .jmap_method_call(
            "x:MaskedEmail/set",
            json!({
                "accountId": catch_all.id(), "update": {masked.id.to_string(): {"enable": false}},
            }),
        )
        .await
        .updated_id(masked.id);
    assert_eq!(
        test.server.za_mail_class(ABSENT).await.unwrap(),
        ZaMailClass::Withheld
    );

    destroy(&catch_all, masked.id).await;
    admin.destroy_account(catch_all).await;
    admin.destroy_account(direct).await;
    admin
        .registry_destroy(ObjectType::Domain, [domain])
        .await
        .assert_destroyed(&[domain]);
}

pub(super) async fn ordinary_masked_delivery_and_scheduling(test: &TestServer) {
    let admin = test.account("admin@example.com");
    let recipient = admin
        .create_user_account(
            "upgrade-masked-delivery-recipient@example.com",
            STRONG,
            "Masked delivery recipient",
            &[],
            user_permissions(),
        )
        .await;
    let id = recipient.id().document_id();
    let address = create(&recipient).await;
    assert_eq!(
        test.server.za_mail_class(&address.email).await.unwrap(),
        ZaMailClass::Account(id)
    );
    let before = mail::message_ids(test, id).await;
    mail::deliver(test, "dmarc-masked-mail@remote.test", &address.email, &format!(
        "From: dmarc-masked-mail@remote.test\r\nTo: {}\r\nSubject: Upgrade masked delivery\r\n\r\nDisposable fixture.\r\n",
        address.email,
    )).await;
    mail::new_message(test, id, &before).await;

    let disabled = create(&recipient).await;
    recipient
        .jmap_method_call(
            "x:MaskedEmail/set",
            json!({
                "accountId": recipient.id(), "update": {disabled.id.to_string(): {"enable": false}},
            }),
        )
        .await
        .updated_id(disabled.id);
    let expired = creation_response_with_expiry(
        &recipient,
        &recipient,
        Some(UTCDateTime::from_timestamp(now() as i64 - 60)),
    )
    .await;
    let expired = created_address(expired);
    let mut lmtp = SmtpConnection::connect().await;
    lmtp.mail_from("dmarc-masked-mail@remote.test", 2).await;
    for inactive in [&disabled, &expired] {
        assert_eq!(
            test.server.za_mail_class(&inactive.email).await.unwrap(),
            ZaMailClass::Withheld
        );
        lmtp.rcpt_to(&inactive.email, 5).await;
    }

    let organizer = admin
        .create_key_user_account(
            "upgrade-masked-schedule-organizer@example.com",
            STRONG,
            "Masked schedule organizer",
            &[],
            user_permissions(),
        )
        .await;
    let _drain = DrainOn::new();
    let uid = "upgrade-masked-request-refresh";
    let href = format!(
        "/dav/cal/{}/default/{uid}.ics",
        organizer.name().replace('@', "%40")
    );
    let event = event(uid, organizer.name(), &[&address.email], 0, "");
    let before = mail::message_ids(test, id).await;
    assert_eq!(
        put(organizer.name(), STRONG, href.clone(), event.clone()).await,
        201
    );
    wait_for_delivery(test).await;
    assert_one_request(test, id, &before, uid).await;

    let before_mail = mail::message_ids(test, id).await;
    let before_inbox = inbox_ids(test, organizer.id().document_id()).await;
    imip::deliver(
        "dmarc-masked-refresh@remote.test",
        organizer.name(),
        &itip_mail(&address.email, organizer.name(), "REFRESH", &event),
    )
    .await;
    wait_for_queue(test).await;
    assert_eq!(
        new_inbox_items(test, organizer.id().document_id(), &before_inbox)
            .await
            .len(),
        1
    );
    assert_eq!(trigger_drain(organizer.name(), STRONG).await, 207);
    wait_for_delivery(test).await;
    assert_one_request(test, id, &before_mail, uid).await;
    assert!(
        new_inbox_items(test, organizer.id().document_id(), &before_inbox)
            .await
            .is_empty()
    );

    let calendar = DummyWebDavClient::new(
        organizer.id().document_id(),
        organizer.name(),
        STRONG,
        organizer.name(),
    );
    calendar
        .request_with_headers("DELETE", &href, [NO_REPLY], "")
        .await
        .with_status(StatusCode::NO_CONTENT);
    for masked in [address, disabled, expired] {
        destroy(&recipient, masked.id).await;
    }
    admin.destroy_account(recipient).await;
    admin.destroy_account(organizer).await;
}

async fn assert_one_request(test: &TestServer, owner: u32, before: &[u32], uid: &str) {
    let rows: Vec<_> = metadata_rows(test, owner)
        .await
        .into_iter()
        .filter(|(id, _)| !before.contains(id))
        .collect();
    assert_eq!(
        rows.len(),
        1,
        "one invitation email must reach the masked recipient"
    );
    let hash = rows[0].1.unarchive().unwrap().blob_hash();
    let message = SinkMessage {
        mail_from: String::new(),
        rcpt_to: Vec::new(),
        data: mail::stored_blob(test, &hash).await,
    };
    assert!(is_request_for(&message, uid));
}

pub(super) async fn create(owner: &Account) -> Address {
    created_address(creation_response(owner, owner).await)
}

pub(super) async fn creation_response(caller: &Account, owner: &Account) -> JmapResponse {
    creation_response_with_expiry(caller, owner, None).await
}

async fn creation_response_with_expiry(
    caller: &Account,
    owner: &Account,
    expires_at: Option<UTCDateTime>,
) -> JmapResponse {
    let mut entry = json!({"description": "Upgrade masked fixture", "emailDomain": "example.com"});
    if let Some(expires_at) = expires_at {
        entry["expiresAt"] = Value::String(expires_at.to_string());
    }
    caller
        .jmap_method_call(
            "x:MaskedEmail/set",
            json!({
                "accountId": owner.id(), "create": {"i0": entry},
            }),
        )
        .await
}

fn created_address(response: JmapResponse) -> Address {
    Address {
        id: response.created_id(0),
        email: response.created(0)["email"]
            .as_str()
            .expect("masked email address")
            .to_owned(),
    }
}

pub(super) async fn destroy(owner: &Account, id: Id) {
    owner
        .jmap_method_call(
            "x:MaskedEmail/set",
            json!({
                "accountId": owner.id(), "destroy": [id],
            }),
        )
        .await
        .assert_destroyed(&[id]);
}
