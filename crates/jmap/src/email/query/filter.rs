/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

<<<<<<< HEAD
use super::EmailQueryMap;
use super::text::{push_text, strip_subject_prefix};
use crate::email::za_search::za_resolve_condition;
use common::{MessageStoreCache, cache::email::MessageRef};
use compact_str::ToCompactString;
use email::{
    cache::email::{MessageAccess, MessageCacheAccess, SearchOperator, thread_keywords},
    message::za::search::threads::za_thread_keywords,
=======
use common::MessageStoreCache;
use compact_str::ToCompactString;
use email::{
    cache::email::MessageAccess,
    message::query::{MailCondition, MailFilter, MailTextField, QueryFilter, ThreadKeywordMatch},
>>>>>>> a0b3c630c1dab5b43ab83e9c64246b3bc1b9850e
};
use jmap_proto::{
    method::query::Filter,
    object::email::{EmailFilter, EmailQueryFilter},
};
use nlp::language::Language;
<<<<<<< HEAD
use std::ops::RangeInclusive;
use store::{
    ahash::AHashSet,
    roaring::RoaringBitmap,
    search::{EmailSearchField, KeyValueMatch, SearchFilter},
    za_search::content::ContentPart,
};
use types::keyword::{HASATTACHMENT, HASNOATTACHMENT, Keyword};

pub(super) struct RowFilter {
    pub access: MessageAccess,
    mailboxes: Mailboxes,
    not_in_mailboxes: Option<Box<[u32]>>,
    thread_id: Option<u32>,
    all_keywords: u32,
    no_keywords: u32,
    received: Option<RangeInclusive<i64>>,
    sent: Option<RangeInclusive<i64>>,
    size: Option<RangeInclusive<i64>>,
    pub residual: Option<RoaringBitmap>,
}

enum Mailboxes {
    Any,
    One(u32),
    All(Vec<u32>),
}

pub(super) struct QueryFilter {
    pub row: RowFilter,
    pub residual: Vec<SearchFilter>,
    pub text: Vec<SearchFilter>,
    visible: Option<RoaringBitmap>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Absorbed {
    Yes,
    Contradiction,
}

impl RowFilter {
    pub fn new(access: MessageAccess) -> Self {
        RowFilter {
            access,
            mailboxes: Mailboxes::Any,
            not_in_mailboxes: None,
            thread_id: None,
            all_keywords: 0,
            no_keywords: 0,
            received: None,
            sent: None,
            size: None,
            residual: None,
        }
    }

    #[inline(always)]
    pub fn matches(&self, message: MessageRef<'_>) -> bool {
        (match &self.mailboxes {
            Mailboxes::Any => true,
            Mailboxes::One(mailbox_id) => message.has_mailbox_id(*mailbox_id),
            Mailboxes::All(mailbox_ids) => mailbox_ids
                .iter()
                .all(|mailbox_id| message.has_mailbox_id(*mailbox_id)),
        }) && (self.all_keywords | self.no_keywords == 0 || {
            let keywords = message.keywords();
            keywords & self.all_keywords == self.all_keywords && keywords & self.no_keywords == 0
        }) && self
            .thread_id
            .is_none_or(|thread_id| message.thread_id() == thread_id)
            && self
                .received
                .as_ref()
                .is_none_or(|range| range.contains(&(message.received_at() as i64)))
            && self
                .sent
                .as_ref()
                .is_none_or(|range| range.contains(&message.sent_at_absolute()))
            && self
                .size
                .as_ref()
                .is_none_or(|range| range.contains(&i64::from(message.size())))
            && self.not_in_mailboxes.as_deref().is_none_or(|mailboxes| {
                message
                    .mailboxes()
                    .iter()
                    .any(|uid| mailboxes.binary_search(&uid.mailbox_id).is_err())
            })
            && self
                .residual
                .as_ref()
                .is_none_or(|documents| documents.contains(message.document_id()))
            && self.access.allows(message)
    }

    fn absorb(&mut self, condition: EmailFilter) -> Result<Absorbed, EmailFilter> {
        match condition {
            EmailFilter::InMailbox(mailbox_id) => {
                let mailbox_id = mailbox_id.document_id();
                match &mut self.mailboxes {
                    Mailboxes::Any => self.mailboxes = Mailboxes::One(mailbox_id),
                    Mailboxes::One(current) if *current == mailbox_id => (),
                    Mailboxes::One(current) => {
                        self.mailboxes = Mailboxes::All(vec![*current, mailbox_id]);
                    }
                    Mailboxes::All(current) => current.push(mailbox_id),
                }
                Ok(Absorbed::Yes)
            }
            EmailFilter::InThread(thread_id) => {
                Ok(narrow_id(&mut self.thread_id, thread_id.document_id()))
            }
            EmailFilter::InMailboxOtherThan(mailboxes) if self.not_in_mailboxes.is_none() => {
                let mut mailboxes = mailboxes
                    .iter()
                    .map(|mailbox_id| mailbox_id.document_id())
                    .collect::<Box<[u32]>>();
                mailboxes.sort_unstable();
                self.not_in_mailboxes = Some(mailboxes);
                Ok(Absorbed::Yes)
            }
            EmailFilter::HasKeyword(keyword) => match keyword.id() {
                Ok(id) => {
                    self.all_keywords |= 1 << id;
                    Ok(Absorbed::Yes)
                }
                Err(_) => Err(EmailFilter::HasKeyword(keyword)),
            },
            EmailFilter::NotKeyword(keyword) => match keyword.id() {
                Ok(id) => {
                    self.no_keywords |= 1 << id;
                    Ok(Absorbed::Yes)
                }
                Err(_) => Err(EmailFilter::NotKeyword(keyword)),
            },
            EmailFilter::HasAttachment(has_attachment) => {
                self.all_keywords |= if has_attachment {
                    1 << HASATTACHMENT
                } else {
                    1 << HASNOATTACHMENT
                };
                Ok(Absorbed::Yes)
            }
            EmailFilter::Before(date) => narrow_range(
                &mut self.received,
                i64::MIN,
                date.timestamp().saturating_sub(1),
            ),
            EmailFilter::After(date) => {
                narrow_range(&mut self.received, date.timestamp(), i64::MAX)
            }
            EmailFilter::SentBefore(date) => {
                narrow_range(&mut self.sent, i64::MIN, date.timestamp().saturating_sub(1))
            }
            EmailFilter::SentAfter(date) => {
                narrow_range(&mut self.sent, date.timestamp().saturating_add(1), i64::MAX)
            }
            EmailFilter::MinSize(size) => narrow_range(&mut self.size, i64::from(size), i64::MAX),
            EmailFilter::MaxSize(size) => {
                narrow_range(&mut self.size, i64::MIN, i64::from(size) - 1)
            }
            condition => Err(condition),
        }
    }
}

fn narrow_id(current: &mut Option<u32>, id: u32) -> Absorbed {
    match current {
        Some(current) if *current != id => Absorbed::Contradiction,
        _ => {
            *current = Some(id);
            Absorbed::Yes
        }
    }
}

fn narrow_range(
    current: &mut Option<RangeInclusive<i64>>,
    from: i64,
    to: i64,
) -> Result<Absorbed, EmailFilter> {
    let range = match current.take() {
        Some(range) => (*range.start()).max(from)..=(*range.end()).min(to),
        None => from..=to,
    };
    let absorbed = if range.is_empty() {
        Absorbed::Contradiction
    } else {
        Absorbed::Yes
    };
    *current = Some(range);
    Ok(absorbed)
}

impl QueryFilter {
    pub fn parse(
        filters: Vec<Filter<EmailQueryFilter>>,
        cache: &MessageStoreCache,
        access: MessageAccess,
        mut metadata_matches: impl Iterator<Item = RoaringBitmap>,
        default_language: Language,
        map: Option<EmailQueryMap<'_>>,
        content: Option<&ContentPart>,
    ) -> trc::Result<Option<Self>> {
        let mut row = RowFilter::new(access);
        let mut residual = Vec::new();
        let mut text = Vec::new();
        let mut subtrees = 0usize;
        let mut is_empty = false;
        let mut visible: Option<RoaringBitmap> =
            map.filter(|map| map.endpoint.is_some()).map(|map| {
                cache
                    .emails
                    .iter()
                    .filter(|message| {
                        row.access.allows(*message) && map.contains(message.document_id())
                    })
                    .map(|message| message.document_id())
                    .collect()
            });
        let verbatim = has_empty_group(&filters);

        for filter in filters {
            let top_level = !verbatim && subtrees == 0;
            match filter {
                Filter::Property(EmailQueryFilter::Metadata(_)) => residual.push(
                    SearchFilter::is_in_set(metadata_matches.next().unwrap_or_default()),
                ),
                Filter::Property(EmailQueryFilter::Email(condition)) => {
                    if let Some(map) = map
                        && let EmailFilter::InThread(id) = &condition
                    {
                        let id = id.document_id();
                        let documents = if let Some(visible) =
                            visible.as_ref().filter(|_| map.endpoint.is_some())
                        {
                            visible
                                .iter()
                                .filter(|&document| map.thread_of(document) == id)
                                .collect()
                        } else {
                            map.view.thread_members(id).into_iter().collect()
                        };
                        residual.push(SearchFilter::is_in_set(documents));
                    } else if let Some(set) = content.zip(map).and_then(|(part, map)| {
                        za_resolve_condition(
                            &condition,
                            part,
                            cache,
                            |message| {
                                row.access.allows(message) && map.contains(message.document_id())
                            },
                            |message| map.thread_of(message.document_id()),
                        )
                    }) {
                        residual.push(SearchFilter::is_in_set(set));
                    } else if top_level {
                        match row.absorb(condition) {
                            Ok(Absorbed::Yes) => (),
                            Ok(Absorbed::Contradiction) => is_empty = true,
                            Err(condition) if is_text(&condition) => push_condition(
                                &mut text,
                                condition,
                                cache,
                                &row.access,
                                &mut visible,
                                default_language,
                                map,
                            )?,
                            Err(condition) => push_condition(
                                &mut residual,
                                condition,
                                cache,
                                &row.access,
                                &mut visible,
                                default_language,
                                map,
                            )?,
                        }
                    } else {
                        push_condition(
                            &mut residual,
                            condition,
                            cache,
                            &row.access,
                            &mut visible,
                            default_language,
                            map,
                        )?;
                    }
                }
                Filter::And if top_level => (),
                Filter::And => {
                    subtrees += 1;
                    residual.push(SearchFilter::And);
                }
                Filter::Or => {
                    subtrees += 1;
                    residual.push(SearchFilter::Or);
                }
                Filter::Not => {
                    subtrees += 1;
                    residual.push(SearchFilter::Not);
                }
                Filter::Close if subtrees > 0 || verbatim => {
                    subtrees = subtrees.saturating_sub(1);
                    residual.push(SearchFilter::End);
                }
                Filter::Close => (),
            }
        }

        if let Mailboxes::All(mailbox_ids) = &mut row.mailboxes {
            mailbox_ids.sort_unstable();
            mailbox_ids.dedup();
        }

        Ok((!is_empty).then_some(QueryFilter {
            row,
            residual,
            text,
            visible,
        }))
    }

    pub fn visible(&mut self, cache: &MessageStoreCache) -> Option<&RoaringBitmap> {
        visible_ids(cache, &self.row.access, &mut self.visible)
    }

    pub fn readable(&mut self, cache: &MessageStoreCache) -> RoaringBitmap {
        self.visible
            .clone()
            .unwrap_or_else(|| match &self.row.access {
                MessageAccess::All => cache.email_document_ids(),
                access => readable_ids(cache, access),
            })
    }

    pub fn into_row(self) -> RowFilter {
        let QueryFilter {
            mut row, visible, ..
        } = self;
        row.residual = row.residual.or(visible);
        if row.residual.is_some() {
            row.access = MessageAccess::All;
        }
        row
    }

    pub fn residual_filters(&mut self) -> Vec<SearchFilter> {
        let mut filters = std::mem::take(&mut self.residual);
        filters.append(&mut self.text);
        filters
    }

    pub fn take_text(&mut self) -> Option<Vec<SearchFilter>> {
        if self.text.is_empty() {
            return None;
        }
        let mut external = Vec::new();
        let mut depth = 0usize;
        let mut start = 0;
        let mut locality = Locality::None;
        for (end, filter) in self.residual.iter().enumerate() {
            locality = locality.with(filter);
            match filter {
                SearchFilter::And | SearchFilter::Or | SearchFilter::Not => depth += 1,
                SearchFilter::End => depth = depth.saturating_sub(1),
                _ => (),
            }
            if depth == 0 {
                match locality {
                    Locality::Mixed => return None,
                    Locality::External => external.push(start..end + 1),
                    Locality::None | Locality::Local => (),
                }
                start = end + 1;
                locality = Locality::None;
            }
        }

        let mut text = std::mem::take(&mut self.text);
        if !external.is_empty() {
            let mut external = external.into_iter().peekable();
            let mut local = Vec::with_capacity(self.residual.len());
            for (pos, filter) in std::mem::take(&mut self.residual).into_iter().enumerate() {
                while external.next_if(|range| range.end <= pos).is_some() {}
                if external.peek().is_some_and(|range| range.contains(&pos)) {
                    text.push(filter);
                } else {
                    local.push(filter);
                }
            }
            self.residual = local;
        }
        Some(text)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Locality {
    None,
    Local,
    External,
    Mixed,
}

impl Locality {
    fn with(self, filter: &SearchFilter) -> Self {
        let other = match filter {
            SearchFilter::DocumentSet(_) => Locality::Local,
            SearchFilter::Text { .. }
            | SearchFilter::KeyValue { .. }
            | SearchFilter::Integer { .. } => Locality::External,
            SearchFilter::And | SearchFilter::Or | SearchFilter::Not | SearchFilter::End => {
                return self;
            }
        };
        match self {
            Locality::None => other,
            current if current == other => current,
            _ => Locality::Mixed,
        }
    }
}

fn readable_ids(cache: &MessageStoreCache, access: &MessageAccess) -> RoaringBitmap {
    cache
        .emails
        .iter()
        .filter(|message| access.allows(*message))
        .map(|message| message.document_id())
        .collect()
}

fn visible_ids<'x>(
    cache: &MessageStoreCache,
    access: &MessageAccess,
    visible: &'x mut Option<RoaringBitmap>,
) -> Option<&'x RoaringBitmap> {
    match access {
        MessageAccess::All => visible.as_ref(),
        access => Some(visible.get_or_insert_with(|| readable_ids(cache, access))),
    }
}

fn has_empty_group(filters: &[Filter<EmailQueryFilter>]) -> bool {
    let mut leaves: Vec<usize> = Vec::new();
    for filter in filters {
        match filter {
            Filter::And | Filter::Or | Filter::Not => leaves.push(0),
            Filter::Close => match leaves.pop() {
                Some(0) => return true,
                Some(count) => {
                    if let Some(parent) = leaves.last_mut() {
                        *parent += count;
                    }
                }
                None => (),
            },
            Filter::Property(EmailQueryFilter::Email(EmailFilter::Header(header)))
                if header
                    .first()
                    .is_some_and(|name| HeaderName::parse(name.as_str()).is_none()) => {}
            Filter::Property(_) => {
                if let Some(count) = leaves.last_mut() {
                    *count += 1;
                }
            }
        }
    }
    leaves.contains(&0)
}

fn is_text(condition: &EmailFilter) -> bool {
    matches!(
        condition,
        EmailFilter::Text(_)
            | EmailFilter::From(_)
            | EmailFilter::To(_)
            | EmailFilter::Cc(_)
            | EmailFilter::Bcc(_)
            | EmailFilter::Subject(_)
            | EmailFilter::Body(_)
            | EmailFilter::Header(_)
    )
}

pub(super) fn push_condition(
    filters: &mut Vec<SearchFilter>,
    condition: EmailFilter,
    cache: &MessageStoreCache,
    access: &MessageAccess,
    visible: &mut Option<RoaringBitmap>,
    default_language: Language,
    map: Option<EmailQueryMap<'_>>,
) -> trc::Result<()> {
    match condition {
        EmailFilter::Text(text) => {
            let (text, language) = Language::detect(text, default_language);
            push_text(filters, &strip_subject_prefix(&text), language);
=======
use store::roaring::RoaringBitmap;

pub(super) fn parse_filter(
    filters: Vec<Filter<EmailQueryFilter>>,
    cache: &MessageStoreCache,
    access: MessageAccess,
    mut metadata_matches: impl Iterator<Item = RoaringBitmap>,
    default_language: Language,
) -> trc::Result<Option<QueryFilter>> {
    let mut mail_filters = Vec::with_capacity(filters.len());
    for filter in filters {
        mail_filters.push(match filter {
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
        });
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
>>>>>>> a0b3c630c1dab5b43ab83e9c64246b3bc1b9850e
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
<<<<<<< HEAD

            match (HeaderName::parse(header_name), header.next()) {
                (Some(HeaderName::Subject), Some(value)) => {
                    filters.push(SearchFilter::has_text_detect(
                        EmailSearchField::Subject,
                        strip_subject_prefix(&value),
                        default_language,
                    ))
                }
                (Some(HeaderName::From), Some(value)) => filters.push(SearchFilter::has_text(
                    EmailSearchField::From,
                    value,
                    Language::None,
                )),
                (Some(HeaderName::To), Some(value)) => filters.push(SearchFilter::has_text(
                    EmailSearchField::To,
                    value,
                    Language::None,
                )),
                (Some(HeaderName::Cc), Some(value)) => filters.push(SearchFilter::has_text(
                    EmailSearchField::Cc,
                    value,
                    Language::None,
                )),
                (Some(HeaderName::Bcc), Some(value)) => filters.push(SearchFilter::has_text(
                    EmailSearchField::Bcc,
                    value,
                    Language::None,
                )),
                (Some(header_name), value) => {
                    let op = match value {
                        Some(value)
                            if matches!(
                                header_name,
                                HeaderName::MessageId
                                    | HeaderName::InReplyTo
                                    | HeaderName::References
                                    | HeaderName::ResentMessageId
                            ) =>
                        {
                            KeyValueMatch::Equals(value)
                        }
                        Some(value) => KeyValueMatch::Contains(value),
                        None => KeyValueMatch::Exists,
                    };
                    filters.push(SearchFilter::KeyValue {
                        field: EmailSearchField::Headers.into(),
                        key: header_name.as_str().to_lowercase(),
                        op,
                    });
                }
                (None, _) => {}
            }
        }
        EmailFilter::InMailbox(mailbox) => {
            filters.push(SearchFilter::is_in_set(RoaringBitmap::from_iter(
                cache
                    .in_mailbox(mailbox.document_id())
                    .map(|item| item.document_id()),
            )))
        }
        EmailFilter::InMailboxOtherThan(mailboxes) => {
            let mailboxes = mailboxes
                .into_iter()
                .map(|m| m.document_id())
                .collect::<AHashSet<_>>();
            filters.push(SearchFilter::is_in_set(RoaringBitmap::from_iter(
                cache.emails.iter().filter_map(|item| {
                    if item
                        .mailboxes()
                        .iter()
                        .any(|mb| !mailboxes.contains(&mb.mailbox_id))
                    {
                        Some(item.document_id())
                    } else {
                        None
                    }
                }),
            )));
        }
        EmailFilter::Before(date) => {
            filters.push(SearchFilter::is_in_set(RoaringBitmap::from_iter(
                cache
                    .received(date.timestamp(), SearchOperator::LowerThan)
                    .map(|m| m.document_id()),
            )))
        }
        EmailFilter::After(date) => {
            filters.push(SearchFilter::is_in_set(RoaringBitmap::from_iter(
                cache
                    .received(date.timestamp(), SearchOperator::GreaterEqualThan)
                    .map(|m| m.document_id()),
            )))
        }
        EmailFilter::MinSize(size) => {
            filters.push(SearchFilter::is_in_set(RoaringBitmap::from_iter(
                cache
                    .size(size, SearchOperator::GreaterEqualThan)
                    .map(|m| m.document_id()),
            )))
        }
        EmailFilter::MaxSize(size) => {
            filters.push(SearchFilter::is_in_set(RoaringBitmap::from_iter(
                cache
                    .size(size, SearchOperator::LowerThan)
                    .map(|m| m.document_id()),
            )))
        }
        EmailFilter::AllInThreadHaveKeyword(ref keyword)
        | EmailFilter::SomeInThreadHaveKeyword(ref keyword)
        | EmailFilter::NoneInThreadHaveKeyword(ref keyword) => {
            let all = matches!(condition, EmailFilter::AllInThreadHaveKeyword(_));
            let none = matches!(condition, EmailFilter::NoneInThreadHaveKeyword(_));
            let visible = visible_ids(cache, access, visible);
            let documents = match map {
                Some(map) => za_thread_keywords(map.view, keyword, all, None, visible, |message| {
                    map.thread_of(message.document_id())
                }),
                None => thread_keywords(cache, keyword, all, None, visible),
            };
            if none {
                filters.push(SearchFilter::Not);
            }
            filters.push(SearchFilter::is_in_set(documents));
            if none {
                filters.push(SearchFilter::End);
            }
        }
        EmailFilter::HasKeyword(keyword) => filters.push(SearchFilter::is_in_set(
            RoaringBitmap::from_iter(cache.with_keyword(&keyword).map(|item| item.document_id())),
        )),
        EmailFilter::NotKeyword(keyword) => {
            filters.push(SearchFilter::is_in_set(RoaringBitmap::from_iter(
                cache
                    .without_keyword(&keyword)
                    .map(|item| item.document_id()),
            )))
        }
        EmailFilter::HasAttachment(has_attach) => {
            let keyword = if has_attach {
                Keyword::HasAttachment
            } else {
                Keyword::HasNoAttachment
            };

            filters.push(SearchFilter::is_in_set(RoaringBitmap::from_iter(
                cache.with_keyword(&keyword).map(|item| item.document_id()),
            )));
=======
            MailCondition::Header(name, header.next())
>>>>>>> a0b3c630c1dab5b43ab83e9c64246b3bc1b9850e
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
