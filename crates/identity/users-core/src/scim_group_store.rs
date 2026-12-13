//! Storage for SCIM Group resources.
//!
//! `rvoip-scim` keeps the SCIM protocol in its own crate. This module gives it
//! a durable place for Group resources: the [`ScimGroupStore`] trait and its
//! SQLite and PostgreSQL implementations on the users-core stores. Groups are
//! scoped by SCIM provider id, so several provisioning sources can share one
//! database.

use crate::{Error, Result, SqliteUserStore};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx_core::{query::query, row::Row};
use sqlx_sqlite::SqliteRow;

#[cfg(feature = "postgres")]
use crate::PostgresUserStore;
#[cfg(feature = "postgres")]
use sqlx_postgres::PgRow;

/// One member reference of a SCIM Group (`members[].value` and
/// `members[].display`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ScimGroupMember {
    /// Member resource id.
    pub value: String,
    /// Optional human-readable member name.
    #[serde(default)]
    pub display: Option<String>,
}

impl ScimGroupMember {
    pub fn new(value: impl Into<String>, display: Option<String>) -> Self {
        Self {
            value: value.into(),
            display,
        }
    }
}

/// A stored SCIM Group resource.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ScimGroupRecord {
    /// SCIM provider (provisioning source) that owns the group.
    pub provider_id: String,
    /// SCIM resource id of the group.
    pub group_id: String,
    /// SCIM `externalId`, when the provisioning client sent one.
    pub external_id: Option<String>,
    /// SCIM `displayName`.
    pub display_name: String,
    /// SCIM `schemas` as sent by the client.
    pub schemas: Vec<String>,
    /// SCIM `members`.
    pub members: Vec<ScimGroupMember>,
    /// When the group was first stored. Set by the store.
    pub created_at: DateTime<Utc>,
    /// When the group was last written. Set by the store.
    pub updated_at: DateTime<Utc>,
}

impl ScimGroupRecord {
    /// A record to pass to [`ScimGroupStore::upsert_scim_group`]. The store
    /// sets `created_at` and `updated_at`.
    pub fn new(
        provider_id: impl Into<String>,
        group_id: impl Into<String>,
        display_name: impl Into<String>,
    ) -> Self {
        let now = Utc::now();
        Self {
            provider_id: provider_id.into(),
            group_id: group_id.into(),
            external_id: None,
            display_name: display_name.into(),
            schemas: Vec::new(),
            members: Vec::new(),
            created_at: now,
            updated_at: now,
        }
    }

    pub fn with_external_id(mut self, external_id: Option<String>) -> Self {
        self.external_id = external_id;
        self
    }

    pub fn with_schemas(mut self, schemas: Vec<String>) -> Self {
        self.schemas = schemas;
        self
    }

    pub fn with_members(mut self, members: Vec<ScimGroupMember>) -> Self {
        self.members = members;
        self
    }
}

/// Storage contract for SCIM Group resources.
///
/// Every method is scoped by `provider_id`; a group id is unique only within
/// its provider.
#[async_trait]
pub trait ScimGroupStore: Send + Sync {
    /// Create or replace a group, keyed by `(provider_id, group_id)`.
    /// Replacing keeps the original `created_at`.
    async fn upsert_scim_group(&self, group: ScimGroupRecord) -> Result<ScimGroupRecord>;

    /// Look up one group.
    async fn get_scim_group(
        &self,
        provider_id: &str,
        group_id: &str,
    ) -> Result<Option<ScimGroupRecord>>;

    /// List a provider's groups ordered by group id.
    async fn list_scim_groups(&self, provider_id: &str) -> Result<Vec<ScimGroupRecord>>;

    /// Delete a group. Returns whether it existed.
    async fn delete_scim_group(&self, provider_id: &str, group_id: &str) -> Result<bool>;
}

struct EncodedGroup {
    schemas_json: String,
    members_json: String,
}

fn encode(group: &ScimGroupRecord) -> Result<EncodedGroup> {
    Ok(EncodedGroup {
        schemas_json: serde_json::to_string(&group.schemas)
            .map_err(|err| Error::Validation(err.to_string()))?,
        members_json: serde_json::to_string(&group.members)
            .map_err(|err| Error::Validation(err.to_string()))?,
    })
}

fn decode_json<T: serde::de::DeserializeOwned>(value: &str, column: &str) -> Result<T> {
    serde_json::from_str(value)
        .map_err(|_| Error::Internal(anyhow::anyhow!("stored SCIM group {column} is not valid")))
}

#[async_trait]
impl ScimGroupStore for SqliteUserStore {
    async fn upsert_scim_group(&self, group: ScimGroupRecord) -> Result<ScimGroupRecord> {
        let now = Utc::now();
        let encoded = encode(&group)?;
        query(
            "INSERT INTO scim_groups
                (provider_id, group_id, external_id, display_name, schemas_json,
                 members_json, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(provider_id, group_id) DO UPDATE SET
                external_id = excluded.external_id,
                display_name = excluded.display_name,
                schemas_json = excluded.schemas_json,
                members_json = excluded.members_json,
                updated_at = excluded.updated_at",
        )
        .bind(&group.provider_id)
        .bind(&group.group_id)
        .bind(&group.external_id)
        .bind(&group.display_name)
        .bind(&encoded.schemas_json)
        .bind(&encoded.members_json)
        .bind(now)
        .bind(now)
        .execute(self.pool())
        .await?;

        self.get_scim_group(&group.provider_id, &group.group_id)
            .await?
            .ok_or_else(|| Error::Internal(anyhow::anyhow!("SCIM group upsert failed")))
    }

    async fn get_scim_group(
        &self,
        provider_id: &str,
        group_id: &str,
    ) -> Result<Option<ScimGroupRecord>> {
        query(
            "SELECT provider_id, group_id, external_id, display_name, schemas_json,
                    members_json, created_at, updated_at
             FROM scim_groups
             WHERE provider_id = ? AND group_id = ?",
        )
        .bind(provider_id)
        .bind(group_id)
        .fetch_optional(self.pool())
        .await?
        .map(sqlite_group_from_row)
        .transpose()
    }

    async fn list_scim_groups(&self, provider_id: &str) -> Result<Vec<ScimGroupRecord>> {
        query(
            "SELECT provider_id, group_id, external_id, display_name, schemas_json,
                    members_json, created_at, updated_at
             FROM scim_groups
             WHERE provider_id = ?
             ORDER BY group_id",
        )
        .bind(provider_id)
        .fetch_all(self.pool())
        .await?
        .into_iter()
        .map(sqlite_group_from_row)
        .collect()
    }

    async fn delete_scim_group(&self, provider_id: &str, group_id: &str) -> Result<bool> {
        let result = query("DELETE FROM scim_groups WHERE provider_id = ? AND group_id = ?")
            .bind(provider_id)
            .bind(group_id)
            .execute(self.pool())
            .await?;
        Ok(result.rows_affected() > 0)
    }
}

fn sqlite_group_from_row(row: SqliteRow) -> Result<ScimGroupRecord> {
    let schemas_json: String = row.get("schemas_json");
    let members_json: String = row.get("members_json");
    Ok(ScimGroupRecord {
        provider_id: row.get("provider_id"),
        group_id: row.get("group_id"),
        external_id: row.get("external_id"),
        display_name: row.get("display_name"),
        schemas: decode_json(&schemas_json, "schemas")?,
        members: decode_json(&members_json, "members")?,
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    })
}

#[cfg(feature = "postgres")]
#[async_trait]
impl ScimGroupStore for PostgresUserStore {
    async fn upsert_scim_group(&self, group: ScimGroupRecord) -> Result<ScimGroupRecord> {
        let now = Utc::now();
        let encoded = encode(&group)?;
        query(
            "INSERT INTO scim_groups
                (provider_id, group_id, external_id, display_name, schemas_json,
                 members_json, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
             ON CONFLICT (provider_id, group_id) DO UPDATE SET
                external_id = EXCLUDED.external_id,
                display_name = EXCLUDED.display_name,
                schemas_json = EXCLUDED.schemas_json,
                members_json = EXCLUDED.members_json,
                updated_at = EXCLUDED.updated_at",
        )
        .bind(&group.provider_id)
        .bind(&group.group_id)
        .bind(&group.external_id)
        .bind(&group.display_name)
        .bind(&encoded.schemas_json)
        .bind(&encoded.members_json)
        .bind(now)
        .bind(now)
        .execute(self.pool())
        .await?;

        self.get_scim_group(&group.provider_id, &group.group_id)
            .await?
            .ok_or_else(|| Error::Internal(anyhow::anyhow!("SCIM group upsert failed")))
    }

    async fn get_scim_group(
        &self,
        provider_id: &str,
        group_id: &str,
    ) -> Result<Option<ScimGroupRecord>> {
        query(
            "SELECT provider_id, group_id, external_id, display_name, schemas_json,
                    members_json, created_at, updated_at
             FROM scim_groups
             WHERE provider_id = $1 AND group_id = $2",
        )
        .bind(provider_id)
        .bind(group_id)
        .fetch_optional(self.pool())
        .await?
        .map(postgres_group_from_row)
        .transpose()
    }

    async fn list_scim_groups(&self, provider_id: &str) -> Result<Vec<ScimGroupRecord>> {
        query(
            "SELECT provider_id, group_id, external_id, display_name, schemas_json,
                    members_json, created_at, updated_at
             FROM scim_groups
             WHERE provider_id = $1
             ORDER BY group_id",
        )
        .bind(provider_id)
        .fetch_all(self.pool())
        .await?
        .into_iter()
        .map(postgres_group_from_row)
        .collect()
    }

    async fn delete_scim_group(&self, provider_id: &str, group_id: &str) -> Result<bool> {
        let result = query("DELETE FROM scim_groups WHERE provider_id = $1 AND group_id = $2")
            .bind(provider_id)
            .bind(group_id)
            .execute(self.pool())
            .await?;
        Ok(result.rows_affected() > 0)
    }
}

#[cfg(feature = "postgres")]
fn postgres_group_from_row(row: PgRow) -> Result<ScimGroupRecord> {
    let schemas_json: String = row.get("schemas_json");
    let members_json: String = row.get("members_json");
    Ok(ScimGroupRecord {
        provider_id: row.get("provider_id"),
        group_id: row.get("group_id"),
        external_id: row.get("external_id"),
        display_name: row.get("display_name"),
        schemas: decode_json(&schemas_json, "schemas")?,
        members: decode_json(&members_json, "members")?,
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    })
}
