/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use super::EmailQueryMap;
use crate::email::za_search::za_resolve_condition;
use common::MessageStoreCache;
use compact_str::ToCompactString;
use email::{
    cache::email::MessageAccess,
    message::{
        query::{MailCondition, MailFilter, MailTextField, QueryFilter, ThreadKeywordMatch},
        za::search::threads::za_thread_keywords,
    },
};
use jmap_proto::{
    method::query::Filter,
    object::email::{EmailFilter, EmailQueryFilter},
};
use nlp::language::Language;
use store::{roaring::RoaringBitmap, za_search::content::ContentPart};

#[allow(clippy::too_many_arguments)]
pub(super) fn parse_filter(
    filters: Vec<Filter<EmailQueryFilter>>,
    cache: &MessageStoreCache,
    access: MessageAccess,
    mut metadata_matches: impl Iterator<Item = RoaringBitmap>,
    default_language: Language,
    map: Option<EmailQueryMap<'_>>,
    content: Option<&ContentPart>,
    za_visible: Option<&RoaringBitmap>,
) -> trc::Result<Option<QueryFilter>> {
    let mut mail_filters = Vec::with_capacity(filters.len());
    let mut za_readable = None;
    for filter in filters {
        let filter = match filter {
            // Search spec 6.2, 7: a key account's thread, content and
            // thread-keyword conditions resolve against its sealed map and
            // content part, as document sets, before upstream's parser runs.
            Filter::Property(EmailQueryFilter::Email(condition)) if map.is_some() => {
                match za_condition(
                    condition,
                    cache,
                    &access,
                    map,
                    content,
                    za_visible,
                    &mut za_readable,
                )? {
                    ZaCondition::Mapped(condition) => MailFilter::Condition(condition),
                    ZaCondition::Negated(condition) => {
                        mail_filters.push(MailFilter::Not);
                        mail_filters.push(MailFilter::Condition(condition));
                        MailFilter::Close
                    }
                }
            }
            Filter::Property(EmailQueryFilter::Email(condition)) => {
                MailFilter::Condition(mail_condition(condition)?)
            }
            Filter::Property(EmailQueryFilter::Metadata(_)) => MailFilter::Condition(
                MailCondition::DocumentSet(metadata_matches.next().unwrap_or_default()),
            ),
            Filter::And => MailFilter::And,
            Filter::Or => MailFilter::Or,
            Filter::Not => MailFilter::Not,
            Filter::Close => MailFilter::Close,
        };
        mail_filters.push(filter);
    }
    Ok(QueryFilter::parse(
        mail_filters,
        cache,
        access,
        default_language,
    ))
}

pub(super) fn mail_condition(condition: EmailFilter) -> trc::Result<MailCondition> {
    Ok(match condition {
        EmailFilter::InMailbox(id) => MailCondition::InMailbox(id.document_id()),
        EmailFilter::InMailboxOtherThan(ids) => {
            MailCondition::InMailboxOtherThan(ids.iter().map(|id| id.document_id()).collect())
        }
        EmailFilter::InThread(id) => MailCondition::InThread(id.document_id()),
        EmailFilter::Before(date) => MailCondition::ReceivedBefore(date.timestamp()),
        EmailFilter::After(date) => MailCondition::ReceivedAfter(date.timestamp()),
        EmailFilter::SentBefore(date) => MailCondition::SentBefore(date.timestamp()),
        EmailFilter::SentAfter(date) => MailCondition::SentAfter(date.timestamp()),
        EmailFilter::MinSize(size) => MailCondition::MinSize(size),
        EmailFilter::MaxSize(size) => MailCondition::MaxSize(size),
        EmailFilter::HasKeyword(keyword) => MailCondition::HasKeyword(keyword),
        EmailFilter::NotKeyword(keyword) => MailCondition::NotKeyword(keyword),
        EmailFilter::HasAttachment(has_attachment) => MailCondition::HasAttachment(has_attachment),
        EmailFilter::AllInThreadHaveKeyword(keyword) => {
            MailCondition::ThreadKeyword(keyword, ThreadKeywordMatch::All)
        }
        EmailFilter::SomeInThreadHaveKeyword(keyword) => {
            MailCondition::ThreadKeyword(keyword, ThreadKeywordMatch::Some)
        }
        EmailFilter::NoneInThreadHaveKeyword(keyword) => {
            MailCondition::ThreadKeyword(keyword, ThreadKeywordMatch::None)
        }
        EmailFilter::Text(text) => MailCondition::Text(MailTextField::Any, text),
        EmailFilter::From(text) => MailCondition::Text(MailTextField::From, text),
        EmailFilter::To(text) => MailCondition::Text(MailTextField::To, text),
        EmailFilter::Cc(text) => MailCondition::Text(MailTextField::Cc, text),
        EmailFilter::Bcc(text) => MailCondition::Text(MailTextField::Bcc, text),
        EmailFilter::Subject(text) => MailCondition::Text(MailTextField::Subject, text),
        EmailFilter::Body(text) => MailCondition::Text(MailTextField::Body, text),
        EmailFilter::Header(header) => {
            let mut header = header.into_iter();
            let name = header.next().ok_or_else(|| {
                trc::JmapEvent::InvalidArguments
                    .into_err()
                    .details("Header name is missing.")
            })?;
            MailCondition::Header(name, header.next())
        }
        EmailFilter::Id(ids) => {
            MailCondition::DocumentSet(ids.iter().map(|id| id.document_id()).collect())
        }
        other @ EmailFilter::_T(_) => {
            return Err(trc::JmapEvent::UnsupportedFilter
                .into_err()
                .details(other.to_compact_string()));
        }
    })
}

enum ZaCondition {
    Mapped(MailCondition),
    Negated(MailCondition),
}

/// Search spec 6.2, 7: a key account's condition under its sealed map: a
/// thread id names a mapped thread, a content condition resolves against the
/// content part, and a thread-keyword condition groups by the mapped thread;
/// any other condition is upstream's.
fn za_condition(
    condition: EmailFilter,
    cache: &MessageStoreCache,
    access: &MessageAccess,
    map: Option<EmailQueryMap<'_>>,
    content: Option<&ContentPart>,
    za_visible: Option<&RoaringBitmap>,
    za_readable: &mut Option<RoaringBitmap>,
) -> trc::Result<ZaCondition> {
    let Some(map) = map else {
        return mail_condition(condition).map(ZaCondition::Mapped);
    };
    if let EmailFilter::InThread(id) = &condition {
        let id = id.document_id();
        let documents = match za_visible.filter(|_| map.endpoint.is_some()) {
            Some(visible) => visible
                .iter()
                .filter(|&document| map.thread_of(document) == id)
                .collect(),
            None => map.view.thread_members(id).into_iter().collect(),
        };
        return Ok(ZaCondition::Mapped(MailCondition::DocumentSet(documents)));
    }
    if let Some(part) = content
        && let Some(documents) = za_resolve_condition(
            &condition,
            part,
            cache,
            |message| access.allows(message) && map.contains(message.document_id()),
            |message| map.thread_of(message.document_id()),
        )
    {
        return Ok(ZaCondition::Mapped(MailCondition::DocumentSet(documents)));
    }
    let (keyword, all, none) = match condition {
        EmailFilter::AllInThreadHaveKeyword(keyword) => (keyword, true, false),
        EmailFilter::SomeInThreadHaveKeyword(keyword) => (keyword, false, false),
        EmailFilter::NoneInThreadHaveKeyword(keyword) => (keyword, false, true),
        condition => return mail_condition(condition).map(ZaCondition::Mapped),
    };
    // The visible set upstream's `visible_ids` would use, narrowed to the
    // changes endpoint when there is one.
    let visible = match (za_visible, access) {
        (Some(visible), _) => Some(visible),
        (None, MessageAccess::All) => None,
        (None, access) => Some(&*za_readable.get_or_insert_with(|| {
            cache
                .emails
                .iter()
                .filter(|message| access.allows(*message))
                .map(|message| message.document_id())
                .collect()
        })),
    };
    let documents = za_thread_keywords(map.view, &keyword, all, None, visible, |message| {
        map.thread_of(message.document_id())
    });
    Ok(if none {
        ZaCondition::Negated(MailCondition::DocumentSet(documents))
    } else {
        ZaCondition::Mapped(MailCondition::DocumentSet(documents))
    })
}
