/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use crate::DavError;
use common::{
    KV_LOCK_DAV, Server,
    auth::AccessToken,
    za::lease::{ZaUidLease, ZaUidLeaseGuard},
};
use dav_proto::{Condition, RequestHeaders};
use groupware::cache::GroupwareCache;
use hyper::StatusCode;
use std::{ops::RangeInclusive, time::Duration};
use store::{
    InMemoryStore, U32_LEN, U64_LEN,
    rand::{self, RngExt},
    write::{AssignedIds, BatchBuilder},
    xxhash_rust::xxh3::xxh3_64,
};
use trc::AddContext;
use types::collection::SyncCollection;

const CREATE_LOCK_EXPIRY_SECS: u64 = 10;
const CREATE_LOCK_ATTEMPTS: u32 = 3;
const CREATE_LOCK_RETRY_MS: RangeInclusive<u64> = 500..=1500;
const CREATE_LOCK_KEY_LEN: usize = U32_LEN + 1 + U64_LEN;

pub(crate) struct CreateLock {
    key: [u8; CREATE_LOCK_KEY_LEN],
}

pub(crate) trait CreateLockHandler: Sync + Send {
    fn lock_create(
        &self,
        access_token: &AccessToken,
        account_id: u32,
        collection: SyncCollection,
        path: &str,
        headers: &RequestHeaders<'_>,
    ) -> impl Future<Output = crate::Result<CreateLock>> + Send;

    fn commit_create(
        &self,
        lock: CreateLock,
        batch: BatchBuilder,
    ) -> impl Future<Output = trc::Result<AssignedIds>> + Send;

    fn release_create_lock(&self, lock: &CreateLock) -> impl Future<Output = ()> + Send;
}

impl CreateLockHandler for Server {
    async fn lock_create(
        &self,
        access_token: &AccessToken,
        account_id: u32,
        collection: SyncCollection,
        path: &str,
        headers: &RequestHeaders<'_>,
    ) -> crate::Result<CreateLock> {
        let lock = CreateLock::new(account_id, collection, path);
        let store = self.in_memory_store();
        let min_change_id = if matches!(store, InMemoryStore::Local(_)) {
            0
        } else {
            u64::MAX
        };
        let mut attempts = 1;
        while !store
            .try_lock(KV_LOCK_DAV, &lock.key, CREATE_LOCK_EXPIRY_SECS)
            .await
            .caused_by(trc::location!())?
        {
            if attempts == CREATE_LOCK_ATTEMPTS {
                return Err(DavError::Code(StatusCode::SERVICE_UNAVAILABLE));
            }
            attempts += 1;
            let backoff = rand::rng().random_range(CREATE_LOCK_RETRY_MS);
            tokio::time::sleep(Duration::from_millis(backoff)).await;
            if resource_exists(
                self,
                access_token,
                account_id,
                collection,
                path,
                min_change_id,
            )
            .await?
            {
                return Err(created_concurrently(headers));
            }
        }

        match resource_exists(
            self,
            access_token,
            account_id,
            collection,
            path,
            min_change_id,
        )
        .await
        {
            Ok(false) => Ok(lock),
            Ok(true) => {
                self.release_create_lock(&lock).await;
                Err(created_concurrently(headers))
            }
            Err(err) => {
                self.release_create_lock(&lock).await;
                Err(err.into())
            }
        }
    }

    async fn commit_create(
        &self,
        lock: CreateLock,
        batch: BatchBuilder,
    ) -> trc::Result<AssignedIds> {
        let result = self.commit_batch(batch).await;
        self.release_create_lock(&lock).await;
        result
    }

    async fn release_create_lock(&self, lock: &CreateLock) {
        if let Err(err) = self
            .in_memory_store()
            .remove_lock(KV_LOCK_DAV, &lock.key)
            .await
        {
            trc::error!(
                err.details("Failed to release resource creation lock")
                    .caused_by(trc::location!())
            );
        }
    }
}

impl CreateLock {
    fn new(account_id: u32, collection: SyncCollection, path: &str) -> Self {
        let mut key = [0u8; CREATE_LOCK_KEY_LEN];
        for (dst, src) in key.iter_mut().zip(
            account_id
                .to_be_bytes()
                .into_iter()
                .chain([u8::from(collection)])
                .chain(xxh3_64(path.as_bytes()).to_be_bytes()),
        ) {
            *dst = src;
        }
        CreateLock { key }
    }
}

async fn resource_exists(
    server: &Server,
    access_token: &AccessToken,
    account_id: u32,
    collection: SyncCollection,
    path: &str,
    min_change_id: u64,
) -> trc::Result<bool> {
    server
        .fetch_groupware_resources_at(
            access_token.account_id(),
            account_id,
            collection,
            min_change_id,
        )
        .await
        .caused_by(trc::location!())
        .map(|resources| resources.by_path(path).is_some())
}

/// Reserve the name of a protected event using the same transaction store
/// as the sealed insert and inbox writes. The ordinary DAV lock does not
/// participate in either transaction.
pub(crate) async fn lock_keyed_event_create(
    server: &Server,
    access_token: &AccessToken,
    account_id: u32,
    calendar_id: u32,
    name: &str,
    headers: &RequestHeaders<'_>,
) -> crate::Result<ZaUidLeaseGuard> {
    let store = server.store();
    for attempt in 0..CREATE_LOCK_ATTEMPTS {
        if attempt > 0 {
            let backoff = rand::rng().random_range(CREATE_LOCK_RETRY_MS);
            tokio::time::sleep(Duration::from_millis(backoff)).await;
        }
        if let Some(lease) = ZaUidLease::try_acquire_dav_path(
            store,
            account_id,
            calendar_id,
            name,
            CREATE_LOCK_EXPIRY_SECS,
        )
        .await?
        {
            let guard = ZaUidLeaseGuard::new(store.clone(), lease);
            match guard.lease().is_current(store).await {
                Ok(true) => {
                    let err = match keyed_event_path_exists(
                        server,
                        access_token,
                        account_id,
                        calendar_id,
                        name,
                    )
                    .await
                    {
                        Ok(Some(false)) => return Ok(guard),
                        Ok(Some(true)) => created_concurrently(headers),
                        Ok(None) => DavError::Code(StatusCode::CONFLICT),
                        Err(err) => err.into(),
                    };
                    guard.release().await;
                    return Err(err);
                }
                Ok(false) => guard.abandon(),
                Err(err) => {
                    guard.release().await;
                    return Err(err.into());
                }
            }
        }
    }

    if keyed_event_path_exists(server, access_token, account_id, calendar_id, name).await?
        == Some(true)
    {
        Err(created_concurrently(headers))
    } else {
        Err(DavError::Code(StatusCode::SERVICE_UNAVAILABLE))
    }
}

/// Revalidate the archive-backed resource index, including on local lookup
/// configurations. Resolve the calendar by ID so the same stored child name
/// is checked even if another request renamed the parent.
pub(crate) async fn keyed_event_path_exists(
    server: &Server,
    access_token: &AccessToken,
    account_id: u32,
    calendar_id: u32,
    name: &str,
) -> trc::Result<Option<bool>> {
    server.store().invalidate_read_snapshot();
    let resources = server
        .fetch_groupware_resources_at(
            access_token.account_id(),
            account_id,
            SyncCollection::Calendar,
            u64::MAX,
        )
        .await
        .caused_by(trc::location!())?;
    Ok(resources
        .container_resource_path_by_id(calendar_id)
        .map(|parent| {
            resources
                .by_path(&format!("{}/{}", parent.path(), name))
                .is_some()
        }))
}

pub(crate) fn created_concurrently(headers: &RequestHeaders<'_>) -> DavError {
    let requires_absent = headers.if_.iter().any(|if_| {
        if_.resource.is_none()
            && if_
                .list
                .iter()
                .any(|cond| matches!(cond, Condition::Exists { is_not: true }))
    });
    if requires_absent {
        DavError::Code(StatusCode::PRECONDITION_FAILED)
    } else {
        trc::StoreEvent::AssertValueFailed
            .into_err()
            .details("Resource was created concurrently")
            .caused_by(trc::location!())
            .into()
    }
}

/// Exercise conditional admission against the stored resources of a test account.
#[cfg(feature = "test_mode")]
pub async fn za_test_conditional_event_create(
    server: &Server,
    access_token: &AccessToken,
    calendar_id: u32,
    name: &str,
) -> Result<(), StatusCode> {
    let mut headers = RequestHeaders::default();
    assert!(headers.parse("If-None-Match", "*"));
    match lock_keyed_event_create(
        server,
        access_token,
        access_token.account_id(),
        calendar_id,
        name,
        &headers,
    )
    .await
    {
        Ok(lease) => {
            lease.release().await;
            Ok(())
        }
        Err(DavError::Code(status)) => Err(status),
        Err(_) => Err(StatusCode::INTERNAL_SERVER_ERROR),
    }
}
