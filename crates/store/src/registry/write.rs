/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use crate::{
    IterateParams, RegistryStore, SerializeInfallible, U16_LEN, U64_LEN, ValueKey,
    write::{
        BatchBuilder, MAX_ACCOUNT_ID, RegistryClass, ValueClass,
        assert::AssertValue,
        key::{DeserializeBigEndian, KeySerializer},
    },
};
use registry::{
    schema::prelude::{
        OBJ_FILTER_ACCOUNT, OBJ_NOT_STORED, OBJ_SEQ_ID, OBJ_SINGLETON, Object, ObjectInner,
        ObjectType, Property,
    },
    types::{
        EnumImpl,
        error::ValidationError,
        id::ObjectId,
        index::{IndexBuilder, IndexKey, IndexValue},
    },
};
use std::{borrow::Cow, fmt::Display};
use trc::AddContext;
use types::{collection::Collection, id::Id};
// SPDX-SnippetBegin
// SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
// SPDX-License-Identifier: LicenseRef-SEL
#[cfg(feature = "enterprise")]
use registry::schema::prelude::OBJ_FILTER_TENANT;
// SPDX-SnippetEnd

const MAX_OBJECT_PAYLOAD_SIZE: usize = 200_000;
const OBJ_ACCOUNT_SINGLETON: u64 = OBJ_SINGLETON | OBJ_FILTER_ACCOUNT;

#[derive(Debug, PartialEq, Eq)]
pub enum RegistryWriteResult {
    Success(Id),
    CannotDeleteLinked {
        object_id: ObjectId,
        linked_objects: Vec<ObjectId>,
    },
    InvalidSingletonId,
    CannotDeleteSingleton,
    NotFound {
        object_id: ObjectId,
    },
    InvalidForeignKey {
        object_id: ObjectId,
    },
    ForeignKeyOutOfScope {
        object_id: ObjectId,
        scope: ForeignKeyScope,
    },
    PrimaryKeyConflict {
        property: Property,
        existing_id: ObjectId,
    },
    ValidationError {
        errors: Vec<ValidationError>,
    },
    NotSupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForeignKeyScope {
    Tenant,
    Account,
}

pub enum RegistryWrite<'x> {
    Insert {
        object: &'x Object,
        id: Option<Id>,
    },
    Update {
        object: &'x Object,
        id: Id,
        old_object: &'x Object,
    },
    Delete {
        object_id: ObjectId,
        object: Option<&'x Object>,
        allowed_orphan_types: &'x [ObjectType],
    },
}

enum RegistryVaultGuard<'x> {
    Absent(&'x (u32, Collection, u32, ValueClass)),
    Revision(&'x (u32, Collection, u32, ValueClass), u64),
}

impl RegistryStore {
    pub async fn write(&self, write: RegistryWrite<'_>) -> trc::Result<RegistryWriteResult> {
        self.write_inner(write, None).await
    }

    /// Write a registry object while the supplied vault key is absent from the
    /// registry's transaction store. Each object and index commit chunk carries
    /// the assertion. PostgreSQL and MySQL use the ordinary write path, as
    /// those backends do not support vault setup.
    pub async fn write_fenced(
        &self,
        write: RegistryWrite<'_>,
        vault_absence: &(u32, Collection, u32, ValueClass),
    ) -> trc::Result<RegistryWriteResult> {
        self.write_inner(write, Some(RegistryVaultGuard::Absent(vault_absence)))
            .await
    }

    /// Update the registry from the observed vault value. The vault hash
    /// and the object's own revision are checked in the same transaction.
    pub async fn write_with_vault_revision(
        &self,
        write: RegistryWrite<'_>,
        vault_key: &(u32, Collection, u32, ValueClass),
        vault_hash: u64,
    ) -> trc::Result<RegistryWriteResult> {
        self.write_inner(
            write,
            Some(RegistryVaultGuard::Revision(vault_key, vault_hash)),
        )
        .await
    }

    async fn write_inner(
        &self,
        write: RegistryWrite<'_>,
        vault_guard: Option<RegistryVaultGuard<'_>>,
    ) -> trc::Result<RegistryWriteResult> {
        let mut set_index = IndexBuilder::default();
        let mut clear_index = IndexBuilder::default();

        let object;
        let object_type;
        let object_flags;
        let object_id;
        let mut item_id;

        let mut batch = BatchBuilder::new();
        let guarded = vault_guard.is_some();
        match vault_guard {
            Some(RegistryVaultGuard::Absent((account_id, collection, document_id, class)))
                if !self.store().is_pg_or_mysql() =>
            {
                batch.za_assert_absent_per_chunk(
                    *account_id,
                    *collection,
                    *document_id,
                    class.clone(),
                );
            }
            Some(RegistryVaultGuard::Revision(
                (account_id, collection, document_id, class),
                hash,
            )) => {
                batch
                    .za_one_transaction()
                    .with_account_id(*account_id)
                    .with_collection(*collection)
                    .with_document(*document_id)
                    .assert_value(class.clone(), AssertValue::Hash(hash));
            }
            _ => {}
        }

        let mut write_id = true;
        let mut generate_id = false;

        match write {
            RegistryWrite::Insert {
                object: insert_object,
                id,
            } => {
                object = insert_object;
                object_flags = object.flags();
                object_type = object.object_type();
                object_id = object_type.to_id();
                object.index(&mut set_index);

                item_id = if object_flags & OBJ_ACCOUNT_SINGLETON == OBJ_ACCOUNT_SINGLETON {
                    let Some(id) = id.filter(|id| !id.is_singleton()) else {
                        return Ok(RegistryWriteResult::InvalidSingletonId);
                    };
                    write_id = false;
                    batch.assert_value(
                        ValueClass::Registry(RegistryClass::Item {
                            object_id,
                            item_id: id.id(),
                        }),
                        AssertValue::None,
                    );
                    id.id()
                } else if let Some(id) = id {
                    id.id()
                } else if object_flags & OBJ_SINGLETON != 0 {
                    write_id = false;
                    Id::singleton().id()
                } else if object_flags & OBJ_SEQ_ID != 0 {
                    generate_id = true;
                    u64::MAX
                } else {
                    self.0.id_generator.generate()
                };
            }
            RegistryWrite::Update {
                object: update_object,
                id,
                old_object,
            } => {
                object = update_object;
                object_flags = object.flags();
                object_type = object.object_type();
                object_id = object_type.to_id();
                object.index(&mut set_index);

                // Obtain changes
                let mut old_index = IndexBuilder::default();
                old_object.index(&mut old_index);
                for key in &old_index.keys {
                    if !set_index.keys.contains(key) {
                        clear_index.keys.insert(key.clone());
                    }
                }
                set_index.keys.retain(|key| !old_index.keys.contains(key));

                // Validate singleton
                if match object_flags & OBJ_ACCOUNT_SINGLETON {
                    OBJ_ACCOUNT_SINGLETON => id.is_singleton(),
                    OBJ_SINGLETON => !id.is_singleton(),
                    _ => false,
                } {
                    return Ok(RegistryWriteResult::InvalidSingletonId);
                }

                // Assert value
                item_id = id.id();
                batch.assert_value(
                    ValueClass::Registry(RegistryClass::Item { object_id, item_id }),
                    AssertValue::Hash(old_object.revision),
                );
            }
            RegistryWrite::Delete {
                object_id,
                object,
                allowed_orphan_types,
            } => {
                return if object_id.object().flags() & OBJ_SINGLETON == 0 {
                    Box::pin(self.delete(object_id, object, allowed_orphan_types, batch)).await
                } else {
                    Ok(RegistryWriteResult::CannotDeleteSingleton)
                };
            }
        }

        if object_flags & OBJ_NOT_STORED != 0 && object_type != ObjectType::DataStore {
            return Ok(RegistryWriteResult::NotSupported);
        }

        // Validate object
        let mut errors = Vec::new();
        object.validate(&mut errors);
        if let Some(property) = set_index.keys.iter().find_map(IndexKey::text_with_nul) {
            errors.push(ValidationError::Invalid {
                property,
                value: "Indexed text cannot contain U+0000".to_string(),
            });
        }
        // SPDX-SnippetBegin
        // SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
        // SPDX-License-Identifier: LicenseRef-SEL
        #[cfg(feature = "enterprise")]
        if object.inner.member_tenant_id().is_some() || object.inner.account_id().is_some() {
            object.validate_inline_secrets(&mut errors);
        }
        // SPDX-SnippetEnd
        if !errors.is_empty() {
            return Ok(RegistryWriteResult::ValidationError { errors });
        }

        // Write to local registry
        if let ObjectInner::DataStore(data_store) = &object.inner {
            if generate_id || guarded {
                return Ok(RegistryWriteResult::NotSupported);
            }

            return self
                .write_data_store(data_store)
                .await
                .map(|_| RegistryWriteResult::Success(Id::singleton()));
        }

        // Validate foreign keys
        // SPDX-SnippetBegin
        // SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
        // SPDX-License-Identifier: LicenseRef-SEL
        #[cfg(feature = "enterprise")]
        let tenant_id = object.inner.member_tenant_id().map(|id| id.id());
        // SPDX-SnippetEnd
        let account_id = object
            .inner
            .account_id()
            .map(|id| id.id())
            .or_else(|| (object_type == ObjectType::Account).then_some(item_id));

        #[cfg(not(feature = "test_mode"))]
        let set_keys = &set_index.keys;

        #[cfg(feature = "test_mode")]
        let set_keys = set_index
            .keys
            .iter()
            .collect::<std::collections::BTreeSet<_>>();

        for key in set_keys {
            match key {
                IndexKey::ForeignKey {
                    object_id: foreign_id,
                    type_filter,
                } => {
                    // Verify that the referenced object exists
                    let item_id = foreign_id.id().id();
                    let object_id = foreign_id.object().to_id();
                    let object_flags = foreign_id.object().flags();
                    let key = if type_filter != &IndexValue::None {
                        RegistryClass::Index {
                            index_id: Property::Type.to_id(),
                            object_id,
                            item_id,
                            key: type_filter.serialize(),
                        }
                    } else {
                        RegistryClass::IndexId { object_id, item_id }
                    };

                    if !self
                        .0
                        .store
                        .key_exists(ValueKey::from(ValueClass::Registry(key)))
                        .await
                        .caused_by(trc::location!())?
                    {
                        return Ok(RegistryWriteResult::InvalidForeignKey {
                            object_id: *foreign_id,
                        });
                    }

                    // SPDX-SnippetBegin
                    // SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
                    // SPDX-License-Identifier: LicenseRef-SEL
                    #[cfg(feature = "enterprise")]
                    if let Some(tenant_id) = tenant_id
                        && (object_flags & OBJ_FILTER_TENANT) != 0
                        && !self
                            .0
                            .store
                            .key_exists(ValueKey::from(ValueClass::Registry(
                                RegistryClass::Index {
                                    index_id: Property::MemberTenantId.to_id(),
                                    object_id,
                                    item_id,
                                    key: IndexValue::U64(tenant_id).serialize(),
                                },
                            )))
                            .await
                            .caused_by(trc::location!())?
                    {
                        return Ok(RegistryWriteResult::ForeignKeyOutOfScope {
                            object_id: *foreign_id,
                            scope: ForeignKeyScope::Tenant,
                        });
                    }
                    // SPDX-SnippetEnd

                    if (object_flags & OBJ_FILTER_ACCOUNT) != 0
                        && let Some(account_id) = account_id
                        && !self
                            .0
                            .store
                            .key_exists(ValueKey::from(ValueClass::Registry(
                                RegistryClass::Index {
                                    index_id: Property::AccountId.to_id(),
                                    object_id,
                                    item_id,
                                    key: IndexValue::U64(account_id).serialize(),
                                },
                            )))
                            .await
                            .caused_by(trc::location!())?
                    {
                        return Ok(RegistryWriteResult::ForeignKeyOutOfScope {
                            object_id: *foreign_id,
                            scope: ForeignKeyScope::Account,
                        });
                    }
                }
                IndexKey::Unique {
                    property,
                    value_1,
                    value_2,
                    global,
                } => {
                    let key = ValueKey::from(ValueClass::Registry(RegistryClass::PrimaryKey {
                        object_id: (!*global).then_some(object_id),
                        index_id: property.to_id(),
                        key: serialize_composite_key(value_1, value_2),
                    }));
                    if let Some(existing_id) = self
                        .0
                        .store
                        .get_value::<ObjectId>(key)
                        .await
                        .caused_by(trc::location!())?
                        && existing_id != ObjectId::new(object_type, Id::new(item_id))
                    {
                        return Ok(RegistryWriteResult::PrimaryKeyConflict {
                            property: *property,
                            existing_id,
                        });
                    }
                }
                IndexKey::Search { .. } => {}
            }
        }

        // It's pickle time!
        let out = object.inner.to_pickled_vec();
        if out.len() > MAX_OBJECT_PAYLOAD_SIZE {
            return Ok(RegistryWriteResult::ValidationError {
                errors: vec![ValidationError::Invalid {
                    property: Property::Id,
                    value: format!(
                        "Object size {} exceeds maximum of {}",
                        out.len(),
                        MAX_OBJECT_PAYLOAD_SIZE
                    ),
                }],
            });
        }

        // Assign id
        if generate_id {
            let mut id_batch = BatchBuilder::new();
            id_batch.add_and_get(
                ValueClass::Registry(RegistryClass::IdCounter { object_id }),
                1,
            );
            item_id = self
                .0
                .store
                .write_batch(&mut id_batch)
                .await?
                .last_counter_id() as u64;
            if object_type == ObjectType::Account && item_id > u64::from(MAX_ACCOUNT_ID) {
                return Err(trc::StoreEvent::UnexpectedError
                    .caused_by(trc::location!())
                    .ctx(trc::Key::Id, item_id)
                    .details("Account id space exhausted"));
            }
        }

        // Build batch
        if write_id {
            batch.set(
                ValueClass::Registry(RegistryClass::IndexId { object_id, item_id }),
                vec![],
            );
        }

        batch
            .registry_index(object_id, item_id, set_index.keys.iter(), true)
            .registry_index(object_id, item_id, clear_index.keys.iter(), false)
            .set(
                ValueClass::Registry(RegistryClass::Item { object_id, item_id }),
                out,
            );

        self.store()
            .write_batch(&mut batch)
            .await
            .map(|_| RegistryWriteResult::Success(Id::new(item_id)))
    }

    async fn delete(
        &self,
        object_id: ObjectId,
        object: Option<&Object>,
        allowed_orphan_types: &[ObjectType],
        mut batch: BatchBuilder,
    ) -> trc::Result<RegistryWriteResult> {
        let object_type = object_id.object();
        let object_type_id = object_type.to_id();
        let id = object_id.id();
        let item_id = id.id();

        // Fetch object
        let object = if let Some(object) = object {
            Cow::Borrowed(object)
        } else if let Some(object) = self.get(object_id).await? {
            Cow::Owned(object)
        } else {
            return Ok(RegistryWriteResult::NotFound {
                object_id: ObjectId::new(object_type, id),
            });
        };

        // Validate tenant and account changes
        let mut clear_index = IndexBuilder::default();
        object.index(&mut clear_index);

        // Validate relationships
        let mut linked = self.linked_objects(object_id).await?;
        if !linked.is_empty() {
            if !allowed_orphan_types.is_empty() {
                linked.retain(|object_id| !allowed_orphan_types.contains(&object_id.object()));
            }

            if !linked.is_empty() {
                return Ok(RegistryWriteResult::CannotDeleteLinked {
                    object_id: ObjectId::new(object_type, id),
                    linked_objects: linked,
                });
            }
        }

        // Build deletion batch
        batch
            .assert_value(
                ValueClass::Registry(RegistryClass::Item {
                    object_id: object_type_id,
                    item_id,
                }),
                AssertValue::Hash(object.revision),
            )
            .clear(ValueClass::Registry(RegistryClass::Item {
                object_id: object_type_id,
                item_id,
            }))
            .clear(ValueClass::Registry(RegistryClass::IndexId {
                object_id: object_type_id,
                item_id,
            }))
            .registry_index(object_type_id, item_id, clear_index.keys.iter(), false);

        // SPDX-SnippetBegin
        // SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
        // SPDX-License-Identifier: LicenseRef-SEL
        #[cfg(feature = "enterprise")]
        match object_type {
            ObjectType::Tenant => {
                batch.clear(ValueClass::TenantQuota(id.document_id()));
            }
            ObjectType::Account => {
                if let Some(tenant_id) = object.inner.member_tenant_id() {
                    let used_quota = self
                        .0
                        .store
                        .get_counter(ValueKey {
                            account_id: id.document_id(),
                            collection: 0,
                            document_id: 0,
                            class: ValueClass::Quota,
                        })
                        .await
                        .caused_by(trc::location!())?;
                    if used_quota != 0 {
                        batch.add(
                            ValueClass::TenantQuota(tenant_id.document_id()),
                            -used_quota,
                        );
                    }
                }
            }
            _ => {}
        }
        // SPDX-SnippetEnd

        self.0
            .store
            .write_batch(&mut batch)
            .await
            .map(|_| RegistryWriteResult::Success(Id::from(item_id)))
            .caused_by(trc::location!())
    }

    pub async fn linked_objects(&self, object_id: ObjectId) -> trc::Result<Vec<ObjectId>> {
        let object_type_id = object_id.object().to_id();
        let item_id = object_id.id().id();
        let mut linked = Vec::new();
        let from_key = ValueKey::from(ValueClass::Registry(RegistryClass::Reference {
            to_object_id: object_type_id,
            to_item_id: item_id,
            from_object_id: 0,
            from_item_id: 0,
        }));
        let to_key = ValueKey::from(ValueClass::Registry(RegistryClass::Reference {
            to_object_id: object_type_id,
            to_item_id: item_id,
            from_object_id: u16::MAX,
            from_item_id: u64::MAX,
        }));

        self.0
            .store
            .iterate(
                IterateParams::new(from_key, to_key).no_values().ascending(),
                |key, _| {
                    let object =
                        ObjectType::from_id(key.deserialize_be_u16((U16_LEN * 2) + U64_LEN)?)
                            .ok_or_else(|| {
                                trc::EventType::Registry(trc::RegistryEvent::DeserializationError)
                                    .into_err()
                                    .caused_by(trc::location!())
                                    .ctx(trc::Key::Key, key)
                            })?;
                    let id = key.deserialize_be_u64((U16_LEN * 3) + U64_LEN)?;
                    linked.push(ObjectId::new(object, Id::new(id)));

                    Ok(true)
                },
            )
            .await
            .caused_by(trc::location!())
            .map(|_| linked)
    }

    #[inline(always)]
    pub fn assign_id(&self) -> u64 {
        self.0.id_generator.generate()
    }
}

impl BatchBuilder {
    pub fn registry_index<'x>(
        &mut self,
        object_id: u16,
        item_id: u64,
        index_keys: impl Iterator<Item = &'x IndexKey<'x>>,
        is_set: bool,
    ) -> &mut Self {
        for key in index_keys {
            let (key, value) = match key {
                IndexKey::Search { property, value } => (
                    RegistryClass::Index {
                        index_id: property.to_id(),
                        object_id,
                        item_id,
                        key: search_key(value),
                    },
                    vec![],
                ),
                IndexKey::Unique {
                    property,
                    value_1,
                    value_2,
                    global,
                } => (
                    RegistryClass::PrimaryKey {
                        object_id: (!*global).then_some(object_id),
                        index_id: property.to_id(),
                        key: serialize_composite_key(value_1, value_2),
                    },
                    KeySerializer::new(U16_LEN + U64_LEN)
                        .write(object_id)
                        .write(item_id)
                        .finalize(),
                ),
                IndexKey::ForeignKey {
                    object_id: to_object_id,
                    ..
                } => (
                    RegistryClass::Reference {
                        to_object_id: to_object_id.object().to_id(),
                        to_item_id: to_object_id.id().id(),
                        from_item_id: item_id,
                        from_object_id: object_id,
                    },
                    vec![],
                ),
            };
            if is_set {
                if !value.is_empty() {
                    self.assert_value(ValueClass::Registry(key.clone()), ());
                }
                self.set(ValueClass::Registry(key), value);
            } else {
                self.clear(ValueClass::Registry(key));
            }
        }
        self
    }
}

pub(crate) const TEXT_TERMINATOR: u8 = 0;

fn serialize_composite_key(value_1: &IndexValue<'_>, value_2: &IndexValue<'_>) -> Vec<u8> {
    let mut key = value_1.serialize();
    match value_2 {
        IndexValue::Text(text) => {
            key.push(TEXT_TERMINATOR);
            key.extend_from_slice(text.as_bytes());
        }
        IndexValue::Bytes(bytes) => {
            key.push(TEXT_TERMINATOR);
            key.extend_from_slice(bytes);
        }
        IndexValue::U64(num) => key.extend_from_slice(&num.to_be_bytes()),
        IndexValue::I64(num) => key.extend_from_slice(&num.to_be_bytes()),
        IndexValue::U32(num) => key.extend_from_slice(&num.to_be_bytes()),
        IndexValue::U16(num) => key.extend_from_slice(&num.to_be_bytes()),
        IndexValue::None => {}
    }
    key
}

fn search_key(value: &IndexValue<'_>) -> Vec<u8> {
    match value {
        IndexValue::Text(text) => {
            let mut key = Vec::with_capacity(text.len() + 1);
            key.extend_from_slice(text.as_bytes());
            key.push(TEXT_TERMINATOR);
            key
        }
        value => value.serialize(),
    }
}

impl SerializeInfallible for IndexValue<'_> {
    fn serialize(&self) -> Vec<u8> {
        match self {
            IndexValue::Text(text) => text.as_bytes().to_vec(),
            IndexValue::Bytes(bytes) => bytes.clone(),
            IndexValue::U64(num) => num.to_be_bytes().to_vec(),
            IndexValue::I64(num) => num.to_be_bytes().to_vec(),
            IndexValue::U32(num) => num.to_be_bytes().to_vec(),
            IndexValue::U16(num) => num.to_be_bytes().to_vec(),
            IndexValue::None => vec![],
        }
    }
}

impl<'x> RegistryWrite<'x> {
    pub fn insert(object: &'x Object) -> Self {
        RegistryWrite::Insert { object, id: None }
    }

    pub fn insert_with_id(id: Id, object: &'x Object) -> Self {
        RegistryWrite::Insert {
            object,
            id: Some(id),
        }
    }

    pub fn update(id: Id, object: &'x Object, old_object: &'x Object) -> Self {
        RegistryWrite::Update {
            object,
            id,
            old_object,
        }
    }

    pub fn delete(object_id: ObjectId) -> Self {
        RegistryWrite::Delete {
            object_id,
            object: None,
            allowed_orphan_types: &[],
        }
    }

    pub fn delete_object(object_id: ObjectId, object: &'x Object) -> Self {
        RegistryWrite::Delete {
            object_id,
            object: Some(object),
            allowed_orphan_types: &[],
        }
    }
}

impl Display for ForeignKeyScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            ForeignKeyScope::Tenant => "tenant",
            ForeignKeyScope::Account => "account",
        })
    }
}

impl Display for RegistryWriteResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RegistryWriteResult::Success(id) => write!(f, "Success: {}", id),
            RegistryWriteResult::CannotDeleteLinked {
                object_id,
                linked_objects,
            } => {
                write!(f, "Cannot delete {} because it is linked to: ", object_id)?;
                for linked in linked_objects {
                    write!(f, "{}, ", linked)?;
                }
                Ok(())
            }
            RegistryWriteResult::InvalidSingletonId => write!(f, "Invalid singleton id"),
            RegistryWriteResult::CannotDeleteSingleton => write!(f, "Cannot delete singleton"),
            RegistryWriteResult::NotFound { object_id } => write!(f, "Not found: {}", object_id),
            RegistryWriteResult::InvalidForeignKey { object_id } => {
                write!(f, "Invalid foreign key: {}", object_id)
            }
            RegistryWriteResult::ForeignKeyOutOfScope { object_id, scope } => {
                write!(f, "{object_id} is not in the same {scope} as this object")
            }
            RegistryWriteResult::PrimaryKeyConflict {
                property,
                existing_id,
            } => {
                write!(
                    f,
                    "Primary key conflict on property {:?} with existing object {}",
                    property.as_str(),
                    existing_id
                )
            }
            RegistryWriteResult::ValidationError { errors } => {
                write!(f, "Validation error: ")?;
                for error in errors {
                    write!(f, "{}, ", error)?;
                }
                Ok(())
            }
            RegistryWriteResult::NotSupported => write!(f, "Operation not supported"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RegistryStoreInner, backend::ephemeral::EphemeralStore, registry::RegistryQuery};
    use registry::schema::structs::Domain;
    use types::field::PrincipalField;

    fn registry_with_store(store: crate::Store) -> RegistryStore {
        let mut inner = RegistryStoreInner::new(Default::default());
        inner.store = store;
        RegistryStore(inner.into())
    }

    #[tokio::test]
    async fn registry_vault_fence_protects_objects_and_indexes() {
        check_vault_absence(EphemeralStore::open()).await;
    }

    async fn check_vault_absence(store: crate::Store) {
        let registry = registry_with_store(store);
        let fence = (
            41,
            Collection::Principal,
            0,
            PrincipalField::ZeroAccessVault.into(),
        );

        let original_name = "original.example";
        let blocked_name = "blocked.example";
        let original: Object = Domain {
            name: original_name.to_string(),
            ..Default::default()
        }
        .into();
        let blocked: Object = Domain {
            name: blocked_name.to_string(),
            ..Default::default()
        }
        .into();
        let saved_id = Id::new(1);
        let blocked_id = Id::new(2);
        let saved_object = ObjectId::new(ObjectType::Domain, saved_id);

        assert_eq!(
            registry
                .write_fenced(RegistryWrite::insert_with_id(saved_id, &original), &fence)
                .await
                .unwrap(),
            RegistryWriteResult::Success(saved_id)
        );
        let saved = registry.get(saved_object).await.unwrap().unwrap();
        let mut marker = BatchBuilder::new();
        marker
            .with_account_id(fence.0)
            .with_collection(fence.1)
            .with_document(fence.2)
            .set(fence.3.clone(), vec![1u8]);
        registry.store().write_batch(&mut marker).await.unwrap();

        for write in [
            RegistryWrite::insert_with_id(blocked_id, &blocked),
            RegistryWrite::update(saved_id, &blocked, &saved),
            RegistryWrite::delete(saved_object),
        ] {
            let error = registry.write_fenced(write, &fence).await.unwrap_err();
            assert!(error.is_assertion_failure());
        }

        assert_eq!(
            registry.get(saved_object).await.unwrap().unwrap().revision,
            saved.revision
        );
        assert!(
            registry
                .get(ObjectId::new(ObjectType::Domain, blocked_id))
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            registry
                .query::<Vec<Id>>(RegistryQuery::new(ObjectType::Domain))
                .await
                .unwrap(),
            vec![saved_id]
        );
        for (name, expected) in [(original_name, vec![saved_id]), (blocked_name, vec![])] {
            assert_eq!(
                registry
                    .query::<Vec<Id>>(RegistryQuery::new(ObjectType::Domain).equal_pk(
                        Property::Name,
                        name,
                        true,
                    ))
                    .await
                    .unwrap(),
                expected
            );
        }
    }

    #[tokio::test]
    async fn registry_vault_revision_requires_the_original_value() {
        check_vault_revision(EphemeralStore::open()).await;
    }

    async fn check_vault_revision(store: crate::Store) {
        let registry = registry_with_store(store);
        let vault_key: (u32, Collection, u32, ValueClass) = (
            42,
            Collection::Principal,
            0,
            PrincipalField::ZeroAccessVault.into(),
        );
        let original_name = "revision-original.example";
        let original: Object = Domain {
            name: original_name.to_string(),
            ..Default::default()
        }
        .into();
        let updated_name = "revision-updated.example";
        let updated: Object = Domain {
            name: updated_name.to_string(),
            ..Default::default()
        }
        .into();
        let id = Id::new(7);
        let object_id = ObjectId::new(ObjectType::Domain, id);
        assert_eq!(
            registry
                .write(RegistryWrite::insert_with_id(id, &original))
                .await
                .unwrap(),
            RegistryWriteResult::Success(id)
        );
        let original = registry.get(object_id).await.unwrap().unwrap();
        let original_value = b"observed pending record";
        let vault_hash = xxhash_rust::xxh3::xxh3_64(original_value);

        for value in [
            Some(b"replacement record".as_slice()),
            None,
            Some(original_value),
        ] {
            let mut marker = BatchBuilder::new();
            marker
                .with_account_id(vault_key.0)
                .with_collection(vault_key.1)
                .with_document(vault_key.2);
            if let Some(value) = value {
                marker.set(vault_key.3.clone(), value.to_vec());
            } else {
                marker.clear(vault_key.3.clone());
            }
            registry.store().write_batch(&mut marker).await.unwrap();

            let result = registry
                .write_with_vault_revision(
                    RegistryWrite::update(id, &updated, &original),
                    &vault_key,
                    vault_hash,
                )
                .await;
            let applied = value == Some(original_value);
            let (current_name, other_name) = if applied {
                assert_eq!(result.unwrap(), RegistryWriteResult::Success(id));
                (updated_name, original_name)
            } else {
                assert!(result.unwrap_err().is_assertion_failure());
                (original_name, updated_name)
            };
            assert_eq!(
                registry.object::<Domain>(id).await.unwrap().unwrap().name,
                current_name
            );
            for (name, expected) in [(current_name, vec![id]), (other_name, vec![])] {
                assert_eq!(
                    registry
                        .query::<Vec<Id>>(RegistryQuery::new(ObjectType::Domain).equal_pk(
                            Property::Name,
                            name,
                            true,
                        ))
                        .await
                        .unwrap(),
                    expected
                );
            }
        }

        let revision_conflict = registry
            .write_with_vault_revision(
                RegistryWrite::update(id, &original, &original),
                &vault_key,
                vault_hash,
            )
            .await
            .unwrap_err();
        assert!(revision_conflict.is_assertion_failure());
        assert_eq!(
            registry.object::<Domain>(id).await.unwrap().unwrap().name,
            updated_name
        );
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn registry_vault_guards_on_sqlite() {
        let directory = RegistryTestDir::new();
        let store =
            crate::backend::sqlite::SqliteStore::open(registry::schema::structs::SqliteStore {
                path: directory.0.to_string_lossy().into_owned(),
                pool_workers: Some(1),
                pool_max_connections: Some(1),
            })
            .unwrap();
        store.create_tables().await.unwrap();
        check_vault_absence(store.clone()).await;
        check_vault_revision(store).await;
    }

    #[cfg(feature = "rocks")]
    #[tokio::test]
    async fn registry_vault_guards_on_rocksdb() {
        let directory = RegistryTestDir::new();
        let store =
            crate::backend::rocksdb::RocksDbStore::open(registry::schema::structs::RocksDbStore {
                path: directory.0.to_string_lossy().into_owned(),
                pool_workers: Some(1),
                ..Default::default()
            })
            .await
            .unwrap();
        check_vault_absence(store.clone()).await;
        check_vault_revision(store).await;
    }

    #[cfg(any(feature = "rocks", feature = "sqlite"))]
    struct RegistryTestDir(std::path::PathBuf);

    #[cfg(any(feature = "rocks", feature = "sqlite"))]
    impl RegistryTestDir {
        fn new() -> Self {
            let path = std::env::temp_dir()
                .join(format!("stalwart-registry-{:016x}", rand::random::<u64>()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    #[cfg(any(feature = "rocks", feature = "sqlite"))]
    impl Drop for RegistryTestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}
