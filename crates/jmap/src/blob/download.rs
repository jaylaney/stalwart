/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use super::embedded::EmbeddedBlobs;
use common::{
    GroupwareResourceRef, GroupwareResources, Server,
    auth::AccessToken,
    sharing::EffectiveAcl,
    storage::blob::{FetchedBlob, SectionDecode},
};
use email::cache::MessageCacheFetch;
use email::cache::email::MessageCacheAccess;
use email::cache::mailbox::MailboxCacheAccess;
use email::message::metadata::MetadataRow;
use email::message::za::view::{ZaMailView, za_readable};
use groupware::cache::GroupwareCache;
use http_proto::range::{ByteRange, ContentRange};
use hyper::body::Bytes;
use registry::schema::enums::Permission;
use std::{future::Future, ops::Range};
use store::ValueKey;
// SPDX-SnippetBegin
// SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
// SPDX-License-Identifier: LicenseRef-SEL
#[cfg(feature = "enterprise")]
use smtp::queue::{Message, spool::SmtpSpool};
// SPDX-SnippetEnd
use trc::AddContext;
use types::acl::Acl;
use types::blob::{BlobClass, BlobId, BlobSection};
use types::collection::{Collection, SyncCollection};
use types::field::EmailField;

pub struct DownloadedBlob {
    pub bytes: FetchedBlob,
    pub extra_headers_len: usize,
}

pub enum BlobContents {
    Plain(FetchedBlob),
    Message {
        headers: Vec<u8>,
        body_offset: usize,
        blob: FetchedBlob,
    },
}

pub enum RangedContents {
    Partial {
        prefix: Option<Bytes>,
        body: Bytes,
        range: ContentRange,
    },
    Unsatisfiable {
        total: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlobAccess {
    Denied,
    Allowed { size: Option<u64> },
}

impl BlobAccess {
    pub fn is_allowed(&self) -> bool {
        matches!(self, BlobAccess::Allowed { .. })
    }
}

impl BlobContents {
    pub fn into_downloaded(self) -> trc::Result<DownloadedBlob> {
        match self {
            BlobContents::Plain(bytes) => Ok(DownloadedBlob {
                bytes,
                extra_headers_len: 0,
            }),
            BlobContents::Message {
                headers,
                body_offset,
                mut blob,
            } => {
                blob.replace_prefix(body_offset, &headers)
                    .caused_by(trc::location!())?;
                Ok(DownloadedBlob {
                    bytes: blob,
                    extra_headers_len: headers.len().saturating_sub(body_offset),
                })
            }
        }
    }

    pub fn into_http_parts(self) -> trc::Result<(Option<Bytes>, Bytes)> {
        match self {
            BlobContents::Plain(bytes) => Ok((None, bytes.into())),
            BlobContents::Message {
                headers,
                body_offset,
                mut blob,
            } => {
                blob.try_reserve_extra(headers.capacity())
                    .caused_by(trc::location!())?;
                let body = Bytes::from(blob);
                let body = body.slice(body_offset.min(body.len())..);
                Ok((Some(headers.into()), body))
            }
        }
    }
}

impl DownloadedBlob {
    pub fn stored_len(&self, blob_id: &BlobId) -> Option<usize> {
        (blob_id.section.is_none() && !matches!(blob_id.class, BlobClass::Embedded { .. }))
            .then(|| self.bytes.len().saturating_sub(self.extra_headers_len))
    }
}

pub trait BlobDownload: Sync + Send {
    fn blob_download(
        &self,
        blob_id: &BlobId,
        access_token: &AccessToken,
    ) -> impl Future<Output = trc::Result<Option<FetchedBlob>>> + Send;

    fn blob_download_with_extra(
        &self,
        blob_id: &BlobId,
        access_token: &AccessToken,
    ) -> impl Future<Output = trc::Result<Option<DownloadedBlob>>> + Send;

    fn blob_contents(
        &self,
        blob_id: &BlobId,
        access_token: &AccessToken,
    ) -> impl Future<Output = trc::Result<Option<BlobContents>>> + Send;

    fn blob_contents_range(
        &self,
        blob_id: &BlobId,
        access_token: &AccessToken,
        range: ByteRange,
    ) -> impl Future<Output = trc::Result<Option<RangedContents>>> + Send;

    fn has_access_blob(
        &self,
        blob_id: &BlobId,
        access_token: &AccessToken,
    ) -> impl Future<Output = trc::Result<BlobAccess>> + Send;

    fn read_blob_contents(
        &self,
        blob_id: &BlobId,
        size: Option<u64>,
    ) -> impl Future<Output = trc::Result<Option<BlobContents>>> + Send;
}

impl BlobDownload for Server {
    async fn blob_download(
        &self,
        blob_id: &BlobId,
        access_token: &AccessToken,
    ) -> trc::Result<Option<FetchedBlob>> {
        self.blob_download_with_extra(blob_id, access_token)
            .await
            .map(|blob| blob.map(|blob| blob.bytes))
    }

    async fn blob_download_with_extra(
        &self,
        blob_id: &BlobId,
        access_token: &AccessToken,
    ) -> trc::Result<Option<DownloadedBlob>> {
        self.blob_contents(blob_id, access_token)
            .await?
            .map(BlobContents::into_downloaded)
            .transpose()
    }

    async fn blob_contents(
        &self,
        blob_id: &BlobId,
        access_token: &AccessToken,
    ) -> trc::Result<Option<BlobContents>> {
        let BlobAccess::Allowed { size } = self.has_access_blob(blob_id, access_token).await?
        else {
            return Ok(None);
        };

        // Mail spec 5.7, 7: a key account's message or upload, opened with
        // the request's keys, before any read of the stored bytes.
        if let Some(contents) = za_sealed_contents(self, blob_id, access_token, size).await? {
            return Ok(contents);
        }
        self.read_blob_contents(blob_id, size).await
    }

    async fn blob_contents_range(
        &self,
        blob_id: &BlobId,
        access_token: &AccessToken,
        range: ByteRange,
    ) -> trc::Result<Option<RangedContents>> {
        let BlobAccess::Allowed { size } = self.has_access_blob(blob_id, access_token).await?
        else {
            return Ok(None);
        };

        // Mail spec 5.7, 7: a sealed source is never read raw, not even a
        // range of it: it is opened whole with the request's keys, then cut.
        let za_sealed = za_sealed_contents(self, blob_id, access_token, size).await?;
        if za_sealed.is_none()
            && let Some(total) = size.filter(|_| is_stored_verbatim(blob_id))
        {
            let Some(resolved) = range.resolve(total) else {
                return Ok(Some(RangedContents::Unsatisfiable { total }));
            };
            let start = resolved.start;
            let length = resolved.end - resolved.start;
            match self
                .fetch_blob(&blob_id.hash, usize_range(resolved), size)
                .await
                .caused_by(trc::location!())?
            {
                Some(bytes) if bytes.len() as u64 == length => {
                    return Ok(Some(RangedContents::Partial {
                        prefix: None,
                        body: bytes.into(),
                        range: ContentRange { start, total },
                    }));
                }
                Some(_) => {}
                None => return Ok(None),
            }
        }

        let contents = match za_sealed {
            Some(contents) => contents,
            None => self.read_blob_contents(blob_id, size).await?,
        };
        let Some(contents) = contents else {
            return Ok(None);
        };
        let (prefix, body) = contents.into_http_parts()?;
        let total = (prefix.as_ref().map_or(0, Bytes::len) + body.len()) as u64;
        let Some(resolved) = range.resolve(total) else {
            return Ok(Some(RangedContents::Unsatisfiable { total }));
        };
        let start = resolved.start;
        let (prefix, body) = slice_http_parts(prefix, body, usize_range(resolved));
        Ok(Some(RangedContents::Partial {
            prefix,
            body,
            range: ContentRange { start, total },
        }))
    }

    async fn has_access_blob(
        &self,
        blob_id: &BlobId,
        access_token: &AccessToken,
    ) -> trc::Result<BlobAccess> {
        if let BlobClass::Embedded {
            account_id,
            collection,
            document_id,
        } = &blob_id.class
        {
            // Spec 9: never for a key account's calendar data.
            if za_calendar_data(self, *collection, *account_id).await? {
                return Ok(BlobAccess::Denied);
            }
            return self
                .has_access_embedded_blob(access_token, *account_id, *collection, *document_id)
                .await
                .map(|allowed| {
                    if allowed {
                        BlobAccess::Allowed { size: None }
                    } else {
                        BlobAccess::Denied
                    }
                });
        }

        if blob_id.class.is_superuser() && access_token.has_permission(Permission::FetchAnyBlob) {
            return Ok(BlobAccess::Allowed { size: None });
        }

        let Some(size) = self
            .store()
            .blob_link_size(&blob_id.hash, &blob_id.class)
            .await
            .caused_by(trc::location!())?
        else {
            return Ok(BlobAccess::Denied);
        };

        let allowed = match &blob_id.class {
            BlobClass::Linked {
                account_id,
                collection,
                document_id,
            } => {
                if za_calendar_data(self, *collection, *account_id).await? {
                    // Spec 9: never for a key account's calendar data.
                    false
                } else if access_token.is_member(*account_id) {
                    true
                } else if matches!(Collection::from(*collection), Collection::Email)
                    && self
                        .za_foreign_key_account(access_token, *account_id)
                        .await?
                {
                    // Mail spec 6.3 and 10, rulings R34 and 60: a key account's
                    // message is reached only by its own sessions. Another
                    // token's request is not found, as without a grant, and
                    // the account's message cache is not read.
                    false
                } else {
                    match Collection::from(*collection) {
                        Collection::Email => {
                            let cache = self
                                .get_cached_messages(*account_id)
                                .await
                                .caused_by(trc::location!())?;
                            cache.email_by_id(document_id).is_some_and(|message| {
                                message.mailboxes().iter().any(|mailbox| {
                                    cache.mailbox_by_id(&mailbox.mailbox_id).is_some_and(
                                        |mailbox| {
                                            mailbox
                                                .acls
                                                .as_slice()
                                                .effective_acl(access_token)
                                                .contains(Acl::ReadItems)
                                        },
                                    )
                                })
                            })
                        }
                        Collection::FileNode => self
                            .fetch_groupware_resources(
                                access_token.account_id(),
                                *account_id,
                                SyncCollection::FileNode,
                            )
                            .await
                            .caused_by(trc::location!())?
                            .file_acl(access_token, *document_id)
                            .contains(Acl::ReadItems),
                        collection @ (Collection::ContactCard | Collection::CalendarEvent) => {
                            let resources = self
                                .fetch_groupware_resources(
                                    access_token.account_id(),
                                    *account_id,
                                    SyncCollection::from(collection),
                                )
                                .await
                                .caused_by(trc::location!())?;
                            resources.item_by_id(*document_id).is_some_and(|item| {
                                is_shared_item_readable(&resources, item, access_token)
                            })
                        }
                        _ => false,
                    }
                }
            }
            BlobClass::Reserved { account_id, .. } => access_token.is_member(*account_id),
            BlobClass::Embedded { .. } => false,
            BlobClass::Queued { queue_id } => {
                access_token.has_permission(Permission::SysQueuedMessageGet)
                    && is_queued_blob_visible(self, access_token, *queue_id).await?
            }
        };

        Ok(if allowed {
            BlobAccess::Allowed {
                size: Some(size).filter(|size| *size != 0),
            }
        } else {
            BlobAccess::Denied
        })
    }

    async fn read_blob_contents(
        &self,
        blob_id: &BlobId,
        size: Option<u64>,
    ) -> trc::Result<Option<BlobContents>> {
        if matches!(blob_id.class, BlobClass::Embedded { .. }) {
            return match self
                .embedded_blob(blob_id)
                .await
                .caused_by(trc::location!())?
            {
                Some(bytes) => self
                    .account_blob(bytes)
                    .map(|blob| Some(BlobContents::Plain(blob))),
                None => Ok(None),
            };
        } else if let Some(section) = &blob_id.section {
            return self
                .fetch_blob_section(&blob_id.hash, section, size)
                .await
                .caused_by(trc::location!())
                .map(|blob| blob.map(BlobContents::Plain));
        }

        let Some(blob) = self
            .fetch_blob(&blob_id.hash, 0..usize::MAX, size)
            .await
            .caused_by(trc::location!())?
        else {
            return Ok(None);
        };
        if let BlobClass::Linked {
            account_id,
            collection,
            document_id,
        } = &blob_id.class
            && *collection == Collection::Email as u8
            && let Some(row) = self
                .store()
                .get_value::<MetadataRow>(ValueKey::immutable(
                    *account_id,
                    Collection::Email,
                    *document_id,
                    EmailField::Metadata,
                ))
                .await
                .caused_by(trc::location!())?
        {
            let metadata = row.unarchive().caused_by(trc::location!())?;
            let body_offset = metadata.blob_body_offset();
            if metadata.headers_len() != body_offset {
                let headers = row.raw_headers().caused_by(trc::location!())?;
                return Ok(Some(BlobContents::Message {
                    headers: headers.into_owned(),
                    body_offset,
                    blob,
                }));
            }
        }

        Ok(Some(BlobContents::Plain(blob)))
    }
}

fn is_stored_verbatim(blob_id: &BlobId) -> bool {
    blob_id.section.is_none()
        && match &blob_id.class {
            BlobClass::Linked { collection, .. } => *collection != Collection::Email as u8,
            BlobClass::Reserved { .. } | BlobClass::Queued { .. } => true,
            BlobClass::Embedded { .. } => false,
        }
}

fn usize_range(range: Range<u64>) -> Range<usize> {
    usize::try_from(range.start).unwrap_or(usize::MAX)
        ..usize::try_from(range.end).unwrap_or(usize::MAX)
}

fn slice_http_parts(
    prefix: Option<Bytes>,
    body: Bytes,
    range: Range<usize>,
) -> (Option<Bytes>, Bytes) {
    let prefix_len = prefix.as_ref().map_or(0, Bytes::len);
    let prefix = prefix
        .filter(|_| range.start < prefix_len)
        .map(|prefix| prefix.slice(range.start..range.end.min(prefix_len)));
    let body_end = range.end.saturating_sub(prefix_len).min(body.len());
    let body_start = range.start.saturating_sub(prefix_len).min(body_end);
    (prefix, body.slice(body_start..body_end))
}

/// Mail spec 5.7, 7: a key account's message or upload, opened with the
/// request's keys (`Some`, holding the answer), or `None` for any other blob,
/// which upstream's reader serves. Embedded ids are read by the embedded-blob
/// path, and an SMTP queue blob through its queue authorization and the
/// ordinary path.
async fn za_sealed_contents(
    server: &Server,
    blob_id: &BlobId,
    access_token: &AccessToken,
    size: Option<u64>,
) -> trc::Result<Option<Option<BlobContents>>> {
    if matches!(
        blob_id.class,
        BlobClass::Embedded { .. } | BlobClass::Queued { .. }
    ) || !server.za_is_sealed_source(blob_id).await?
    {
        return Ok(None);
    }
    match blob_id.class {
        BlobClass::Linked {
            account_id,
            document_id,
            ..
        } => za_download_message(server, blob_id, access_token, account_id, document_id, size)
            .await
            .map(Some),
        BlobClass::Reserved { account_id, .. } => {
            za_download_upload(server, blob_id, access_token, account_id, size)
                .await
                .map(Some)
        }
        BlobClass::Embedded { .. } | BlobClass::Queued { .. } => Ok(None),
    }
}

/// Spec 9: whether a blob of `collection` in `account_id` is a key account's
/// calendar data, which no blob route serves.
async fn za_calendar_data(server: &Server, collection: u8, account_id: u32) -> trc::Result<bool> {
    if matches!(
        Collection::from(collection),
        Collection::Calendar | Collection::CalendarEvent
    ) {
        server
            .za_is_key_account(account_id)
            .await
            .caused_by(trc::location!())
    } else {
        Ok(false)
    }
}

/// Mail spec 5.7, 7: a key account's message, or a section of it, read
/// through the unsealed pair as upstream reads the stored one: a section id
/// applies its offsets, which Email/get took from the opened row (the
/// plaintext blob's coordinates), to the opened blob and transfer-decodes
/// the section; a whole-message id pairs the opened row's header section
/// with `opened[blob_body_offset..]` when they differ, as upstream's
/// `BlobContents::Message`. An unreadable message is not found (spec 10).
async fn za_download_message(
    server: &Server,
    blob_id: &BlobId,
    access_token: &AccessToken,
    account_id: u32,
    document_id: u32,
    size: Option<u64>,
) -> trc::Result<Option<BlobContents>> {
    let keys = server.za_mail_keys(access_token, account_id).await?;
    let Some(stored) = server
        .store()
        .get_value::<MetadataRow>(ValueKey::immutable(
            account_id,
            Collection::Email,
            document_id,
            EmailField::Metadata,
        ))
        .await
        .caused_by(trc::location!())?
    else {
        return Ok(None);
    };
    let Some(view) = za_readable(
        server
            .za_metadata_view(stored, keys.as_deref(), account_id, document_id)
            .await,
    )?
    else {
        return Ok(None);
    };
    let Some(blob) = server
        .fetch_blob(&blob_id.hash, 0..usize::MAX, size)
        .await
        .caused_by(trc::location!())?
    else {
        return Ok(None);
    };
    let Some(mut opened) = za_readable(
        server
            .za_open_message_blob(
                view.opened,
                keys.as_deref(),
                account_id,
                document_id,
                blob.into_bytes(),
            )
            .await,
    )?
    else {
        return Ok(None);
    };
    if let Some(section) = &blob_id.section {
        return decode_section(&opened, section)
            .map(|bytes| server.account_blob(bytes).map(BlobContents::Plain))
            .transpose();
    }
    let metadata = view.row.unarchive().caused_by(trc::location!())?;
    let body_offset = metadata.blob_body_offset();
    let headers = if metadata.headers_len() != body_offset {
        Some(
            view.row
                .raw_headers()
                .caused_by(trc::location!())?
                .into_owned(),
        )
    } else {
        None
    };
    // The bytes leave in the HTTP body.
    let blob = server.account_blob(std::mem::take(&mut *opened))?;
    Ok(Some(match headers {
        Some(headers) => BlobContents::Message {
            headers,
            body_offset,
            blob,
        },
        None => BlobContents::Plain(blob),
    }))
}

/// Mail spec 5.7, 7: a key account's upload, opened whole with the
/// request's keys; a section id is cut from the opened bytes and
/// transfer-decoded, as upstream reads a stored one. An unreadable upload
/// is not found (spec 10).
async fn za_download_upload(
    server: &Server,
    blob_id: &BlobId,
    access_token: &AccessToken,
    account_id: u32,
    size: Option<u64>,
) -> trc::Result<Option<BlobContents>> {
    let keys = server.za_mail_keys(access_token, account_id).await?;
    let Some(blob) = server
        .fetch_blob(&blob_id.hash, 0..usize::MAX, size)
        .await
        .caused_by(trc::location!())?
    else {
        return Ok(None);
    };
    let mut opened = match keys {
        Some(keys) => {
            let Some(opened) = za_readable(
                server
                    .za_open_upload_blob(&keys, account_id, blob.into_bytes())
                    .await,
            )?
            else {
                return Ok(None);
            };
            opened
        }
        // `za_mail_keys` answers `None` only for an account that is not a
        // key account (any longer, its vault record removed after the
        // sealed-source check). Upgrade ruling 176 (lens C): a sealed source
        // is never read raw, so the upload is not found.
        None => return Ok(None),
    };
    let bytes = match &blob_id.section {
        Some(section) => match decode_section(&opened, section) {
            Some(bytes) => bytes,
            None => return Ok(None),
        },
        // The bytes leave in the HTTP body.
        None => std::mem::take(&mut *opened),
    };
    server
        .account_blob(bytes)
        .map(|blob| Some(BlobContents::Plain(blob)))
}

/// `fetch_blob_section` on bytes in memory: the blob store's range read of
/// the section's outermost range (from offset 0 a range is cut at the end of
/// the blob, any other range out of it reads empty, as `BlobStore::get_blob`),
/// then upstream's decoding of the section's containers and part
/// (`SectionDecode::decode_fetched`).
fn decode_section(bytes: &[u8], section: &BlobSection) -> Option<Vec<u8>> {
    let range = section.fetch_range();
    let fetched = if range.start == 0 {
        &bytes[..range.end.min(bytes.len())]
    } else {
        bytes.get(range).unwrap_or_default()
    };
    section.decode_fetched(fetched.to_vec())
}

// SPDX-SnippetBegin
// SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
// SPDX-License-Identifier: LicenseRef-SEL
#[cfg(feature = "enterprise")]
async fn is_queued_blob_visible(
    server: &Server,
    access_token: &AccessToken,
    queue_id: u64,
) -> trc::Result<bool> {
    let Some(tenant_id) = access_token.tenant_id() else {
        return Ok(true);
    };
    match server
        .read_message_archive(queue_id)
        .await
        .caused_by(trc::location!())?
    {
        Some(archive) => Ok(archive
            .unarchive::<Message>()
            .caused_by(trc::location!())?
            .has_tenant(tenant_id)),
        None => Ok(false),
    }
}
// SPDX-SnippetEnd

#[cfg(not(feature = "enterprise"))]
async fn is_queued_blob_visible(
    _server: &Server,
    _access_token: &AccessToken,
    _queue_id: u64,
) -> trc::Result<bool> {
    Ok(true)
}

pub(crate) fn is_shared_item_readable(
    resources: &GroupwareResources,
    item: GroupwareResourceRef<'_>,
    access_token: &AccessToken,
) -> bool {
    item.child_names()
        .iter()
        .any(|name| resources.has_access_to_container(access_token, name.parent_id, Acl::ReadItems))
}

#[cfg(all(test, stalwart_tests))]
#[rustfmt::skip]
#[path = "../../../../../stalwart-tests/unit/jmap/src/blob/download/tests.rs"]
mod tests;
