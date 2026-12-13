//! User storage interface

use crate::{CreateUserRequest, Error, Result, UpdateUserRequest, User, UserFilter};
use async_trait::async_trait;
use chrono::Utc;
use sqlx_core::{query::query, raw_sql::raw_sql, row::Row, sql_str::AssertSqlSafe};
use sqlx_sqlite::{SqlitePool, SqliteRow};

#[cfg(feature = "postgres")]
mod postgres;

#[cfg(feature = "postgres")]
pub use postgres::PostgresUserStore;

const MIGRATIONS: &[(&str, &str)] = &[
    (
        "001_initial_schema",
        include_str!("../../migrations/001_initial_schema.sql"),
    ),
    (
        "002_auth_security_tables",
        include_str!("../../migrations/002_auth_security_tables.sql"),
    ),
    (
        "003_api_key_active_state",
        include_str!("../../migrations/003_api_key_active_state.sql"),
    ),
    (
        "004_enterprise_identity_tables",
        include_str!("../../migrations/004_enterprise_identity_tables.sql"),
    ),
    (
        "005_scim_groups",
        include_str!("../../migrations/005_scim_groups.sql"),
    ),
];

/// User storage trait
#[async_trait]
pub trait UserStore: Send + Sync {
    async fn create_user(&self, request: CreateUserRequest) -> Result<User>;
    async fn get_user(&self, id: &str) -> Result<Option<User>>;
    async fn get_user_by_username(&self, username: &str) -> Result<Option<User>>;
    async fn update_user(&self, id: &str, updates: UpdateUserRequest) -> Result<User>;
    async fn delete_user(&self, id: &str) -> Result<()>;
    async fn list_users(&self, filter: UserFilter) -> Result<Vec<User>>;
}

/// SQLite-based user store
#[derive(Clone)]
pub struct SqliteUserStore {
    pool: SqlitePool,
}

impl SqliteUserStore {
    pub async fn new(database_url: &str) -> Result<Self> {
        // Create the database pool
        let pool = SqlitePool::connect(database_url)
            .await
            .map_err(|e| Error::Database(e))?;

        run_migrations(&pool).await?;

        Ok(Self { pool })
    }

    /// Get the underlying pool
    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    /// Build a store wrapper from an existing migrated SQLite pool.
    pub fn from_pool(pool: SqlitePool) -> Self {
        Self { pool }
    }
}

async fn run_migrations(pool: &SqlitePool) -> Result<()> {
    raw_sql(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            id TEXT PRIMARY KEY,
            applied_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP
        );",
    )
    .execute(pool)
    .await?;

    for &(id, sql) in MIGRATIONS {
        let applied = query("SELECT 1 FROM schema_migrations WHERE id = ?")
            .bind(id)
            .fetch_optional(pool)
            .await?
            .is_some();
        if applied {
            continue;
        }

        raw_sql(sql).execute(pool).await?;
        query("INSERT OR IGNORE INTO schema_migrations (id) VALUES (?)")
            .bind(id)
            .execute(pool)
            .await?;
    }

    Ok(())
}

// Implement UserStore trait
#[async_trait]
impl UserStore for SqliteUserStore {
    async fn create_user(&self, request: CreateUserRequest) -> Result<User> {
        // Check if username already exists
        let existing = self.get_user_by_username(&request.username).await?;
        if existing.is_some() {
            return Err(Error::UserAlreadyExists(request.username));
        }

        let user = User {
            id: User::new_id(),
            username: request.username,
            email: request.email,
            display_name: request.display_name,
            password_hash: request.password, // Note: This should be hashed by AuthenticationService
            roles: request.roles,
            active: true,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            last_login: None,
        };

        let roles_json = serde_json::to_string(&user.roles).unwrap();

        query(
            "INSERT INTO users (id, username, email, display_name, password_hash, roles, active, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)"
        )
        .bind(&user.id)
        .bind(&user.username)
        .bind(&user.email)
        .bind(&user.display_name)
        .bind(&user.password_hash)
        .bind(&roles_json)
        .bind(user.active)
        .bind(&user.created_at)
        .bind(&user.updated_at)
        .execute(&self.pool)
        .await?;

        Ok(user)
    }

    async fn get_user(&self, id: &str) -> Result<Option<User>> {
        let row = query(
            "SELECT id, username, email, display_name, password_hash, roles, active, created_at, updated_at, last_login
             FROM users WHERE id = ?"
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.map(|row| self.row_to_user(row)))
    }

    async fn get_user_by_username(&self, username: &str) -> Result<Option<User>> {
        let row = query(
            "SELECT id, username, email, display_name, password_hash, roles, active, created_at, updated_at, last_login
             FROM users WHERE username = ?"
        )
        .bind(username)
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.map(|row| self.row_to_user(row)))
    }

    async fn update_user(&self, id: &str, updates: UpdateUserRequest) -> Result<User> {
        let mut user = self
            .get_user(id)
            .await?
            .ok_or_else(|| Error::UserNotFound(id.to_string()))?;

        // Apply updates
        if let Some(email) = updates.email {
            user.email = Some(email);
        }
        if let Some(display_name) = updates.display_name {
            user.display_name = Some(display_name);
        }
        if let Some(roles) = updates.roles {
            user.roles = roles;
        }
        if let Some(active) = updates.active {
            user.active = active;
        }

        user.updated_at = Utc::now();
        let roles_json = serde_json::to_string(&user.roles).unwrap();

        query(
            "UPDATE users SET email = ?, display_name = ?, roles = ?, active = ?, updated_at = ?
             WHERE id = ?",
        )
        .bind(&user.email)
        .bind(&user.display_name)
        .bind(&roles_json)
        .bind(user.active)
        .bind(&user.updated_at)
        .bind(id)
        .execute(&self.pool)
        .await?;

        Ok(user)
    }

    async fn delete_user(&self, id: &str) -> Result<()> {
        let result = query("DELETE FROM users WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;

        if result.rows_affected() == 0 {
            return Err(Error::UserNotFound(id.to_string()));
        }

        Ok(())
    }

    async fn list_users(&self, filter: UserFilter) -> Result<Vec<User>> {
        // Base query with proper parameterization
        let mut query_str = String::from(
            "SELECT id, username, email, display_name, password_hash, roles, active, created_at, updated_at, last_login
             FROM users WHERE 1=1"
        );
        let mut params: Vec<String> = Vec::new();

        // Build conditions safely
        if let Some(active) = filter.active {
            query_str.push_str(" AND active = ?");
            params.push(if active { "1" } else { "0" }.to_string());
        }

        if let Some(role) = filter.role {
            // Sanitize role input - remove quotes and percent signs
            let safe_role = role.replace('"', "").replace('%', "").replace('\'', "");
            query_str.push_str(" AND roles LIKE ?");
            params.push(format!("%\"{}%", safe_role));
        }

        if let Some(search) = filter.search {
            // Validate search length
            if search.len() > 100 {
                return Err(Error::Validation("Search term too long".to_string()));
            }

            // Escape special LIKE characters for SQL
            let safe_search = search
                .replace('\\', "\\\\") // Escape backslash first
                .replace('%', "\\%") // Escape percent
                .replace('_', "\\_") // Escape underscore
                .replace('\'', "''"); // Escape single quote

            query_str.push_str(" AND (username LIKE ? ESCAPE '\\' OR email LIKE ? ESCAPE '\\' OR display_name LIKE ? ESCAPE '\\')");
            let search_pattern = format!("%{}%", safe_search);
            params.push(search_pattern.clone());
            params.push(search_pattern.clone());
            params.push(search_pattern);
        }

        query_str.push_str(" ORDER BY created_at DESC");

        if let Some(limit) = filter.limit {
            // Validate limit
            if limit > 1000 {
                return Err(Error::Validation("Limit too large".to_string()));
            }
            query_str.push_str(" LIMIT ?");
            params.push(limit.to_string());
        }

        if let Some(offset) = filter.offset {
            // Validate offset
            if offset > 100000 {
                return Err(Error::Validation("Offset too large".to_string()));
            }
            query_str.push_str(" OFFSET ?");
            params.push(offset.to_string());
        }

        // Execute with proper parameter binding
        // Only fixed SQL fragments and numbered placeholders are appended to
        // `query_str`; every filter value is bound below.
        let mut query = query(AssertSqlSafe(query_str));
        for param in params {
            query = query.bind(param);
        }

        let rows = query.fetch_all(&self.pool).await?;
        Ok(rows.into_iter().map(|row| self.row_to_user(row)).collect())
    }
}

impl SqliteUserStore {
    fn row_to_user(&self, row: SqliteRow) -> User {
        User {
            id: row.get("id"),
            username: row.get("username"),
            email: row.get("email"),
            display_name: row.get("display_name"),
            password_hash: row.get("password_hash"),
            roles: serde_json::from_str(row.get("roles")).unwrap_or_default(),
            active: row.get("active"),
            created_at: row.get("created_at"),
            updated_at: row.get("updated_at"),
            last_login: row.get("last_login"),
        }
    }
}

// Also implement ApiKeyStore trait
#[async_trait]
impl crate::ApiKeyStore for SqliteUserStore {
    async fn create_api_key(
        &self,
        request: crate::api_keys::CreateApiKeyRequest,
    ) -> Result<(crate::ApiKey, String)> {
        use rand::RngExt;
        use sha2::{Digest, Sha256};

        // Validate the request first
        request.validate()?;

        // Generate the actual API key
        let raw_key = format!(
            "rvoip_ak_live_{}",
            rand::rng()
                .sample_iter(&rand::distr::Alphanumeric)
                .take(32)
                .map(char::from)
                .collect::<String>()
        );

        // Hash the key for storage
        let mut hasher = Sha256::new();
        hasher.update(raw_key.as_bytes());
        let key_hash = hex::encode(hasher.finalize());

        let api_key = crate::ApiKey {
            id: crate::User::new_id(),
            user_id: request.user_id,
            name: request.name,
            key_hash: key_hash.clone(),
            permissions: request.permissions,
            active: true,
            expires_at: request.expires_at,
            last_used: None,
            created_at: Utc::now(),
        };

        let permissions_json = serde_json::to_string(&api_key.permissions).unwrap();

        query(
            "INSERT INTO api_keys (id, user_id, name, key_hash, permissions, active, expires_at, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)"
        )
        .bind(&api_key.id)
        .bind(&api_key.user_id)
        .bind(&api_key.name)
        .bind(&api_key.key_hash)
        .bind(&permissions_json)
        .bind(api_key.active)
        .bind(&api_key.expires_at)
        .bind(&api_key.created_at)
        .execute(&self.pool)
        .await?;

        Ok((api_key, raw_key))
    }

    async fn validate_api_key(&self, key: &str) -> Result<Option<crate::ApiKey>> {
        use sha2::{Digest, Sha256};

        // Hash the provided key
        let mut hasher = Sha256::new();
        hasher.update(key.as_bytes());
        let key_hash = hex::encode(hasher.finalize());

        let row = query(
            "SELECT id, user_id, name, key_hash, permissions, active, expires_at, last_used, created_at
             FROM api_keys WHERE key_hash = ?",
        )
        .bind(&key_hash)
        .fetch_optional(&self.pool)
        .await?;

        if let Some(row) = row {
            let mut api_key = crate::ApiKey {
                id: row.get("id"),
                user_id: row.get("user_id"),
                name: row.get("name"),
                key_hash: row.get("key_hash"),
                permissions: serde_json::from_str(row.get("permissions")).unwrap_or_default(),
                active: row.get("active"),
                expires_at: row.get("expires_at"),
                last_used: row.get("last_used"),
                created_at: row.get("created_at"),
            };

            if !api_key.active {
                return Ok(None);
            }

            // Check if expired
            if let Some(expires_at) = api_key.expires_at {
                if expires_at < Utc::now() {
                    return Err(Error::ApiKeyExpired);
                }
            }

            // Update last_used
            let now = Utc::now();
            query("UPDATE api_keys SET last_used = ? WHERE id = ?")
                .bind(&now)
                .bind(&api_key.id)
                .execute(&self.pool)
                .await?;

            // Update the returned object to reflect the change
            api_key.last_used = Some(now);

            Ok(Some(api_key))
        } else {
            Ok(None)
        }
    }

    async fn set_api_key_active(&self, id: &str, active: bool) -> Result<()> {
        let result = query("UPDATE api_keys SET active = ? WHERE id = ?")
            .bind(active)
            .bind(id)
            .execute(&self.pool)
            .await?;

        if result.rows_affected() == 0 {
            return Err(Error::ApiKeyNotFound);
        }

        Ok(())
    }

    async fn revoke_api_key(&self, id: &str) -> Result<()> {
        let result = query("DELETE FROM api_keys WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;

        if result.rows_affected() == 0 {
            return Err(Error::ApiKeyNotFound);
        }

        Ok(())
    }

    async fn list_api_keys(&self, user_id: &str) -> Result<Vec<crate::ApiKey>> {
        let rows = query(
            "SELECT id, user_id, name, key_hash, permissions, active, expires_at, last_used, created_at
             FROM api_keys WHERE user_id = ? ORDER BY created_at DESC",
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?;

        Ok(rows
            .into_iter()
            .map(|row| crate::ApiKey {
                id: row.get("id"),
                user_id: row.get("user_id"),
                name: row.get("name"),
                key_hash: row.get("key_hash"),
                permissions: serde_json::from_str(row.get("permissions")).unwrap_or_default(),
                active: row.get("active"),
                expires_at: row.get("expires_at"),
                last_used: row.get("last_used"),
                created_at: row.get("created_at"),
            })
            .collect())
    }
}
