/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! Zero-access fork: a key account's CalDAV PUT.
//!
//! Upstream 1.2 moved the PUT handler's body into the shared calendar writer
//! (`groupware::calendar::write::EventWriter`). A key account's calendar data
//! is written only by `groupware::calendar::pipeline` (release 6 invariant
//! 57), so `handle_calendar_update_request` diverts a key account here before
//! that writer is built. This module keeps the 1.1 handler's checks, in the
//! 1.1 order, around the pipeline's steps (the target's unsealed view, the
//! SEQUENCE floor, the sealed scheduling and the commit), exactly as the fork
//! hooked them into upstream's handler before 1.2.

use super::{
    CalendarEventView, assert_event_privacy_access, user_data_error, za_roles, za_write_contexts,
};
use crate::{
    DavError, DavErrorCondition, DavMethod,
    common::{
        create::{created_concurrently, keyed_event_path_exists, lock_keyed_event_create},
        lock::{LockRequestHandler, ResourceState},
    },
    file::DavFileResource,
};
use calcard::{
    common::timezone::Tz,
    icalendar::{ICalendar, ICalendarComponentType},
};
use common::{ArchivedDavName, DavName, GroupwareResources, Server, auth::AccessToken};
use dav_proto::{
    RequestHeaders, Return,
    schema::{property::Rfc1123DateTime, response::CalCondition},
};
// SPDX-SnippetBegin
// SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
// SPDX-License-Identifier: LicenseRef-SEL
#[cfg(feature = "enterprise")]
use groupware::SizeWriter;
// SPDX-SnippetEnd
use groupware::calendar::{
    CalendarEvent, CalendarEventContent, CalendarEventData, SupportedComponent,
    alerts::{DefaultAlerts, DefaultAlertsResolver, DefaultAlertsView, ICalendarDefaultAlerts},
    attendee_view::AttendeeViewResolver,
    compare::ComparisonScope,
    identity::ParticipantIdentityAddresses,
    pipeline::{
        ZaScheduling,
        create::{ZaEventCreate, za_create_event},
        error::ZaPipelineError,
        placement::ZaPlacementContexts,
        schedule::{za_schedule_create, za_schedule_update},
        uid::za_take_uid_lease,
        update::{ZaEventUpdate, za_commit_update, za_update_target},
    },
    privacy::{EventViewer, ICalendarPrivacy},
    rights::{EventAcl, EventChanges},
    schedule::{EventAlarmScheduler, EventAlarmUsers},
    sequence_floor::za_sequence_floor,
    user::{ICalendarUserData, UserDataView},
    write::SupportedComponents,
};
use http_proto::HttpResponse;
use hyper::StatusCode;
use registry::schema::enums::StorageQuota;
use std::sync::Arc;
use store::write::now;
use trc::AddContext;
use types::{acl::Acl, collection::Collection, field::CalendarEventField};
use utils::map::bitmap::Bitmap;
use vault::session::SessionKeys;

/// The PUT's request, as `handle_calendar_update_request` parsed and checked
/// it before diverting a key account.
pub(super) struct ZaPut<'x> {
    pub headers: &'x RequestHeaders<'x>,
    pub bytes: &'x [u8],
    pub account_id: u32,
    pub resource_name: &'x str,
    pub collection: Collection,
    pub resources: &'x Arc<GroupwareResources>,
    pub keys: &'x Arc<SessionKeys>,
}

/// A key account's PUT of an existing event or of a new one.
pub(super) async fn za_calendar_put(
    server: &Server,
    access_token: &AccessToken,
    put: ZaPut<'_>,
    ical: ICalendar,
) -> crate::Result<HttpResponse> {
    let roles = za_roles(server, access_token, put.account_id).await?;
    if let Some(resource) = put.resources.by_path(put.resource_name) {
        if resource.is_container() {
            return Err(DavError::Code(StatusCode::METHOD_NOT_ALLOWED));
        }
        za_put_existing(
            server,
            access_token,
            ical,
            &put,
            &roles,
            ZaExisting {
                parent_id: resource.parent_id().unwrap(),
                document_id: resource.document_id(),
                event_flags: resource.resource.event_flags(),
                href: put.resources.format_resource(resource),
            },
        )
        .await
    } else if let Some((Some(parent), name)) = put.resources.map_parent(put.resource_name) {
        if !parent.is_container() {
            return Err(DavError::Code(StatusCode::METHOD_NOT_ALLOWED));
        }
        za_put_new(
            server,
            access_token,
            ical,
            &put,
            &roles,
            parent.document_id(),
            name,
        )
        .await
    } else {
        Err(DavError::Code(StatusCode::CONFLICT))
    }
}

/// The stored event a PUT addresses.
struct ZaExisting {
    parent_id: u32,
    document_id: u32,
    event_flags: Option<u16>,
    href: String,
}

async fn za_put_existing(
    server: &Server,
    access_token: &AccessToken,
    mut ical: ICalendar,
    put: &ZaPut<'_>,
    roles: &super::ZaRoles,
    existing: ZaExisting,
) -> crate::Result<HttpResponse> {
    let account_id = put.account_id;
    let resources = put.resources;
    let headers = put.headers;
    let ZaExisting {
        parent_id,
        document_id,
        event_flags,
        href,
    } = existing;
    let personal_id = access_token.personal_id(account_id, Collection::Calendar);

    // Validate ACL
    let is_owner = access_token.is_member(account_id);
    if !is_owner
        && !resources.has_access_to_container(
            access_token,
            parent_id,
            Bitmap::from_iter([
                Acl::ModifyItems,
                Acl::ModifyItemsOwn,
                Acl::ModifyPrivateProperties,
                Acl::ModifyRSVP,
            ]),
        )
    {
        return Err(DavError::Code(StatusCode::FORBIDDEN));
    }
    let viewer = EventViewer::new(is_owner);
    assert_event_privacy_access(event_flags, viewer)?;
    if !ical.privacy().may_be_set_by(viewer) {
        return Err(DavError::Code(StatusCode::FORBIDDEN));
    }

    // Update
    let (event_, content_) = server
        .archive_and_field(
            account_id,
            Collection::CalendarEvent,
            document_id,
            CalendarEventField::Content.field(),
        )
        .await
        .caused_by(trc::location!())?;
    let event_ = event_.ok_or(DavError::Code(StatusCode::NOT_FOUND))?;
    let event = event_
        .to_unarchived::<CalendarEvent>()
        .caused_by(trc::location!())?;
    let content_ = content_.ok_or(DavError::Code(StatusCode::NOT_FOUND))?;
    // Spec 8.1: the stored archives stay the update's current values (and the
    // index builder's); a key account's unsealed view is used for comparison,
    // editing and response bodies only.
    let target = za_update_target(
        server,
        access_token,
        account_id,
        document_id,
        parent_id,
        &event
            .deserialize::<CalendarEvent>()
            .caused_by(trc::location!())?,
        &content_,
    )
    .await?;
    let content = target
        .view
        .content
        .to_unarchived::<CalendarEventContent>()
        .caused_by(trc::location!())?;

    // Validate headers
    match server
        .validate_headers(
            access_token,
            headers,
            vec![ResourceState {
                account_id,
                collection: Collection::CalendarEvent,
                document_id: Some(document_id),
                etag: format!("\"{}\"", event.inner.etag.to_native()).into(),
                path: put.resource_name,
                ..Default::default()
            }],
            Default::default(),
            DavMethod::PUT,
        )
        .await
    {
        Ok(_) => {}
        Err(DavError::Code(StatusCode::PRECONDITION_FAILED))
            if headers.ret == Return::Representation =>
        {
            let body = match server
                .calendar_event_view(
                    access_token,
                    account_id,
                    event.inner,
                    content.inner,
                    &mut DefaultAlertsResolver::default(),
                    &mut AttendeeViewResolver::default(),
                )
                .await?
            {
                Some((view, _)) => view.data.event.to_string(),
                None => content.inner.data.event.to_string(),
            };
            return Ok(HttpResponse::new(StatusCode::PRECONDITION_FAILED)
                .with_content_type("text/calendar; charset=utf-8")
                .with_etag(format!("\"{}\"", event.inner.etag.to_native()))
                .with_last_modified(
                    Rfc1123DateTime::new(i64::from(event.inner.modified)).to_string(),
                )
                .with_header("Preference-Applied", "return=representation")
                .with_binary_body(body));
        }
        Err(e) => return Err(e),
    }

    if ical == content.inner.data.event {
        // No changes, return existing event
        return Ok(HttpResponse::new(StatusCode::NO_CONTENT));
    }

    // Validate iCal
    let (uid, component) = validate_ical(&ical)?;
    if event.inner.uid.as_str() != uid {
        return Err(DavError::Condition(DavErrorCondition::new(
            StatusCode::FORBIDDEN,
            CalCondition::NoUidConflict(href.into()),
        )));
    }
    SupportedComponents::fetch(server, account_id, parent_id)
        .await?
        .assert_supports(component)?;

    // Validate schedule tag
    if headers.if_schedule_tag.is_some()
        && event.inner.schedule_tag.as_ref().map(|t| t.to_native()) != headers.if_schedule_tag
    {
        return Err(DavError::Code(StatusCode::PRECONDITION_FAILED));
    }

    // Obtain previous alarm
    let now = now() as i64;
    let calendar_ids = event
        .inner
        .names
        .iter()
        .map(ArchivedDavName::parent_id)
        .collect::<Vec<_>>();
    let mut default_alerts_resolver =
        DefaultAlertsResolver::with_resources(account_id, resources.clone());
    let prev_email_alarms = server
        .next_event_alarms(
            account_id,
            &EventAlarmUsers::new(account_id, content.inner)?
                .with_event_flags(event.inner.flags.to_native()),
            &content.inner.data,
            &calendar_ids,
            now,
            &mut default_alerts_resolver,
        )
        .await
        .caused_by(trc::location!())?;

    // Build event
    let mut new_event = event
        .deserialize::<CalendarEvent>()
        .caused_by(trc::location!())?;
    let mut new_content = content
        .deserialize::<CalendarEventContent>()
        .caused_by(trc::location!())?;

    let writer_default_alerts = default_alerts_resolver
        .resolve_for_content(
            server,
            account_id,
            personal_id,
            &new_content,
            event.inner.names.iter().map(ArchivedDavName::parent_id),
        )
        .await
        .caused_by(trc::location!())?;
    let has_default_alerts = writer_default_alerts.is_enabled();
    let submitted_ical = ical.clone();
    ical.strip_default_alerts(&writer_default_alerts);
    let sharee_alerts_view = |content: &CalendarEventContent| {
        let mut view = content.data.event.clone();
        view.apply_user_data(content.preferences(personal_id), UserDataView::AlertsOnly);
        view
    };
    let mut sharee_view = None;
    if has_default_alerts {
        if is_owner {
            ical.restore_hidden_alerts(&new_content.data.event, &writer_default_alerts);
        } else {
            ical.restore_hidden_alerts(
                sharee_view.insert(sharee_alerts_view(&new_content)),
                &writer_default_alerts,
            );
        }
    }
    let changes_shared_user_data = !is_owner && !ical.has_same_user_data(&new_content.data.event);
    if is_owner || changes_shared_user_data {
        ical.validate_user_data_changes(&new_content.data.event)
            .map_err(user_data_error)?;
    }

    if !is_owner {
        let identities = server
            .account_identity_addresses(access_token.account_id())
            .await
            .caused_by(trc::location!())?;
        let ownership = identities.event_ownership(&new_content.data.event);
        let acl = EventAcl::for_calendars(
            resources,
            access_token,
            event.inner.names.iter().map(ArchivedDavName::parent_id),
        );
        if !acl.may_write(ownership) {
            if changes_shared_user_data {
                return Err(DavError::Code(StatusCode::FORBIDDEN));
            }
            let event_flags = event.inner.flags.to_native();
            let sharee_view = sharee_view.unwrap_or_else(|| sharee_alerts_view(&new_content));
            let mut changes = EventChanges::between(
                &sharee_view.into_jscalendar(),
                &ical.clone().into_jscalendar(),
                event_flags,
                event_flags,
                &identities,
            );
            changes.classify_recurrence_sets(&new_content.data.event, &ical);
            changes
                .assert_allowed(&acl, ownership, event_flags)
                .map_err(|_| DavError::Code(StatusCode::FORBIDDEN))?;
        }
    }

    // A key account's content never holds per-user data (upgrade design,
    // "Per-user event data"): a sharee's write is shared data.
    let old_ical = std::mem::take(&mut new_content.data.event);
    let owner_default_alerts = default_alerts_resolver
        .resolve_for_content(
            server,
            account_id,
            account_id,
            &new_content,
            event.inner.names.iter().map(ArchivedDavName::parent_id),
        )
        .await
        .caused_by(trc::location!())?;
    // Key pinning spec 5.1: the SEQUENCE floor, on every PUT of an existing
    // event of a key account, before the scheduling step.
    za_sequence_floor(&mut ical, &old_ical, roles.sender.addresses());
    new_content.data = CalendarEventData::new_for(
        ical,
        Tz::Floating,
        server.core.groupware.max_ical_instances,
        &owner_default_alerts,
        true,
    );
    let next_email_alarms = server
        .next_event_alarms(
            account_id,
            &EventAlarmUsers::new(account_id, &new_content)?.with_event_flags(new_event.flags),
            &new_content.data,
            &calendar_ids,
            now,
            &mut default_alerts_resolver,
        )
        .await
        .caused_by(trc::location!())?;

    // Scheduling: a key account's status is resolved in the pipeline (D18).
    let scheduled = za_schedule_update(
        server,
        access_token,
        roles,
        ZaScheduling::On,
        Some(&old_ical),
        // External review F4: the stored row's range end, as upstream's
        // `EventWriter::update_locked` takes it.
        event.inner.event_range_end(),
        &mut new_event,
        &mut new_content,
        account_id,
        document_id,
    )
    .await?;

    let account = server.account(account_id).await?;
    // SPDX-SnippetBegin
    // SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
    // SPDX-License-Identifier: LicenseRef-SEL
    // Validate quota
    #[cfg(feature = "enterprise")]
    let extra_bytes = (SizeWriter::ical(&new_content.data.event) as u64)
        .saturating_sub(u32::from(event.inner.size) as u64);
    #[cfg(feature = "enterprise")]
    if extra_bytes > 0 {
        server
            .has_available_tenant_quota(&account, extra_bytes)
            .await?;
    }
    // SPDX-SnippetEnd

    let serves_submitted_ical = if is_owner && !has_default_alerts {
        serves_ical(&new_content.data.event, &submitted_ical)
    } else {
        let view_default_alerts = default_alerts_resolver
            .resolve_for_ical_view(
                server,
                account_id,
                personal_id,
                &new_content,
                calendar_ids.iter().copied(),
            )
            .await
            .caused_by(trc::location!())?;
        let mut view = new_content.data.event.clone();
        if !is_owner {
            view.apply_user_data(
                new_content.preferences(personal_id),
                UserDataView::AlertsOnly,
            );
        }
        view.apply_default_alerts(&view_default_alerts, DefaultAlertsView::ICalendar);
        serves_ical(&view, &submitted_ical)
    };

    let written = za_commit_update(
        server,
        access_token,
        resources,
        &account,
        put.keys,
        roles,
        ZaEventUpdate {
            document_id,
            addressed: parent_id,
            stored_event: &event_,
            stored_content: &content_,
            new_event,
            new_content,
            display_name: target.view.display_name.clone(),
            prev_alarms: prev_email_alarms,
            next_alarms: next_email_alarms,
            scheduled,
            contexts: ZaPlacementContexts::unchanged(target.contexts),
            placement: None,
        },
    )
    .await?;
    Ok(HttpResponse::new(StatusCode::NO_CONTENT)
        .with_etag_opt(serves_submitted_ical.then_some(written.etag))
        .with_schedule_tag_opt(written.schedule_tag))
}

#[allow(clippy::too_many_arguments)]
async fn za_put_new(
    server: &Server,
    access_token: &AccessToken,
    ical: ICalendar,
    put: &ZaPut<'_>,
    roles: &super::ZaRoles,
    calendar_id: u32,
    name: &str,
) -> crate::Result<HttpResponse> {
    let account_id = put.account_id;
    let resources = put.resources;
    let headers = put.headers;

    // Validate ACL
    let is_owner = access_token.is_member(account_id);
    if !is_owner
        && !resources.has_access_to_container(access_token, calendar_id, Acl::AddItems)
        && !(EventAcl::for_calendar(resources, access_token, calendar_id).may_manage_own_items()
            && server
                .account_identity_addresses(access_token.account_id())
                .await
                .caused_by(trc::location!())?
                .event_ownership(&ical)
                .may_write_own())
    {
        return Err(DavError::Code(StatusCode::FORBIDDEN));
    }
    if !ical.privacy().may_be_set_by(EventViewer::new(is_owner)) {
        return Err(DavError::Code(StatusCode::FORBIDDEN));
    }
    ical.validate_user_data().map_err(user_data_error)?;

    // Validate headers
    server
        .validate_headers(
            access_token,
            headers,
            vec![ResourceState {
                account_id,
                collection: put.collection,
                document_id: Some(u32::MAX),
                path: put.resource_name,
                ..Default::default()
            }],
            Default::default(),
            DavMethod::PUT,
        )
        .await?;

    // Validate ical object
    let (uid, component) = validate_ical(&ical)?;
    let map_create_failure = |err: ZaPipelineError| async move {
        if matches!(
            err,
            ZaPipelineError::UidConflict { .. } | ZaPipelineError::Busy(_)
        ) {
            match keyed_event_path_exists(server, access_token, account_id, calendar_id, name).await
            {
                Ok(Some(true)) => return created_concurrently(headers),
                Err(err) => return err.into(),
                Ok(_) => {}
            }
        }
        err.into()
    };

    // Invitations spec 5.1, 6.3: a key account's create holds the UID creation
    // lease from here through the insert, and checks current archives instead
    // of the snapshot.
    let lease = match za_take_uid_lease(
        server,
        resources,
        access_token,
        account_id,
        &[calendar_id],
        uid,
    )
    .await
    {
        Ok(lease) => lease,
        Err(err) => return Err(map_create_failure(err).await),
    };
    let uid = uid.to_string();
    SupportedComponents::fetch(server, account_id, calendar_id)
        .await?
        .assert_supports(component)?;

    // Validate object quota
    let account = server.account(account_id).await?;
    server.assert_object_quota(&account, StorageQuota::MaxCalendarEvents, 1, || {
        resources.resources.count(false)
    })?;

    // A key account's content never holds per-user data.
    let submitted_ical = ical.clone();

    // Build event
    let mut event = CalendarEvent {
        names: vec![DavName {
            name: name.to_string(),
            parent_id: calendar_id,
        }],
        ..Default::default()
    };
    let mut content = CalendarEventContent {
        data: CalendarEventData::new_for(
            ical,
            Tz::Floating,
            server.core.groupware.max_ical_instances,
            &DefaultAlerts::disabled(),
            true,
        ),
        preferences: Vec::new(),
    };
    let contexts = za_write_contexts(
        server,
        access_token,
        account_id,
        &event,
        calendar_id,
        Acl::AddItems,
    )
    .await?;
    let next_email_alarms = server
        .next_event_alarms(
            account_id,
            &EventAlarmUsers::new(account_id, &content)?,
            &content.data,
            &[calendar_id],
            now() as i64,
            &mut DefaultAlertsResolver::with_resources(account_id, resources.clone()),
        )
        .await
        .caused_by(trc::location!())?;

    // Scheduling: a key account's status is resolved in the pipeline (D18).
    let scheduled = za_schedule_create(
        server,
        access_token,
        roles,
        ZaScheduling::On,
        &mut event,
        &mut content,
        account_id,
    )
    .await?;

    // SPDX-SnippetBegin
    // SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
    // SPDX-License-Identifier: LicenseRef-SEL
    // Validate quota
    #[cfg(feature = "enterprise")]
    if !put.bytes.is_empty() {
        server
            .has_available_tenant_quota(&account, put.bytes.len() as u64)
            .await?;
    }
    // SPDX-SnippetEnd
    #[cfg(not(feature = "enterprise"))]
    let _ = put.bytes;

    let path_lease =
        match lock_keyed_event_create(server, access_token, account_id, calendar_id, name, headers)
            .await
        {
            Ok(path_lease) => path_lease,
            Err(err) => {
                lease.release().await;
                return Err(err);
            }
        };
    let written = match za_create_event(
        server,
        access_token,
        resources,
        &account,
        put.keys,
        roles,
        ZaEventCreate {
            event,
            content,
            next_alarms: next_email_alarms,
            scheduled,
            lease,
            path_lease: Some(path_lease),
            uid,
            contexts,
        },
    )
    .await
    {
        Ok(written) => written,
        Err(err) => return Err(map_create_failure(err).await),
    };
    // A key account's content holds no preferences, so the view applies none.
    let serves_submitted_ical = if is_owner {
        serves_ical(&written.ical, &submitted_ical)
    } else {
        let mut view = written.ical.clone();
        view.apply_user_data(None, UserDataView::AlertsOnly);
        serves_ical(&view, &submitted_ical)
    };
    Ok(HttpResponse::new(StatusCode::CREATED)
        .with_etag_opt(serves_submitted_ical.then_some(written.etag))
        .with_schedule_tag_opt(written.schedule_tag))
}

/// As upstream's `serves_ical` (`groupware::calendar::write`, private there).
fn serves_ical(view: &ICalendar, submitted: &ICalendar) -> bool {
    view == submitted || ComparisonScope::SharedData.component_eq(view, 0, submitted, 0)
}

/// As upstream's `validate_ical` (`groupware::calendar::write`, private
/// there), answering its `EventWriteError::InvalidObject` as CalDAV does.
fn validate_ical(ical: &ICalendar) -> crate::Result<(&str, SupportedComponent)> {
    let mut uid = None;
    let mut has_mixed_uids = false;
    let mut object_type = None;
    let mut has_mixed_types = false;
    for comp in &ical.components {
        let component = match comp.component_type {
            ICalendarComponentType::VEvent => SupportedComponent::VEvent,
            ICalendarComponentType::VTodo => SupportedComponent::VTodo,
            ICalendarComponentType::VJournal => SupportedComponent::VJournal,
            ICalendarComponentType::VFreebusy => SupportedComponent::VFreebusy,
            ICalendarComponentType::VAvailability => SupportedComponent::VAvailability,
            _ => {
                continue;
            }
        };
        has_mixed_types |= object_type
            .replace(component)
            .is_some_and(|previous| previous != component);

        if let Some(comp_uid) = comp.uid() {
            has_mixed_uids |= uid
                .replace(comp_uid)
                .is_some_and(|previous| previous != comp_uid);
        }
    }

    match (uid.filter(|_| !has_mixed_uids), object_type) {
        (Some(uid), Some(object_type)) if !has_mixed_types => Ok((uid, object_type)),
        _ => Err(DavError::Condition(
            DavErrorCondition::new(
                StatusCode::PRECONDITION_FAILED,
                CalCondition::ValidCalendarObjectResource,
            )
            .with_details("iCalendar must contain exactly one UID and same component types"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use groupware::{calendar::pipeline::schedule::za_second_run, scheduling::ItipError};

    /// PR review ruling 197: the delegated second run's recipient limit
    /// fails the PUT with the first run's 412; the outcomes without a
    /// failed precondition stay a run that built nothing.
    #[test]
    fn second_run_fails_only_on_a_failed_precondition() {
        match za_second_run(Err(ItipError::TooManyRecipients)).map_err(DavError::from) {
            Err(DavError::Condition(condition)) => {
                assert_eq!(condition.code, StatusCode::PRECONDITION_FAILED);
                assert_eq!(
                    condition.condition,
                    DavErrorCondition::new(
                        StatusCode::PRECONDITION_FAILED,
                        CalCondition::MaxAttendeesPerInstance
                    )
                    .condition
                );
            }
            Err(_) => panic!("the recipient limit failed with another error"),
            Ok(_) => panic!("the second run's recipient limit was swallowed"),
        }
        for benign in [
            ItipError::NothingToSend,
            ItipError::NotOrganizer,
            ItipError::OtherSchedulingAgent,
            ItipError::NoSchedulingInfo,
        ] {
            assert!(
                matches!(za_second_run(Err(benign)), Ok(None)),
                "a benign second-run outcome failed the PUT"
            );
        }
        assert!(matches!(za_second_run(Ok(None)), Ok(None)));
    }
}
