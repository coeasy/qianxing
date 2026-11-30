//! PostgreSQL 生产存储后端。
//!
//! 该模块把文件/SQLite 后端已经验收的幂等、租约、fencing、审计链和快照校验
//! 语义搬到 PostgreSQL 事务中。所有 u64 身份和时间均以十进制 TEXT 保存，避免
//! 把交易系统的无符号 64 位域静默截断为 PostgreSQL BIGINT。
//!
//! PostgresStorage::connect 保留单连接兼容入口；生产部署可使用
//! connect_with_pool_size 建立固定大小的同步连接池。每个连接仍按事务边界
//! 串行化，连接池只解决并发连接复用，不等同于读写分离或跨节点 HA。

use super::consumer_cursor::validate_consumer_cursor_advance_with_message;
use super::{
    audit_entry_hash, audit_sync_prefix_len, validate_audit_chain, AuditEntry, ConsumerCheckpoint,
    ConsumerProjection, ConsumerStateStore, ControlCommandLease, ControlCommandQueueBackend,
    DeadLetterRecord, EventLogStore, JobLease, JobQueueBackend, OutboxEvent, OutboxLease,
    OutboxStore, QueuedControlCommand, QueuedJob, StorageError, TransactionalConsumerStateStore,
};
use super::{validate_event_log, validate_event_log_name};
use postgres::{Error as PgError, Row};
use qx_control::{AuditRecord, ControlCommand, ControlPlane};
use qx_core::{Event, EventLog, QxResult};
use qx_protocol::{AccountSnapshot, ProtocolError, SnapshotStore};
use qx_scheduler::{JobRun, JobSpec};
use serde::de::DeserializeOwned;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

const QUEUE_LOCK_KEY: i64 = 7_381_922_401_127;
const AUDIT_LOCK_KEY: i64 = 7_381_922_401_129;
const EVENT_LOG_LOCK_KEY: i64 = 7_381_922_401_131;
const OUTBOX_LOCK_KEY: i64 = 7_381_922_401_137;
const CONSUMER_LOCK_KEY: i64 = 7_381_922_401_139;
const JSON_STATE_LOCK_KEY: i64 = 7_381_922_401_149;
const DEPLOYMENT_BLOB_LOCK_KEY: i64 = 7_381_922_401_151;
const MAX_DEPLOYMENT_BLOB_BYTES: usize = 256 * 1024 * 1024;
const MAX_DEPLOYMENT_BLOB_BATCH_BYTES: usize = 320 * 1024 * 1024;
const MAX_DEPLOYMENT_BLOB_BATCH_ITEMS: usize = 2_049;

mod connection;
use connection::{BoundedClient as Client, BoundedTransaction as Transaction, QueryClient};

/// 建池时每个连接从 DNS/Socket 到 TLS 和 PostgreSQL 认证完成的总时限。
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

fn pg_error(error: PgError) -> StorageError {
    StorageError::Io(format!("PostgreSQL: {error}"))
}

fn pg_protocol_error(error: PgError) -> ProtocolError {
    ProtocolError::Io(format!("PostgreSQL: {error}"))
}

fn lock_error() -> StorageError {
    StorageError::Io("PostgreSQL 客户端锁已中毒".into())
}

fn protocol_lock_error() -> ProtocolError {
    ProtocolError::Io("PostgreSQL 客户端锁已中毒".into())
}

fn u64_text(value: u64) -> String {
    value.to_string()
}

fn parse_u64(value: &str, field: &str) -> Result<u64, StorageError> {
    value
        .parse::<u64>()
        .map_err(|error| StorageError::Conflict(format!("PostgreSQL {field} 非法: {error}")))
}

/// 读回侧的 u32 范围检查。`attempts` 以 TEXT 落盘（`u64_text`），原先读回是
/// `parse_u64(...) as u32`——u64→u32 是真截断，手工改库写成超过 `u32::MAX` 会回绕成
/// 一个小值，被误判成「仍在正常重试」。写侧本身上界 8，正常链路碰不到。
/// 注意 `schema_version` 那一格不是同一个问题：它以 `INTEGER`（i32）落盘，
/// `i32 as u32` 是 32 位↔32 位按位重解释，`((x as i32) as u32) == x` 恒成立，无损。
fn parse_u32(value: &str, field: &str) -> Result<u32, StorageError> {
    let raw = value
        .parse::<u64>()
        .map_err(|error| StorageError::Conflict(format!("PostgreSQL {field} 非法: {error}")))?;
    u32::try_from(raw)
        .map_err(|error| StorageError::Conflict(format!("PostgreSQL {field} 越界: {error}")))
}

fn marker_path(table: &str, key: u64) -> PathBuf {
    PathBuf::from(format!("postgres://qx/{table}/{key}"))
}

fn marker_name(table: &str, name: &str) -> PathBuf {
    PathBuf::from(format!("postgres://qx/{table}/{name}"))
}

/// PostgreSQL 连接和迁移边界。
pub struct PostgresStorage {
    clients: Arc<Vec<Mutex<Client>>>,
    next_client: Arc<AtomicUsize>,
}

impl Clone for PostgresStorage {
    fn clone(&self) -> Self {
        Self {
            clients: Arc::clone(&self.clients),
            next_client: Arc::clone(&self.next_client),
        }
    }
}

impl std::fmt::Debug for PostgresStorage {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PostgresStorage")
            .finish_non_exhaustive()
    }
}

impl PostgresStorage {
    /// 使用 PostgreSQL DSN 连接并执行幂等迁移。
    ///
    /// 连接使用系统 native-tls；生产 DSN 应显式设置 `sslmode=require` 或更严格
    /// 模式。DSN 不应写入日志；此入口本身不读取交易密钥，也不把连接字符串暴露
    /// 给 `Debug`。
    pub fn connect(dsn: &str) -> Result<Self, StorageError> {
        Self::connect_with_pool_size(dsn, 1)
    }

    pub fn connect_with_pool_size(dsn: &str, pool_size: usize) -> Result<Self, StorageError> {
        if dsn.trim().is_empty() {
            return Err(StorageError::Conflict("PostgreSQL DSN 不能为空".into()));
        }
        if pool_size == 0 || pool_size > 128 {
            return Err(StorageError::Conflict(
                "PostgreSQL pool_size 必须在 1..=128 内".into(),
            ));
        }
        let mut clients = Vec::with_capacity(pool_size);
        for index in 0..pool_size {
            let mut client = Client::connect(dsn, CONNECT_TIMEOUT)?;
            if index == 0 {
                migrate_client(&mut client)?;
            }
            configure_client(&mut client)?;
            clients.push(Mutex::new(client));
        }
        Ok(Self {
            clients: Arc::new(clients),
            next_client: Arc::new(AtomicUsize::new(0)),
        })
    }

    fn lock_client(&self) -> Result<MutexGuard<'_, Client>, StorageError> {
        let index = self.next_client.fetch_add(1, Ordering::Relaxed) % self.clients.len();
        self.clients[index].lock().map_err(|_| lock_error())
    }

    fn lock_client_protocol(&self) -> Result<MutexGuard<'_, Client>, ProtocolError> {
        let index = self.next_client.fetch_add(1, Ordering::Relaxed) % self.clients.len();
        self.clients[index]
            .lock()
            .map_err(|_| protocol_lock_error())
    }
}

#[path = "postgres/schema_adoption.rs"]
mod schema_adoption;
pub use schema_adoption::adopt_legacy_postgres_schema;

#[cfg(test)]
#[path = "postgres/json_state_tests.rs"]
mod json_state_tests;

fn configure_client(client: &mut Client) -> Result<(), StorageError> {
    client
        .batch_execute(
            "SET application_name = 'qianxing';
             SET statement_timeout = '30s';
             SET lock_timeout = '5s';
             SET idle_in_transaction_session_timeout = '60s';",
        )
        .map_err(pg_error)
}

fn migrate_client(client: &mut Client) -> Result<(), StorageError> {
    let mut transaction = client.transaction().map_err(pg_error)?;
    let has_existing_schema_tables = transaction
        .query_one(
            "SELECT EXISTS (
                 SELECT 1
                 FROM pg_class c
                 JOIN pg_namespace n ON n.oid = c.relnamespace
                 WHERE n.nspname = current_schema()
                   AND c.relkind IN ('r', 'p')
                   AND c.relname <> 'qx_schema_migrations'
             )",
            &[],
        )
        .map_err(pg_error)?
        .get::<_, bool>(0);
    transaction
        .batch_execute(super::schema_migrations::CREATE_SCHEMA_MIGRATIONS_SQL)
        .map_err(pg_error)?;
    let mut versions = transaction
        .query(
            "SELECT version FROM qx_schema_migrations ORDER BY version",
            &[],
        )
        .map_err(pg_error)?
        .into_iter()
        .map(|row| row.get::<_, String>(0))
        .collect::<Vec<_>>();
    let pending =
        super::schema_migrations::pending_schema_versions(&versions, has_existing_schema_tables)?;
    for version in pending {
        match version {
            "1" => transaction
                .batch_execute(super::schema_migrations::POSTGRES_V1_SCHEMA)
                .map_err(pg_error)?,
            "2" => transaction
                .batch_execute(super::schema_migrations::POSTGRES_V2_SCHEMA)
                .map_err(pg_error)?,
            "3" => transaction
                .batch_execute(super::schema_migrations::POSTGRES_V3_SCHEMA)
                .map_err(pg_error)?,
            "4" => transaction
                .batch_execute(super::schema_migrations::POSTGRES_V4_SCHEMA)
                .map_err(pg_error)?,
            "5" => transaction
                .batch_execute(super::schema_migrations::POSTGRES_V5_SCHEMA)
                .map_err(pg_error)?,
            _ => unreachable!("migration plan only contains known schema versions"),
        }
        transaction
            .execute(
                "INSERT INTO qx_schema_migrations(version, applied_ts) VALUES ($1, '0')",
                &[&version],
            )
            .map_err(pg_error)?;
        versions.push(version.into());
    }
    super::schema_migrations::validate_schema_versions(&versions)?;
    transaction.commit().map_err(pg_error)
}

fn lock_transaction<'a>(transaction: &mut Transaction<'a>, key: i64) -> Result<(), StorageError> {
    transaction
        .query_one("SELECT pg_advisory_xact_lock($1)", &[&key])
        .map(|_| ())
        .map_err(pg_error)
}

/// Transactional JSON documents for runtime state that must share PostgreSQL durability.
///
/// Keys are logical relative names, not filesystem paths. A transaction lock serializes
/// updates across processes, including first-write races before a row exists.
#[derive(Clone, Debug)]
pub struct PostgresJsonStateStore {
    storage: PostgresStorage,
}

impl PostgresJsonStateStore {
    pub fn connect(dsn: &str) -> Result<Self, StorageError> {
        Ok(Self {
            storage: PostgresStorage::connect(dsn)?,
        })
    }

    pub fn load_json_at<T: DeserializeOwned>(
        &self,
        state_key: &str,
    ) -> Result<Option<T>, StorageError> {
        validate_json_state_key(state_key)?;
        let mut client = self.storage.lock_client()?;
        let content = client
            .query_opt(
                "SELECT content FROM qx_json_state WHERE state_key = $1",
                &[&state_key],
            )
            .map_err(pg_error)?
            .map(|row| row.get::<_, String>(0));
        content
            .map(|content| {
                serde_json::from_str(&content).map_err(|error| {
                    StorageError::Conflict(format!(
                        "PostgreSQL JSON state {state_key:?} is invalid: {error}"
                    ))
                })
            })
            .transpose()
    }

    pub fn transact_json_at<T, R, E, F>(
        &self,
        state_key: &str,
        initial: T,
        update: F,
    ) -> Result<(T, Result<R, E>), StorageError>
    where
        T: Serialize + DeserializeOwned,
        F: FnOnce(&mut T) -> Result<R, E>,
    {
        validate_json_state_key(state_key)?;
        let mut client = self.storage.lock_client()?;
        let mut transaction = client.transaction().map_err(pg_error)?;
        lock_transaction(&mut transaction, JSON_STATE_LOCK_KEY)?;
        let content = transaction
            .query_opt(
                "SELECT content FROM qx_json_state WHERE state_key = $1 FOR UPDATE",
                &[&state_key],
            )
            .map_err(pg_error)?
            .map(|row| row.get::<_, String>(0));
        let mut state = match content {
            Some(content) => serde_json::from_str(&content).map_err(|error| {
                StorageError::Conflict(format!(
                    "PostgreSQL JSON state {state_key:?} is invalid: {error}"
                ))
            })?,
            None => initial,
        };
        let outcome = update(&mut state);
        if outcome.is_ok() {
            let serialized = serde_json::to_string(&state).map_err(|error| {
                StorageError::Io(format!(
                    "cannot serialize PostgreSQL JSON state {state_key:?}: {error}"
                ))
            })?;
            transaction
                .execute(
                    "INSERT INTO qx_json_state(state_key, content) VALUES ($1, $2)
                     ON CONFLICT(state_key) DO UPDATE SET content = EXCLUDED.content",
                    &[&state_key, &serialized],
                )
                .map_err(pg_error)?;
            transaction.commit().map_err(pg_error)?;
        } else {
            transaction.rollback().map_err(pg_error)?;
        }
        Ok((state, outcome))
    }
}

/// Content-addressed immutable deployment artifact blobs stored in PostgreSQL `BYTEA`.
#[derive(Clone, Debug)]
pub struct PostgresBlobStore {
    storage: PostgresStorage,
}

impl PostgresBlobStore {
    pub fn connect(dsn: &str) -> Result<Self, StorageError> {
        Ok(Self {
            storage: PostgresStorage::connect(dsn)?,
        })
    }

    pub fn load_blob_at(&self, sha256: &str) -> Result<Option<Vec<u8>>, StorageError> {
        validate_blob_sha256(sha256)?;
        let mut client = self.storage.lock_client()?;
        let content = client
            .query_opt(
                "SELECT content FROM qx_deployment_blobs WHERE sha256 = $1",
                &[&sha256],
            )
            .map_err(pg_error)?
            .map(|row| row.get::<_, Vec<u8>>(0));
        if content
            .as_ref()
            .is_some_and(|bytes| bytes.is_empty() || bytes.len() > MAX_DEPLOYMENT_BLOB_BYTES)
        {
            return Err(StorageError::Conflict(format!(
                "PostgreSQL deployment blob {sha256} has invalid size"
            )));
        }
        if content
            .as_ref()
            .is_some_and(|bytes| deployment_blob_sha256(bytes) != sha256)
        {
            return Err(StorageError::Conflict(format!(
                "PostgreSQL deployment blob {sha256} failed digest verification"
            )));
        }
        Ok(content)
    }

    /// Insert a bounded batch under one transaction; repeated identical blobs are idempotent.
    pub fn put_blobs_at(&self, blobs: &[(String, Vec<u8>)]) -> Result<(), StorageError> {
        if blobs.len() > MAX_DEPLOYMENT_BLOB_BATCH_ITEMS {
            return Err(StorageError::Conflict(format!(
                "deployment blob batch exceeds {MAX_DEPLOYMENT_BLOB_BATCH_ITEMS} items"
            )));
        }
        let mut batch_bytes = 0usize;
        for (sha256, content) in blobs {
            validate_blob_sha256(sha256)?;
            if content.is_empty() || content.len() > MAX_DEPLOYMENT_BLOB_BYTES {
                return Err(StorageError::Conflict(format!(
                    "deployment blob size must be in 1..={MAX_DEPLOYMENT_BLOB_BYTES} bytes"
                )));
            }
            if deployment_blob_sha256(content) != *sha256 {
                return Err(StorageError::Conflict(
                    "deployment blob content does not match its SHA-256 key".into(),
                ));
            }
            batch_bytes = batch_bytes.checked_add(content.len()).ok_or_else(|| {
                StorageError::Conflict("deployment blob batch size overflow".into())
            })?;
            if batch_bytes > MAX_DEPLOYMENT_BLOB_BATCH_BYTES {
                return Err(StorageError::Conflict(format!(
                    "deployment blob batch exceeds {MAX_DEPLOYMENT_BLOB_BATCH_BYTES} bytes"
                )));
            }
        }
        if blobs.is_empty() {
            return Ok(());
        }
        let mut client = self.storage.lock_client()?;
        let mut transaction = client.transaction().map_err(pg_error)?;
        lock_transaction(&mut transaction, DEPLOYMENT_BLOB_LOCK_KEY)?;
        for (sha256, content) in blobs {
            let existing = transaction
                .query_opt(
                    "SELECT content FROM qx_deployment_blobs WHERE sha256 = $1 FOR UPDATE",
                    &[sha256],
                )
                .map_err(pg_error)?
                .map(|row| row.get::<_, Vec<u8>>(0));
            match existing {
                Some(existing) if existing == *content => {}
                Some(_) => {
                    transaction.rollback().map_err(pg_error)?;
                    return Err(StorageError::Conflict(format!(
                        "deployment blob digest {sha256} already exists with different content"
                    )));
                }
                None => {
                    transaction
                        .execute(
                            "INSERT INTO qx_deployment_blobs(sha256, content) VALUES ($1, $2)",
                            &[sha256, content],
                        )
                        .map_err(pg_error)?;
                }
            }
        }
        transaction.commit().map_err(pg_error)
    }
}

fn validate_blob_sha256(sha256: &str) -> Result<(), StorageError> {
    if sha256.len() != 64
        || !sha256
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(StorageError::InvalidName(
            "deployment blob key must be a 64-digit SHA-256".into(),
        ));
    }
    Ok(())
}

fn deployment_blob_sha256(content: &[u8]) -> String {
    format!("{:x}", Sha256::digest(content))
}

fn validate_json_state_key(state_key: &str) -> Result<(), StorageError> {
    if state_key.trim().is_empty()
        || state_key.len() > 512
        || state_key.bytes().any(|byte| byte.is_ascii_control())
    {
        return Err(StorageError::InvalidName(
            "PostgreSQL JSON state key must contain 1..=512 non-control bytes".into(),
        ));
    }
    Ok(())
}

// ----------------------------- Consumer state ---------------------------

#[derive(Clone, Debug)]
pub struct PostgresConsumerStateStore {
    storage: PostgresStorage,
}

impl PostgresConsumerStateStore {
    pub fn connect(dsn: &str) -> Result<Self, StorageError> {
        Ok(Self {
            storage: PostgresStorage::connect(dsn)?,
        })
    }

    pub fn connect_with_pool_size(dsn: &str, pool_size: usize) -> Result<Self, StorageError> {
        Ok(Self {
            storage: PostgresStorage::connect_with_pool_size(dsn, pool_size)?,
        })
    }
}

impl ConsumerStateStore for PostgresConsumerStateStore {
    fn load_checkpoint(
        &self,
        group_id: &str,
        topic: &str,
        partition_key: &str,
    ) -> Result<Option<ConsumerCheckpoint>, StorageError> {
        self.validate_load_checkpoint_request(group_id, topic, partition_key)?;
        let mut client = self.storage.lock_client()?;
        client
            .query_opt(
                "SELECT \"offset\", event_id, updated_ts FROM qx_consumer_checkpoints
                 WHERE group_id = $1 AND topic = $2 AND partition_key = $3",
                &[&group_id, &topic, &partition_key],
            )
            .map_err(pg_error)?
            .map(|row| {
                Ok(ConsumerCheckpoint {
                    group_id: group_id.into(),
                    topic: topic.into(),
                    partition_key: partition_key.into(),
                    offset: parse_u64(row.get::<_, String>(0).as_str(), "consumer.offset")?,
                    event_id: row.get(1),
                    updated_ts: parse_u64(row.get::<_, String>(2).as_str(), "consumer.updated_ts")?,
                })
            })
            .transpose()
    }

    fn is_processed(&self, group_id: &str, event_id: &str) -> Result<bool, StorageError> {
        self.validate_is_processed_request(group_id, event_id)?;
        let mut client = self.storage.lock_client()?;
        client
            .query_opt(
                "SELECT 1 FROM qx_consumer_processed WHERE group_id = $1 AND event_id = $2",
                &[&group_id, &event_id],
            )
            .map(|row| row.is_some())
            .map_err(pg_error)
    }

    fn commit_processed(&self, checkpoint: ConsumerCheckpoint) -> Result<(), StorageError> {
        self.validate_commit_processed_request(&checkpoint)?;
        let mut client = self.storage.lock_client()?;
        let mut transaction = client.transaction().map_err(pg_error)?;
        lock_transaction(&mut transaction, CONSUMER_LOCK_KEY)?;
        let inserted = transaction
            .execute(
                "INSERT INTO qx_consumer_processed(group_id, event_id)
                 VALUES ($1, $2) ON CONFLICT(group_id, event_id) DO NOTHING",
                &[&checkpoint.group_id, &checkpoint.event_id],
            )
            .map_err(pg_error)?;
        if inserted == 0 {
            transaction.commit().map_err(pg_error)?;
            return Ok(());
        }
        let previous = transaction
            .query_opt(
                "SELECT \"offset\", event_id FROM qx_consumer_checkpoints
                 WHERE group_id = $1 AND topic = $2 AND partition_key = $3",
                &[
                    &checkpoint.group_id,
                    &checkpoint.topic,
                    &checkpoint.partition_key,
                ],
            )
            .map_err(pg_error)?;
        if let Some(row) = previous {
            let previous_offset = parse_u64(row.get::<_, String>(0).as_str(), "consumer.offset")?;
            let previous_event_id: String = row.get(1);
            validate_consumer_cursor_advance_with_message(
                previous_offset,
                &previous_event_id,
                checkpoint.offset,
                &checkpoint.event_id,
                "consumer checkpoint 顺序或 event_id 非法",
            )?;
        }
        transaction
            .execute(
                "INSERT INTO qx_consumer_checkpoints
                 (group_id, topic, partition_key, \"offset\", event_id, updated_ts)
                 VALUES ($1, $2, $3, $4, $5, $6)
                 ON CONFLICT(group_id, topic, partition_key) DO UPDATE SET
                   \"offset\" = EXCLUDED.\"offset\", event_id = EXCLUDED.event_id,
                   updated_ts = EXCLUDED.updated_ts",
                &[
                    &checkpoint.group_id,
                    &checkpoint.topic,
                    &checkpoint.partition_key,
                    &u64_text(checkpoint.offset),
                    &checkpoint.event_id,
                    &u64_text(checkpoint.updated_ts),
                ],
            )
            .map_err(pg_error)?;
        transaction.commit().map_err(pg_error)
    }

    fn append_dead_letter(&self, record: DeadLetterRecord) -> Result<(), StorageError> {
        self.validate_append_dead_letter_request(&record)?;
        let content = serde_json::to_string(&record)
            .map_err(|error| StorageError::Io(format!("死信记录序列化失败: {error}")))?;
        let mut client = self.storage.lock_client()?;
        client
            .execute(
                "INSERT INTO qx_consumer_dead_letters
                 (group_id, event_id, attempts, record_json)
                 VALUES ($1, $2, $3, $4)
                 ON CONFLICT(group_id, event_id, attempts) DO NOTHING",
                &[
                    &record.group_id,
                    &record.event_id,
                    &u64_text(record.attempts as u64),
                    &content,
                ],
            )
            .map_err(pg_error)?;
        Ok(())
    }

    fn dead_letters(
        &self,
        group_id: &str,
        limit: usize,
    ) -> Result<Vec<DeadLetterRecord>, StorageError> {
        self.validate_dead_letters_request(group_id, limit)?;
        if limit == 0 {
            return Ok(Vec::new());
        }
        let limit = i64::try_from(limit)
            .map_err(|_| StorageError::Conflict("消费者死信读取上限超出 SQL 范围".into()))?;
        let mut client = self.storage.lock_client()?;
        let sql = format!(
            "SELECT record_json FROM qx_consumer_dead_letters
             WHERE group_id = $1 ORDER BY {} LIMIT $2",
            crate::consumer_state_store::DEAD_LETTER_ORDER_BY,
        );
        let rows = client.query(&sql, &[&group_id, &limit]).map_err(pg_error)?;
        rows.into_iter()
            .map(|row| {
                let content: String = row.get(0);
                serde_json::from_str(&content)
                    .map_err(|error| StorageError::Io(format!("死信记录解析失败: {error}")))
            })
            .collect()
    }

    fn dead_letters_for_event(
        &self,
        group_id: &str,
        event_id: &str,
        limit: usize,
    ) -> Result<Vec<DeadLetterRecord>, StorageError> {
        self.validate_dead_letters_for_event_request(group_id, event_id, limit)?;
        if limit == 0 {
            return Ok(Vec::new());
        }
        let limit = i64::try_from(limit)
            .map_err(|_| StorageError::Conflict("消费者死信读取上限超出 SQL 范围".into()))?;
        let mut client = self.storage.lock_client()?;
        let sql = format!(
            "SELECT record_json FROM qx_consumer_dead_letters
             WHERE group_id = $1 AND event_id = $2 ORDER BY {} LIMIT $3",
            crate::consumer_state_store::DEAD_LETTER_LATEST_ATTEMPT_ORDER_BY,
        );
        let rows = client
            .query(&sql, &[&group_id, &event_id, &limit])
            .map_err(pg_error)?;
        rows.into_iter()
            .map(|row| {
                let content: String = row.get(0);
                serde_json::from_str(&content)
                    .map_err(|error| StorageError::Io(format!("死信记录解析失败: {error}")))
            })
            .collect()
    }
}

impl TransactionalConsumerStateStore for PostgresConsumerStateStore {
    fn commit_processed_with_projection(
        &self,
        checkpoint: ConsumerCheckpoint,
        projection: ConsumerProjection,
    ) -> Result<(), StorageError> {
        self.validate_commit_processed_with_projection_request(&checkpoint, &projection)?;
        let mut client = self.storage.lock_client()?;
        let mut transaction = client.transaction().map_err(pg_error)?;
        lock_transaction(&mut transaction, CONSUMER_LOCK_KEY)?;
        let inserted = transaction
            .execute(
                "INSERT INTO qx_consumer_processed(group_id, event_id)
                 VALUES ($1, $2) ON CONFLICT(group_id, event_id) DO NOTHING",
                &[&checkpoint.group_id, &checkpoint.event_id],
            )
            .map_err(pg_error)?;
        if inserted == 0 {
            transaction.commit().map_err(pg_error)?;
            return Ok(());
        }
        let previous = transaction
            .query_opt(
                "SELECT \"offset\", event_id FROM qx_consumer_checkpoints
                 WHERE group_id = $1 AND topic = $2 AND partition_key = $3",
                &[
                    &checkpoint.group_id,
                    &checkpoint.topic,
                    &checkpoint.partition_key,
                ],
            )
            .map_err(pg_error)?;
        if let Some(row) = previous {
            let previous_offset = parse_u64(row.get::<_, String>(0).as_str(), "consumer.offset")?;
            let previous_event_id: String = row.get(1);
            validate_consumer_cursor_advance_with_message(
                previous_offset,
                &previous_event_id,
                checkpoint.offset,
                &checkpoint.event_id,
                "consumer checkpoint 顺序或 event_id 非法",
            )?;
        }
        let previous_projection = transaction
            .query_opt(
                "SELECT \"offset\", event_id FROM qx_consumer_projections
                 WHERE group_id = $1 AND projection_key = $2",
                &[&projection.group_id, &projection.projection_key],
            )
            .map_err(pg_error)?;
        if let Some(row) = previous_projection {
            let previous_offset = parse_u64(
                row.get::<_, String>(0).as_str(),
                "consumer.projection.offset",
            )?;
            let previous_event_id: String = row.get(1);
            validate_consumer_cursor_advance_with_message(
                previous_offset,
                &previous_event_id,
                projection.offset,
                &projection.event_id,
                "consumer projection 顺序或 event_id 非法",
            )?;
        }
        transaction
            .execute(
                "INSERT INTO qx_consumer_projections
                 (group_id, projection_key, topic, partition_key, \"offset\", event_id, payload, updated_ts)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
                 ON CONFLICT(group_id, projection_key) DO UPDATE SET
                   topic = EXCLUDED.topic, partition_key = EXCLUDED.partition_key,
                   \"offset\" = EXCLUDED.\"offset\", event_id = EXCLUDED.event_id,
                   payload = EXCLUDED.payload, updated_ts = EXCLUDED.updated_ts",
                &[
                    &projection.group_id,
                    &projection.projection_key,
                    &projection.topic,
                    &projection.partition_key,
                    &u64_text(projection.offset),
                    &projection.event_id,
                    &projection.payload,
                    &u64_text(projection.updated_ts),
                ],
            )
            .map_err(pg_error)?;
        transaction
            .execute(
                "INSERT INTO qx_consumer_checkpoints
                 (group_id, topic, partition_key, \"offset\", event_id, updated_ts)
                 VALUES ($1, $2, $3, $4, $5, $6)
                 ON CONFLICT(group_id, topic, partition_key) DO UPDATE SET
                   \"offset\" = EXCLUDED.\"offset\", event_id = EXCLUDED.event_id,
                   updated_ts = EXCLUDED.updated_ts",
                &[
                    &checkpoint.group_id,
                    &checkpoint.topic,
                    &checkpoint.partition_key,
                    &u64_text(checkpoint.offset),
                    &checkpoint.event_id,
                    &u64_text(checkpoint.updated_ts),
                ],
            )
            .map_err(pg_error)?;
        transaction.commit().map_err(pg_error)
    }

    fn append_dead_letter_and_commit(
        &self,
        record: DeadLetterRecord,
        checkpoint: ConsumerCheckpoint,
    ) -> Result<(), StorageError> {
        self.validate_append_dead_letter_and_commit_request(&record, &checkpoint)?;
        let content = serde_json::to_string(&record)
            .map_err(|error| StorageError::Io(format!("死信记录序列化失败: {error}")))?;
        let mut client = self.storage.lock_client()?;
        let mut transaction = client.transaction().map_err(pg_error)?;
        lock_transaction(&mut transaction, CONSUMER_LOCK_KEY)?;
        let inserted = transaction
            .execute(
                "INSERT INTO qx_consumer_processed(group_id, event_id)
                 VALUES ($1, $2) ON CONFLICT(group_id, event_id) DO NOTHING",
                &[&checkpoint.group_id, &checkpoint.event_id],
            )
            .map_err(pg_error)?;
        if inserted == 0 {
            transaction.commit().map_err(pg_error)?;
            return Ok(());
        }
        let previous = transaction
            .query_opt(
                "SELECT \"offset\", event_id FROM qx_consumer_checkpoints
                 WHERE group_id = $1 AND topic = $2 AND partition_key = $3",
                &[
                    &checkpoint.group_id,
                    &checkpoint.topic,
                    &checkpoint.partition_key,
                ],
            )
            .map_err(pg_error)?;
        if let Some(row) = previous {
            let previous_offset = parse_u64(row.get::<_, String>(0).as_str(), "consumer.offset")?;
            let previous_event_id: String = row.get(1);
            validate_consumer_cursor_advance_with_message(
                previous_offset,
                &previous_event_id,
                checkpoint.offset,
                &checkpoint.event_id,
                "consumer checkpoint 顺序或 event_id 非法",
            )?;
        }
        transaction
            .execute(
                "INSERT INTO qx_consumer_dead_letters
                 (group_id, event_id, attempts, record_json)
                 VALUES ($1, $2, $3, $4)
                 ON CONFLICT(group_id, event_id, attempts) DO NOTHING",
                &[
                    &record.group_id,
                    &record.event_id,
                    &u64_text(record.attempts as u64),
                    &content,
                ],
            )
            .map_err(pg_error)?;
        transaction
            .execute(
                "INSERT INTO qx_consumer_checkpoints
                 (group_id, topic, partition_key, \"offset\", event_id, updated_ts)
                 VALUES ($1, $2, $3, $4, $5, $6)
                 ON CONFLICT(group_id, topic, partition_key) DO UPDATE SET
                   \"offset\" = EXCLUDED.\"offset\", event_id = EXCLUDED.event_id,
                   updated_ts = EXCLUDED.updated_ts",
                &[
                    &checkpoint.group_id,
                    &checkpoint.topic,
                    &checkpoint.partition_key,
                    &u64_text(checkpoint.offset),
                    &checkpoint.event_id,
                    &u64_text(checkpoint.updated_ts),
                ],
            )
            .map_err(pg_error)?;
        transaction.commit().map_err(pg_error)
    }

    fn load_projection(
        &self,
        group_id: &str,
        projection_key: &str,
    ) -> Result<Option<ConsumerProjection>, StorageError> {
        self.validate_load_projection_request(group_id, projection_key)?;
        let mut client = self.storage.lock_client()?;
        client
            .query_opt(
                "SELECT topic, partition_key, \"offset\", event_id, payload, updated_ts
                 FROM qx_consumer_projections
                 WHERE group_id = $1 AND projection_key = $2",
                &[&group_id, &projection_key],
            )
            .map_err(pg_error)?
            .map(|row| {
                Ok(ConsumerProjection {
                    group_id: group_id.into(),
                    projection_key: projection_key.into(),
                    topic: row.get(0),
                    partition_key: row.get(1),
                    offset: parse_u64(row.get::<_, String>(2).as_str(), "consumer.offset")?,
                    event_id: row.get(3),
                    payload: row.get(4),
                    updated_ts: parse_u64(row.get::<_, String>(5).as_str(), "consumer.updated_ts")?,
                })
            })
            .transpose()
    }
}

// ----------------------------- Outbox ----------------------------------

#[derive(Clone, Debug)]
pub struct PostgresOutboxStore {
    storage: PostgresStorage,
}

impl PostgresOutboxStore {
    pub fn connect(dsn: &str) -> Result<Self, StorageError> {
        Ok(Self {
            storage: PostgresStorage::connect(dsn)?,
        })
    }

    pub fn connect_with_pool_size(dsn: &str, pool_size: usize) -> Result<Self, StorageError> {
        Ok(Self {
            storage: PostgresStorage::connect_with_pool_size(dsn, pool_size)?,
        })
    }

    pub fn append(&self, event: OutboxEvent) -> Result<(), StorageError> {
        self.validate_append_request(&event)?;
        let mut client = self.storage.lock_client()?;
        let mut transaction = client.transaction().map_err(pg_error)?;
        lock_transaction(&mut transaction, OUTBOX_LOCK_KEY)?;
        let existing = transaction
            .query_opt(
                "SELECT topic, partition_key, sequence, schema_version, trace_id, payload, created_ts, attempts
                 FROM qx_outbox_events WHERE event_id = $1",
                &[&event.event_id],
            )
            .map_err(pg_error)?;
        let existing = existing
            .map(|row| {
                Ok(OutboxEvent {
                    event_id: event.event_id.clone(),
                    topic: row.get(0),
                    partition_key: row.get(1),
                    sequence: parse_u64(row.get::<_, String>(2).as_str(), "outbox.sequence")?,
                    schema_version: row.get::<_, i32>(3) as u32,
                    trace_id: row.get(4),
                    payload: row.get(5),
                    created_ts: parse_u64(row.get::<_, String>(6).as_str(), "outbox.created_ts")?,
                    attempts: parse_u32(row.get::<_, String>(7).as_str(), "outbox.attempts")?,
                })
            })
            .transpose()?;
        if let Some(existing) = existing {
            <PostgresOutboxStore as OutboxStore>::validate_existing_event(&existing, &event)?;
            transaction.commit().map_err(pg_error)?;
            return Ok(());
        }
        transaction
            .execute(
                "INSERT INTO qx_outbox_events
                 (event_id, topic, partition_key, sequence, schema_version, trace_id, payload, created_ts, attempts)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
                &[
                    &event.event_id,
                    &event.topic,
                    &event.partition_key,
                    &u64_text(event.sequence),
                    &(event.schema_version as i32),
                    &event.trace_id,
                    &event.payload,
                    &u64_text(event.created_ts),
                    &u64_text(event.attempts as u64),
                ],
            )
            .map_err(pg_error)?;
        transaction.commit().map_err(pg_error)
    }

    pub fn available(&self, now: u64, limit: usize) -> Result<Vec<OutboxEvent>, StorageError> {
        let mut client = self.storage.lock_client()?;
        // `created_ts`/`sequence`/`expires_ts` 都是 u64 存 TEXT，字典序不等于序号序：
        // 同一毫秒落盘的一串事件里，sequence 10 会排在 2 前面，把分区内的投递顺序念反。
        // 口径与 SQLite/文件后端一致——三元组全部数字序（V11 R7-2）。
        // 用尽投递预算的行排到最后再截页：它们仍留在候选集里等人工确认（K2 的出口），
        // 但不能占住页首把后面投得出去的事件挤出一页。阈值走 `$2` 绑定，SQL 里不写第二个 8。
        let sql = format!(
            "SELECT e.event_id, e.topic, e.partition_key, e.sequence, e.schema_version,
                        e.trace_id, e.payload, e.created_ts, e.attempts
                 FROM qx_outbox_events e
                 LEFT JOIN qx_outbox_leases l ON l.event_id = e.event_id
                 WHERE l.event_id IS NULL OR l.expires_ts::numeric <= $1::text::numeric
                 {order_by}
                 LIMIT $3",
            order_by = crate::outbox_page::POSTGRES_OUTBOX_PAGE_ORDER_BY,
        );
        let rows = client
            .query(
                &sql,
                &[
                    &u64_text(now),
                    &u64_text(crate::OUTBOX_MAX_ATTEMPTS as u64),
                    &i64::try_from(limit).unwrap_or(i64::MAX),
                ],
            )
            .map_err(pg_error)?;
        rows.into_iter()
            .map(|row| {
                let event = OutboxEvent {
                    event_id: row.get(0),
                    topic: row.get(1),
                    partition_key: row.get(2),
                    sequence: parse_u64(row.get::<_, String>(3).as_str(), "outbox.sequence")?,
                    schema_version: row.get::<_, i32>(4) as u32,
                    trace_id: row.get(5),
                    payload: row.get(6),
                    created_ts: parse_u64(row.get::<_, String>(7).as_str(), "outbox.created_ts")?,
                    attempts: parse_u64(row.get::<_, String>(8).as_str(), "outbox.attempts")?
                        as u32,
                };
                event.validate()?;
                Ok(event)
            })
            .collect()
    }

    /// 不问页数、不读 payload 的停摆条数（V11 R7-d）：候选集被 `limit` 截断后逐行数出的
    /// parked 只是这一页的观察值，而运维面上「有几条发不出去」要的是库里的状态量。
    pub fn count_parked(&self) -> Result<u64, StorageError> {
        let mut client = self.storage.lock_client()?;
        let row = client
            .query_one(
                "SELECT COUNT(*) FROM qx_outbox_events WHERE attempts::numeric >= $1::text::numeric",
                &[&u64_text(crate::OUTBOX_MAX_ATTEMPTS as u64)],
            )
            .map_err(pg_error)?;
        let count: i64 = row.get(0);
        Ok(count as u64)
    }

    pub fn claim(
        &self,
        event_id: &str,
        owner: &str,
        now: u64,
        lease_seconds: u64,
    ) -> Result<OutboxLease, StorageError> {
        self.validate_claim_request(event_id, owner, lease_seconds)?;
        let mut client = self.storage.lock_client()?;
        let mut transaction = client.transaction().map_err(pg_error)?;
        lock_transaction(&mut transaction, OUTBOX_LOCK_KEY)?;
        if transaction
            .query_opt(
                "SELECT event_id FROM qx_outbox_events WHERE event_id = $1",
                &[&event_id],
            )
            .map_err(pg_error)?
            .is_none()
        {
            return Err(StorageError::NotFound(format!(
                "Outbox event_id {event_id}"
            )));
        }
        let current = transaction
            .query_opt(
                "SELECT owner, expires_ts, fencing_token FROM qx_outbox_leases WHERE event_id = $1",
                &[&event_id],
            )
            .map_err(pg_error)?;
        let current = current
            .map(|row| {
                Ok(super::lease_rules::LeaseSnapshot {
                    owner: row.get(0),
                    expires_ts: parse_u64(row.get::<_, String>(1).as_str(), "outbox.expires_ts")?,
                    fencing_token: parse_u64(
                        row.get::<_, String>(2).as_str(),
                        "outbox.fencing_token",
                    )?,
                })
            })
            .transpose()?;
        let fencing_token =
            super::lease_rules::claim_fencing_token(current.as_ref(), owner, now, 0)?;
        let lease = OutboxLease {
            event_id: event_id.into(),
            owner: owner.into(),
            expires_ts: now.saturating_add(lease_seconds),
            fencing_token,
        };
        transaction
            .execute(
                "INSERT INTO qx_outbox_leases(event_id, owner, expires_ts, fencing_token)
                 VALUES ($1, $2, $3, $4)
                 ON CONFLICT(event_id) DO UPDATE SET owner = EXCLUDED.owner,
                   expires_ts = EXCLUDED.expires_ts, fencing_token = EXCLUDED.fencing_token",
                &[
                    &lease.event_id,
                    &lease.owner,
                    &u64_text(lease.expires_ts),
                    &u64_text(lease.fencing_token),
                ],
            )
            .map_err(pg_error)?;
        transaction.commit().map_err(pg_error)?;
        Ok(lease)
    }

    pub fn ack(
        &self,
        event_id: &str,
        owner: &str,
        fencing_token: u64,
        now: u64,
    ) -> Result<(), StorageError> {
        self.finish(event_id, owner, fencing_token, now, false)
    }

    pub fn retry(
        &self,
        event_id: &str,
        owner: &str,
        fencing_token: u64,
        now: u64,
    ) -> Result<(), StorageError> {
        self.finish(event_id, owner, fencing_token, now, true)
    }

    fn finish(
        &self,
        event_id: &str,
        owner: &str,
        fencing_token: u64,
        now: u64,
        retry: bool,
    ) -> Result<(), StorageError> {
        self.validate_finish_request(event_id)?;
        let mut client = self.storage.lock_client()?;
        let mut transaction = client.transaction().map_err(pg_error)?;
        lock_transaction(&mut transaction, OUTBOX_LOCK_KEY)?;
        let lease = transaction
            .query_opt(
                "SELECT owner, expires_ts, fencing_token FROM qx_outbox_leases WHERE event_id = $1",
                &[&event_id],
            )
            .map_err(pg_error)?
            .ok_or_else(|| StorageError::NotFound(format!("Outbox lease {event_id}")))?;
        let current_owner: String = lease.get(0);
        let expires_ts = parse_u64(lease.get::<_, String>(1).as_str(), "outbox.expires_ts")?;
        let current_token = parse_u64(lease.get::<_, String>(2).as_str(), "outbox.fencing_token")?;
        if current_owner != owner || current_token != fencing_token {
            return Err(StorageError::Unauthorized(format!(
                "Outbox event_id {event_id} 的 worker 或 fencing token 无效"
            )));
        }
        if expires_ts <= now {
            return Err(StorageError::LeaseExpired { run_id: 0 });
        }
        if retry {
            // P1c（§4.9）：与文件 / SQLite 后端的 `qx-core` 统一策略口径一致，
            // 尝试计数按 u32 饱和（4294967295 = u32::MAX），不再无限递增。
            transaction
                .execute(
                    "UPDATE qx_outbox_events
                     SET attempts = LEAST(attempts::numeric + 1, 4294967295)::text
                     WHERE event_id = $1",
                    &[&event_id],
                )
                .map_err(pg_error)?;
        } else {
            transaction
                .execute(
                    "DELETE FROM qx_outbox_events WHERE event_id = $1",
                    &[&event_id],
                )
                .map_err(pg_error)?;
        }
        transaction
            .execute(
                "DELETE FROM qx_outbox_leases WHERE event_id = $1",
                &[&event_id],
            )
            .map_err(pg_error)?;
        transaction.commit().map_err(pg_error)
    }
}

impl OutboxStore for PostgresOutboxStore {
    fn append_outbox(&self, event: OutboxEvent) -> Result<(), StorageError> {
        self.append(event)
    }

    fn available_outbox(&self, now: u64, limit: usize) -> Result<Vec<OutboxEvent>, StorageError> {
        self.available(now, limit)
    }

    fn count_parked_outbox(&self) -> Result<u64, StorageError> {
        self.count_parked()
    }

    fn claim_outbox(
        &self,
        event_id: &str,
        owner: &str,
        now: u64,
        lease_seconds: u64,
    ) -> Result<OutboxLease, StorageError> {
        self.claim(event_id, owner, now, lease_seconds)
    }

    fn ack_outbox(
        &self,
        event_id: &str,
        owner: &str,
        fencing_token: u64,
        now: u64,
    ) -> Result<(), StorageError> {
        self.ack(event_id, owner, fencing_token, now)
    }

    fn retry_outbox(
        &self,
        event_id: &str,
        owner: &str,
        fencing_token: u64,
        now: u64,
    ) -> Result<(), StorageError> {
        self.retry(event_id, owner, fencing_token, now)
    }
}

// ----------------------------- EventLog ---------------------------------

#[derive(Clone, Debug)]
pub struct PostgresEventLogStore {
    storage: PostgresStorage,
}

impl PostgresEventLogStore {
    pub fn connect(dsn: &str) -> Result<Self, StorageError> {
        Ok(Self {
            storage: PostgresStorage::connect(dsn)?,
        })
    }

    pub fn connect_with_pool_size(dsn: &str, pool_size: usize) -> Result<Self, StorageError> {
        Ok(Self {
            storage: PostgresStorage::connect_with_pool_size(dsn, pool_size)?,
        })
    }

    pub fn storage(&self) -> &PostgresStorage {
        &self.storage
    }

    pub fn save(&self, name: &str, log: &EventLog) -> Result<(), StorageError> {
        self.write(name, log).map(|_| ())
    }

    pub fn write(&self, name: &str, log: &EventLog) -> Result<PathBuf, StorageError> {
        validate_event_log_name(name)?;
        validate_event_log(log)?;
        let content = log.to_json().map_err(StorageError::Core)?;
        let mut client = self.storage.lock_client()?;
        let mut transaction = client.transaction().map_err(pg_error)?;
        lock_transaction(&mut transaction, EVENT_LOG_LOCK_KEY)?;
        let existing: Option<String> = transaction
            .query_opt(
                "SELECT content FROM qx_event_logs WHERE name = $1",
                &[&name],
            )
            .map_err(pg_error)?
            .map(|row| row.get(0));
        let old = existing
            .as_deref()
            .map(EventLog::from_json)
            .transpose()
            .map_err(StorageError::Core)?;
        if let Some(old) = &old {
            if old.len() > log.len()
                || old
                    .events()
                    .iter()
                    .zip(log.events())
                    .any(|(left, right)| left != right)
            {
                return Err(StorageError::NonAppendOnly(name.into()));
            }
            if old.len() == log.len() {
                write_event_log_index(&mut transaction, name, Some(old), log)?;
                transaction.commit().map_err(pg_error)?;
                return Ok(marker_name("event-logs", name));
            }
        }
        transaction
            .execute(
                "INSERT INTO qx_event_logs(name, content) VALUES ($1, $2)
                 ON CONFLICT(name) DO UPDATE SET content = EXCLUDED.content",
                &[&name, &content],
            )
            .map_err(pg_error)?;
        write_event_log_index(&mut transaction, name, old.as_ref(), log)?;
        transaction.commit().map_err(pg_error)?;
        Ok(marker_name("event-logs", name))
    }

    /// 在同一个 PostgreSQL 事务中提交 EventLog 和其 Outbox 投影。
    ///
    /// EventLog 已存在且内容未增长时仍会补齐缺失的 Outbox 事件，便于 relay
    /// 或进程崩溃后的恢复扫描；Outbox 的 attempts 不参与事实幂等判断。
    pub fn write_with_outbox(
        &self,
        name: &str,
        log: &EventLog,
        outbox_events: &[OutboxEvent],
    ) -> Result<PathBuf, StorageError> {
        validate_event_log_name(name)?;
        validate_event_log(log)?;
        for event in outbox_events {
            event.validate()?;
        }
        let content = log.to_json().map_err(StorageError::Core)?;
        let mut client = self.storage.lock_client()?;
        let mut transaction = client.transaction().map_err(pg_error)?;
        lock_transaction(&mut transaction, EVENT_LOG_LOCK_KEY)?;
        lock_transaction(&mut transaction, OUTBOX_LOCK_KEY)?;
        let existing: Option<String> = transaction
            .query_opt(
                "SELECT content FROM qx_event_logs WHERE name = $1",
                &[&name],
            )
            .map_err(pg_error)?
            .map(|row| row.get(0));
        let old = existing
            .as_deref()
            .map(EventLog::from_json)
            .transpose()
            .map_err(StorageError::Core)?;
        if let Some(old) = &old {
            if old.len() > log.len()
                || old
                    .events()
                    .iter()
                    .zip(log.events())
                    .any(|(left, right)| left != right)
            {
                return Err(StorageError::NonAppendOnly(name.into()));
            }
            if old.len() < log.len() {
                transaction
                    .execute(
                        "UPDATE qx_event_logs SET content = $2 WHERE name = $1",
                        &[&name, &content],
                    )
                    .map_err(pg_error)?;
            }
        } else {
            transaction
                .execute(
                    "INSERT INTO qx_event_logs(name, content) VALUES ($1, $2)",
                    &[&name, &content],
                )
                .map_err(pg_error)?;
        }
        write_event_log_index(&mut transaction, name, old.as_ref(), log)?;
        for event in outbox_events {
            append_outbox_in_transaction(&mut transaction, event)?;
        }
        transaction.commit().map_err(pg_error)?;
        Ok(marker_name("event-logs", name))
    }

    pub fn read(&self, name: &str) -> Result<EventLog, StorageError> {
        validate_event_log_name(name)?;
        let mut client = self.storage.lock_client()?;
        let content: String = client
            .query_opt(
                "SELECT content FROM qx_event_logs WHERE name = $1",
                &[&name],
            )
            .map_err(pg_error)?
            .ok_or_else(|| StorageError::NotFound(name.into()))?
            .get(0);
        EventLog::from_json(&content).map_err(StorageError::Core)
    }

    pub fn read_if_exists(&self, name: &str) -> Result<Option<EventLog>, StorageError> {
        validate_event_log_name(name)?;
        let mut client = self.storage.lock_client()?;
        let content: Option<String> = client
            .query_opt(
                "SELECT content FROM qx_event_logs WHERE name = $1",
                &[&name],
            )
            .map_err(pg_error)?
            .map(|row| row.get(0));
        content
            .map(|value| EventLog::from_json(&value).map_err(StorageError::Core))
            .transpose()
    }

    /// Read only the suffix after a previously verified EventLog prefix.
    ///
    /// `qx_event_logs.content` remains canonical. The positional tables are a derived index;
    /// pre-v5 logs without one return `Ok(None)` and are indexed on their next transactional write.
    /// Any mismatch returns `Ok(None)` so the runtime can use the canonical full-read path.
    pub fn read_since(
        &self,
        name: &str,
        after_seq: Option<u64>,
        expected_prefix: Option<(&Event, usize)>,
        expected_event_digest: u64,
        expected_next_seq: u64,
    ) -> Result<Option<Vec<Event>>, StorageError> {
        validate_event_log_name(name)?;
        let mut client = self.storage.lock_client()?;
        let has_head = client
            .query_opt(
                "SELECT event_count FROM qx_event_log_heads WHERE name = $1",
                &[&name],
            )
            .map_err(pg_error)?
            .is_some();
        if !has_head {
            return Ok(None);
        }

        let head = client
            .query_opt(
                "SELECT h.event_count, h.event_digest, h.next_seq, (e.name IS NOT NULL)
                 FROM qx_event_log_heads h
                 LEFT JOIN qx_event_logs e ON e.name = h.name
                 WHERE h.name = $1",
                &[&name],
            )
            .map_err(pg_error)?;
        let Some(head) = head else {
            return Ok(None);
        };
        let canonical_exists: bool = head.get(3);
        if !canonical_exists {
            return Ok(None);
        }
        let event_count = parse_u64(head.get::<_, String>(0).as_str(), "event_log.event_count")?;
        let event_digest = parse_u64(head.get::<_, String>(1).as_str(), "event_log.event_digest")?;
        let next_seq = parse_u64(head.get::<_, String>(2).as_str(), "event_log.next_seq")?;
        let expected_len = match expected_prefix {
            Some((expected_tail, len)) => {
                if len == 0 || after_seq != Some(expected_tail.seq) {
                    return Ok(None);
                }
                let expected_len = u64::try_from(len).map_err(|_| {
                    StorageError::Conflict("EventLog 前缀长度超出 PostgreSQL 范围".into())
                })?;
                if expected_len > event_count {
                    return Ok(None);
                }
                len
            }
            None if after_seq.is_none() => 0,
            None => return Ok(None),
        };
        let expected_len_u64 = u64::try_from(expected_len)
            .map_err(|_| StorageError::Conflict("EventLog 前缀长度超出范围".into()))?;
        let first_position = event_log_position(expected_len.saturating_sub(1))?;
        let rows = client
            .query(
                "SELECT position, event_json FROM qx_event_log_entries
                 WHERE name = $1 AND position >= $2 ORDER BY position ASC",
                &[&name, &first_position],
            )
            .map_err(pg_error)?;
        let mut events = Vec::with_capacity(rows.len());
        for (offset, row) in rows.into_iter().enumerate() {
            let expected_position = first_position
                .checked_add(i64::try_from(offset).map_err(|_| {
                    StorageError::Conflict("PostgreSQL EventLog position 超出范围".into())
                })?)
                .ok_or_else(|| {
                    StorageError::Conflict("PostgreSQL EventLog position 溢出".into())
                })?;
            if row.get::<_, i64>(0) != expected_position {
                return Ok(None);
            }
            let event = match decode_event_json(&row.get::<_, String>(1)) {
                Ok(event) => event,
                Err(_) => return Ok(None),
            };
            events.push(event);
        }
        let tail = if let Some((expected_tail, _)) = expected_prefix {
            let Some(indexed_tail) = events.first() else {
                return Ok(None);
            };
            if indexed_tail != expected_tail {
                return Ok(None);
            }
            events.into_iter().skip(1).collect::<Vec<_>>()
        } else {
            events
        };
        if u64::try_from(tail.len()).ok() != Some(event_count.saturating_sub(expected_len_u64)) {
            return Ok(None);
        }
        let actual_digest = EventLog::extend_event_digest(expected_event_digest, &tail);
        let actual_next_seq = tail.iter().fold(expected_next_seq, |next, event| {
            next.max(event.seq.saturating_add(1))
        });
        if actual_digest != event_digest || actual_next_seq != next_seq {
            return Ok(None);
        }
        Ok(Some(tail))
    }
}

fn event_log_position(position: usize) -> Result<i64, StorageError> {
    i64::try_from(position)
        .map_err(|_| StorageError::Conflict("PostgreSQL EventLog position 超出范围".into()))
}

fn decode_event_json(value: &str) -> Result<Event, StorageError> {
    serde_json::from_str(value)
        .map_err(|error| StorageError::Io(format!("PostgreSQL 事件 JSON 非法: {error}")))
}

fn encode_event_json(event: &Event) -> Result<String, StorageError> {
    serde_json::to_string(event)
        .map_err(|error| StorageError::Io(format!("PostgreSQL 事件序列化失败: {error}")))
}

fn write_event_log_index(
    transaction: &mut Transaction<'_>,
    name: &str,
    previous: Option<&EventLog>,
    log: &EventLog,
) -> Result<(), StorageError> {
    if let Some(previous) = previous {
        if previous.len() > log.len()
            || previous
                .events()
                .iter()
                .zip(log.events())
                .any(|(old, new)| old != new)
        {
            return Err(StorageError::NonAppendOnly(name.into()));
        }
    }
    let previous_len = previous.map_or(0, EventLog::len);
    let mut index_start = 0;
    let head = transaction
        .query_opt(
            "SELECT event_count, event_digest, next_seq
             FROM qx_event_log_heads WHERE name = $1",
            &[&name],
        )
        .map_err(pg_error)?;
    match head {
        Some(head) => {
            let Some(previous) = previous else {
                return Err(StorageError::Conflict(format!(
                    "PostgreSQL EventLog {name:?} 索引孤立于规范日志"
                )));
            };
            let count = parse_u64(head.get::<_, String>(0).as_str(), "event_log.event_count")?;
            let digest = parse_u64(head.get::<_, String>(1).as_str(), "event_log.event_digest")?;
            let next_seq = parse_u64(head.get::<_, String>(2).as_str(), "event_log.next_seq")?;
            let previous_count = u64::try_from(previous.len())
                .map_err(|_| StorageError::Conflict("EventLog 事件数超出范围".into()))?;
            if count != previous_count
                || digest != previous.event_digest()
                || next_seq != previous.next_seq()
            {
                return Err(StorageError::Conflict(format!(
                    "PostgreSQL EventLog {name:?} 索引 head 与规范日志不一致"
                )));
            }
            index_start = previous_len;
        }
        None => {
            let entries_exist: bool = transaction
                .query_one(
                    "SELECT EXISTS (
                         SELECT 1 FROM qx_event_log_entries WHERE name = $1
                     )",
                    &[&name],
                )
                .map_err(pg_error)?
                .get(0);
            if entries_exist {
                return Err(StorageError::Conflict(format!(
                    "PostgreSQL EventLog {name:?} 存在无 head 的索引行"
                )));
            }
        }
    }
    insert_event_log_entries(transaction, name, index_start, &log.events()[index_start..])?;
    let event_count = u64::try_from(log.len())
        .map_err(|_| StorageError::Conflict("PostgreSQL EventLog 事件数超出范围".into()))?;
    let event_count = u64_text(event_count);
    let event_digest = u64_text(log.event_digest());
    let next_seq = u64_text(log.next_seq());
    transaction
        .execute(
            "INSERT INTO qx_event_log_heads(name, event_count, event_digest, next_seq)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT(name) DO UPDATE SET
                 event_count = EXCLUDED.event_count,
                 event_digest = EXCLUDED.event_digest,
                 next_seq = EXCLUDED.next_seq",
            &[&name, &event_count, &event_digest, &next_seq],
        )
        .map_err(pg_error)?;
    Ok(())
}

fn insert_event_log_entries(
    transaction: &mut Transaction<'_>,
    name: &str,
    start_position: usize,
    events: &[Event],
) -> Result<(), StorageError> {
    if events.is_empty() {
        return Ok(());
    }
    let start_position = event_log_position(start_position)?;
    let encoded_events = events
        .iter()
        .map(encode_event_json)
        .collect::<Result<Vec<_>, _>>()?;
    transaction
        .execute(
            "INSERT INTO qx_event_log_entries(name, position, event_json)
             SELECT $1, $3::bigint + entries.ordinality - 1, entries.event_json
             FROM unnest($2::text[]) WITH ORDINALITY AS entries(event_json, ordinality)",
            &[&name, &encoded_events, &start_position],
        )
        .map_err(pg_error)?;
    Ok(())
}

fn append_outbox_in_transaction(
    transaction: &mut Transaction<'_>,
    event: &OutboxEvent,
) -> Result<(), StorageError> {
    let existing = transaction
        .query_opt(
            "SELECT topic, partition_key, sequence, schema_version, trace_id, payload, created_ts, attempts
             FROM qx_outbox_events WHERE event_id = $1",
            &[&event.event_id],
        )
        .map_err(pg_error)?
        .map(|row| {
            Ok(OutboxEvent {
                event_id: event.event_id.clone(),
                topic: row.get(0),
                partition_key: row.get(1),
                sequence: parse_u64(row.get::<_, String>(2).as_str(), "outbox.sequence")?,
                schema_version: row.get::<_, i32>(3) as u32,
                trace_id: row.get(4),
                payload: row.get(5),
                created_ts: parse_u64(row.get::<_, String>(6).as_str(), "outbox.created_ts")?,
                attempts: parse_u32(row.get::<_, String>(7).as_str(), "outbox.attempts")?,
            })
        })
        .transpose()?;
    if let Some(existing) = existing {
        <PostgresOutboxStore as OutboxStore>::validate_existing_event(&existing, event)?;
        return Ok(());
    }
    transaction
        .execute(
            "INSERT INTO qx_outbox_events
             (event_id, topic, partition_key, sequence, schema_version, trace_id, payload, created_ts, attempts)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
            &[
                &event.event_id,
                &event.topic,
                &event.partition_key,
                &u64_text(event.sequence),
                &(event.schema_version as i32),
                &event.trace_id,
                &event.payload,
                &u64_text(event.created_ts),
                &u64_text(event.attempts as u64),
            ],
        )
        .map_err(pg_error)?;
    Ok(())
}

impl EventLogStore for PostgresEventLogStore {
    fn save(&self, name: &str, log: &EventLog) -> QxResult<()> {
        self.validate_save_request(name, log)?;
        self.write(name, log).map(|_| ()).map_err(Into::into)
    }

    fn load(&self, name: &str) -> QxResult<EventLog> {
        self.validate_load_request(name)?;
        self.read(name).map_err(Into::into)
    }
}

// ----------------------------- Audit ------------------------------------

#[derive(Clone, Debug)]
pub struct PostgresAuditStore {
    storage: PostgresStorage,
}

impl PostgresAuditStore {
    pub fn connect(dsn: &str) -> Result<Self, StorageError> {
        Ok(Self {
            storage: PostgresStorage::connect(dsn)?,
        })
    }

    pub fn connect_with_pool_size(dsn: &str, pool_size: usize) -> Result<Self, StorageError> {
        Ok(Self {
            storage: PostgresStorage::connect_with_pool_size(dsn, pool_size)?,
        })
    }

    pub fn append(&self, record: AuditRecord) -> Result<PathBuf, StorageError> {
        let mut client = self.storage.lock_client()?;
        let mut transaction = client.transaction().map_err(pg_error)?;
        lock_transaction(&mut transaction, AUDIT_LOCK_KEY)?;
        let entries = read_audit(&mut transaction)?;
        if entries.last().is_some_and(|entry| entry.record == record) {
            transaction.commit().map_err(pg_error)?;
            return Ok(PathBuf::from("postgres://qx/audit"));
        }
        let sequence = entries.len() as u64;
        let previous_hash = entries.last().map_or(0, |entry| entry.entry_hash);
        let entry_hash = audit_entry_hash(sequence, previous_hash, &record);
        let record_json = serde_json::to_string(&record)
            .map_err(|error| StorageError::Io(format!("审计序列化失败: {error}")))?;
        let sequence_text = u64_text(sequence);
        let previous_text = u64_text(previous_hash);
        let entry_text = u64_text(entry_hash);
        transaction
            .execute(
                "INSERT INTO qx_audit_entries
                 (sequence, record_json, previous_hash, entry_hash)
                 VALUES ($1, $2, $3, $4)",
                &[&sequence_text, &record_json, &previous_text, &entry_text],
            )
            .map_err(pg_error)?;
        transaction.commit().map_err(pg_error)?;
        Ok(PathBuf::from("postgres://qx/audit"))
    }

    pub fn read(&self) -> Result<Vec<AuditEntry>, StorageError> {
        let mut client = self.storage.lock_client()?;
        read_audit(&mut *client)
    }

    pub fn sync_control(&self, plane: &ControlPlane) -> Result<usize, StorageError> {
        let existing = self.read()?;
        let records = plane.audit();
        let common =
            audit_sync_prefix_len(&existing, records, "控制面审计与 PostgreSQL 审计前缀不一致")?;
        let mut appended = 0;
        for record in records.iter().skip(common) {
            self.append(record.clone())?;
            appended += 1;
        }
        Ok(appended)
    }
}

fn read_audit<C: QueryClient>(client: &mut C) -> Result<Vec<AuditEntry>, StorageError> {
    let rows = client
        .query(
            "SELECT sequence, record_json, previous_hash, entry_hash
             FROM qx_audit_entries ORDER BY sequence::numeric",
            &[],
        )
        .map_err(pg_error)?;
    parse_audit_rows(rows)
}

fn parse_audit_rows(rows: Vec<Row>) -> Result<Vec<AuditEntry>, StorageError> {
    let mut entries = Vec::with_capacity(rows.len());
    for row in rows {
        let record: AuditRecord = serde_json::from_str(row.get(1))
            .map_err(|error| StorageError::Io(format!("PostgreSQL 审计 JSON 非法: {error}")))?;
        entries.push(AuditEntry {
            sequence: parse_u64(row.get(0), "sequence")?,
            record,
            previous_hash: parse_u64(row.get(2), "previous_hash")?,
            entry_hash: parse_u64(row.get(3), "entry_hash")?,
        });
    }
    validate_audit_chain(&entries)?;
    Ok(entries)
}

// ----------------------------- Snapshot ---------------------------------

#[derive(Clone, Debug)]
pub struct PostgresSnapshotStore {
    storage: PostgresStorage,
}

impl PostgresSnapshotStore {
    pub fn connect(dsn: &str) -> Result<Self, StorageError> {
        Ok(Self {
            storage: PostgresStorage::connect(dsn)?,
        })
    }

    pub fn connect_with_pool_size(dsn: &str, pool_size: usize) -> Result<Self, StorageError> {
        Ok(Self {
            storage: PostgresStorage::connect_with_pool_size(dsn, pool_size)?,
        })
    }
}

impl SnapshotStore for PostgresSnapshotStore {
    fn save(&self, snapshot: &AccountSnapshot) -> Result<PathBuf, ProtocolError> {
        snapshot.validate()?;
        let snapshot_id = u64_text(snapshot.header.snapshot_id);
        let state_hash = u64_text(snapshot.state_hash());
        let content = snapshot.to_json()?;
        let mut client = self.storage.lock_client_protocol()?;
        let mut transaction = client.transaction().map_err(pg_protocol_error)?;
        let existing: Option<String> = transaction
            .query_opt(
                "SELECT content FROM qx_snapshots
                 WHERE snapshot_id = $1 AND state_hash = $2",
                &[&snapshot_id, &state_hash],
            )
            .map_err(pg_protocol_error)?
            .map(|row| row.get(0));
        if let Some(existing) = existing {
            if existing == content {
                transaction.commit().map_err(pg_protocol_error)?;
                return Ok(marker_path("snapshots", snapshot.header.snapshot_id));
            }
            return Err(ProtocolError::StateHashMismatch);
        }
        transaction
            .execute(
                "INSERT INTO qx_snapshots(snapshot_id, state_hash, content)
                 VALUES ($1, $2, $3)",
                &[&snapshot_id, &state_hash, &content],
            )
            .map_err(pg_protocol_error)?;
        transaction.commit().map_err(pg_protocol_error)?;
        Ok(marker_path("snapshots", snapshot.header.snapshot_id))
    }

    fn load_json(&self, snapshot_id: u64, state_hash: u64) -> Result<String, ProtocolError> {
        let snapshot_id_text = u64_text(snapshot_id);
        let state_hash_text = u64_text(state_hash);
        let mut client = self.storage.lock_client_protocol()?;
        let content: String = client
            .query_opt(
                "SELECT content FROM qx_snapshots
                 WHERE snapshot_id = $1 AND state_hash = $2",
                &[&snapshot_id_text, &state_hash_text],
            )
            .map_err(pg_protocol_error)?
            .ok_or_else(|| ProtocolError::Io("PostgreSQL 快照不存在".into()))?
            .get(0);
        let snapshot = AccountSnapshot::from_json(&content)?;
        if snapshot.header.snapshot_id != snapshot_id || snapshot.state_hash() != state_hash {
            return Err(ProtocolError::StateHashMismatch);
        }
        Ok(content)
    }
}

// ----------------------------- Control state ----------------------------

#[derive(Clone, Debug)]
pub struct PostgresControlStore {
    storage: PostgresStorage,
}

impl PostgresControlStore {
    pub fn connect(dsn: &str) -> Result<Self, StorageError> {
        Ok(Self {
            storage: PostgresStorage::connect(dsn)?,
        })
    }

    pub fn connect_with_pool_size(dsn: &str, pool_size: usize) -> Result<Self, StorageError> {
        Ok(Self {
            storage: PostgresStorage::connect_with_pool_size(dsn, pool_size)?,
        })
    }

    pub fn load_if_exists(&self) -> Result<Option<ControlPlane>, StorageError> {
        let mut client = self.storage.lock_client()?;
        let content: Option<String> = client
            .query_opt(
                "SELECT content FROM qx_control_state WHERE state_id = 1",
                &[],
            )
            .map_err(pg_error)?
            .map(|row| row.get(0));
        content
            .map(|content| ControlPlane::from_json(&content).map_err(StorageError::Io))
            .transpose()
    }

    pub fn transact_control<T, E, F>(
        &self,
        update: F,
    ) -> Result<(ControlPlane, Result<T, E>), StorageError>
    where
        F: FnOnce(&mut ControlPlane) -> Result<T, E>,
    {
        let mut client = self.storage.lock_client()?;
        let mut transaction = client.transaction().map_err(pg_error)?;
        lock_transaction(&mut transaction, QUEUE_LOCK_KEY + 1)?;
        let content: Option<String> = transaction
            .query_opt(
                "SELECT content FROM qx_control_state WHERE state_id = 1",
                &[],
            )
            .map_err(pg_error)?
            .map(|row| row.get(0));
        let mut plane = match content {
            Some(content) => ControlPlane::from_json(&content).map_err(StorageError::Io)?,
            None => ControlPlane::default(),
        };
        let result = update(&mut plane);
        if result.is_ok() {
            let content = plane.to_json().map_err(StorageError::Io)?;
            transaction
                .execute(
                    "INSERT INTO qx_control_state(state_id, content) VALUES (1, $1)
                     ON CONFLICT(state_id) DO UPDATE SET content = EXCLUDED.content",
                    &[&content],
                )
                .map_err(pg_error)?;
        }
        transaction.commit().map_err(pg_error)?;
        // 追加审计尾部前必须先放掉池内锁：`sync_control` 内部走 `read()` 会再取一次
        // `lock_client()`，池容量为 1 时两次都落到 `clients[0]`，而 `std::sync::Mutex`
        // 不可重入——当时就是当场自死锁，控制面事务已提交成功却永远回不了调用方，
        // API 受理与 worker 回写两条生产路径全停（V13 R13）。`commit` 已经消费掉
        // transaction，这里要放的是它借用的那个连接锁。
        drop(client);
        if result.is_ok() {
            // 复用同一个连接池把新增审计尾部追加进 `qx_audit_entries` 哈希链，
            // 与文件/SQLite 后端的 `transact_control` 同一口径。
            PostgresAuditStore {
                storage: self.storage.clone(),
            }
            .sync_control(&plane)?;
        }
        Ok((plane, result))
    }
}

// ----------------------------- Control queue ----------------------------

#[derive(Clone, Debug)]
pub struct PostgresControlCommandQueue {
    storage: PostgresStorage,
}

impl PostgresControlCommandQueue {
    pub fn connect(dsn: &str) -> Result<Self, StorageError> {
        Ok(Self {
            storage: PostgresStorage::connect(dsn)?,
        })
    }

    pub fn connect_with_pool_size(dsn: &str, pool_size: usize) -> Result<Self, StorageError> {
        Ok(Self {
            storage: PostgresStorage::connect_with_pool_size(dsn, pool_size)?,
        })
    }

    pub fn enqueue(
        &self,
        command: ControlCommand,
        enqueued_ts: u64,
    ) -> Result<PathBuf, StorageError> {
        self.validate_enqueue_request(&command)?;
        let command_id = u64_text(command.command_id);
        let json = serde_json::to_string(&command)
            .map_err(|error| StorageError::Io(format!("控制命令序列化失败: {error}")))?;
        let enqueued = u64_text(enqueued_ts);
        let mut client = self.storage.lock_client()?;
        let mut transaction = client.transaction().map_err(pg_error)?;
        lock_transaction(&mut transaction, QUEUE_LOCK_KEY)?;
        let existing: Option<String> = transaction
            .query_opt(
                "SELECT command_json FROM qx_control_commands WHERE command_id = $1",
                &[&command_id],
            )
            .map_err(pg_error)?
            .map(|row| row.get(0));
        if let Some(existing) = existing {
            let existing_command: ControlCommand = serde_json::from_str(&existing)
                .map_err(|error| StorageError::Io(format!("控制命令 JSON 非法: {error}")))?;
            self.validate_existing_command(&existing_command, &command)?;
            transaction.commit().map_err(pg_error)?;
            return Ok(marker_path("control-commands", command.command_id));
        }
        let pending_count: i64 = transaction
            .query_one(
                "SELECT COUNT(*) FROM qx_control_commands WHERE done = FALSE",
                &[],
            )
            .map_err(pg_error)?
            .get(0);
        if pending_count >= crate::DEFAULT_MAX_PENDING_CONTROL_COMMANDS as i64 {
            return Err(StorageError::Conflict(format!(
                "ControlCommandQueue pending capacity reached: {pending_count}/{}",
                crate::DEFAULT_MAX_PENDING_CONTROL_COMMANDS
            )));
        }
        transaction
            .execute(
                "INSERT INTO qx_control_commands(command_id, command_json, enqueued_ts, done)
                 VALUES ($1, $2, $3, FALSE)",
                &[&command_id, &json, &enqueued],
            )
            .map_err(pg_error)?;
        transaction.commit().map_err(pg_error)?;
        Ok(marker_path("control-commands", command.command_id))
    }

    pub fn available(&self, now: u64) -> Result<Vec<QueuedControlCommand>, StorageError> {
        let mut client = self.storage.lock_client()?;
        let rows = client
            .query(
                "SELECT c.command_json, c.enqueued_ts, l.expires_ts
                 FROM qx_control_commands c
                 LEFT JOIN qx_control_command_leases l ON l.command_id = c.command_id
                 WHERE c.done = FALSE",
                &[],
            )
            .map_err(pg_error)?;
        let mut commands = Vec::new();
        for row in rows {
            let expires: Option<String> = row.get(2);
            if expires
                .as_deref()
                .map(|value| parse_u64(value, "expires_ts"))
                .transpose()?
                .is_some_and(|value| value > now)
            {
                continue;
            }
            let command: ControlCommand = serde_json::from_str(row.get(0))
                .map_err(|error| StorageError::Io(format!("控制命令 JSON 非法: {error}")))?;
            command
                .validate()
                .map_err(|error| StorageError::Conflict(format!("队列控制命令非法: {error:?}")))?;
            commands.push(QueuedControlCommand {
                command,
                enqueued_ts: parse_u64(row.get(1), "enqueued_ts")?,
            });
        }
        commands.sort_by(super::control_queue::compare_control_command_order);
        Ok(commands)
    }

    pub fn claim(
        &self,
        command_id: u64,
        owner: &str,
        now: u64,
        lease_seconds: u64,
    ) -> Result<ControlCommandLease, StorageError> {
        self.validate_claim_request(command_id, owner, lease_seconds)?;
        let command_id_text = u64_text(command_id);
        let mut client = self.storage.lock_client()?;
        let mut transaction = client.transaction().map_err(pg_error)?;
        lock_transaction(&mut transaction, QUEUE_LOCK_KEY)?;
        let exists = transaction
            .query_opt(
                "SELECT command_id FROM qx_control_commands
                 WHERE command_id = $1 AND done = FALSE",
                &[&command_id_text],
            )
            .map_err(pg_error)?
            .is_some();
        if !exists {
            return Err(StorageError::NotFound(format!("command_id {command_id}")));
        }
        let current: Option<(String, String, String)> = transaction
            .query_opt(
                "SELECT owner, expires_ts, fencing_token
                 FROM qx_control_command_leases WHERE command_id = $1 FOR UPDATE",
                &[&command_id_text],
            )
            .map_err(pg_error)?
            .map(|row| (row.get(0), row.get(1), row.get(2)));
        let current = current
            .map(|(current_owner, expires, token)| {
                Ok(super::lease_rules::LeaseSnapshot {
                    owner: current_owner,
                    expires_ts: parse_u64(&expires, "expires_ts")?,
                    fencing_token: parse_u64(&token, "fencing_token")?,
                })
            })
            .transpose()?;
        let fencing_token =
            super::lease_rules::claim_fencing_token(current.as_ref(), owner, now, command_id)?;
        let expires_ts = now.saturating_add(lease_seconds);
        let expires_text = u64_text(expires_ts);
        let token_text = u64_text(fencing_token);
        transaction
            .execute(
                "INSERT INTO qx_control_command_leases(command_id, owner, expires_ts, fencing_token)
                 VALUES ($1, $2, $3, $4)
                 ON CONFLICT(command_id) DO UPDATE SET owner = EXCLUDED.owner,
                     expires_ts = EXCLUDED.expires_ts, fencing_token = EXCLUDED.fencing_token",
                &[&command_id_text, &owner, &expires_text, &token_text],
            )
            .map_err(pg_error)?;
        transaction.commit().map_err(pg_error)?;
        Ok(ControlCommandLease {
            command_id,
            owner: owner.into(),
            expires_ts,
            fencing_token,
        })
    }

    pub fn ack_at(
        &self,
        command_id: u64,
        owner: &str,
        fencing_token: u64,
        now: u64,
    ) -> Result<PathBuf, StorageError> {
        let command_id_text = u64_text(command_id);
        let mut client = self.storage.lock_client()?;
        let mut transaction = client.transaction().map_err(pg_error)?;
        lock_transaction(&mut transaction, QUEUE_LOCK_KEY)?;
        let lease_row = transaction
            .query_opt(
                "SELECT owner, expires_ts, fencing_token
                 FROM qx_control_command_leases WHERE command_id = $1 FOR UPDATE",
                &[&command_id_text],
            )
            .map_err(pg_error)?
            .ok_or_else(|| StorageError::NotFound(format!("command_id {command_id} 租约")))?;
        let lease: (String, String, String) =
            (lease_row.get(0), lease_row.get(1), lease_row.get(2));
        let expires = parse_u64(&lease.1, "expires_ts")?;
        let token = parse_u64(&lease.2, "fencing_token")?;
        if lease.0 != owner || token != fencing_token {
            return Err(StorageError::Unauthorized(format!(
                "command_id {command_id} 的租约不属于 worker {owner}"
            )));
        }
        if expires <= now {
            return Err(StorageError::LeaseExpired { run_id: command_id });
        }
        let updated = transaction
            .execute(
                "UPDATE qx_control_commands SET done = TRUE
                 WHERE command_id = $1 AND done = FALSE",
                &[&command_id_text],
            )
            .map_err(pg_error)?;
        if updated != 1 {
            return Err(StorageError::NotFound(format!("command_id {command_id}")));
        }
        transaction
            .execute(
                "DELETE FROM qx_control_command_leases WHERE command_id = $1",
                &[&command_id_text],
            )
            .map_err(pg_error)?;
        transaction.commit().map_err(pg_error)?;
        Ok(marker_path("control-commands", command_id))
    }
}

impl ControlCommandQueueBackend for PostgresControlCommandQueue {
    fn enqueue_command(
        &self,
        command: ControlCommand,
        enqueued_ts: u64,
    ) -> Result<PathBuf, StorageError> {
        self.enqueue(command, enqueued_ts)
    }

    fn available_commands(&self, now: u64) -> Result<Vec<QueuedControlCommand>, StorageError> {
        self.available(now)
    }

    fn claim_command(
        &self,
        command_id: u64,
        owner: &str,
        now: u64,
        lease_seconds: u64,
    ) -> Result<ControlCommandLease, StorageError> {
        self.claim(command_id, owner, now, lease_seconds)
    }

    fn ack_command_at(
        &self,
        command_id: u64,
        owner: &str,
        fencing_token: u64,
        now: u64,
    ) -> Result<PathBuf, StorageError> {
        self.ack_at(command_id, owner, fencing_token, now)
    }
}

// ----------------------------- Job queue --------------------------------

#[derive(Clone, Debug)]
pub struct PostgresJobQueue {
    storage: PostgresStorage,
    max_pending_jobs: usize,
}

impl PostgresJobQueue {
    pub fn connect(dsn: &str) -> Result<Self, StorageError> {
        Self::connect_with_pending_limit(dsn, crate::DEFAULT_MAX_PENDING_JOBS)
    }

    pub fn connect_with_pending_limit(
        dsn: &str,
        max_pending_jobs: usize,
    ) -> Result<Self, StorageError> {
        if max_pending_jobs == 0 || max_pending_jobs > crate::DEFAULT_MAX_PENDING_JOBS {
            return Err(StorageError::Conflict(format!(
                "JobQueue max_pending_jobs 必须在 1..={} 内",
                crate::DEFAULT_MAX_PENDING_JOBS
            )));
        }
        Ok(Self {
            storage: PostgresStorage::connect(dsn)?,
            max_pending_jobs,
        })
    }

    pub fn connect_with_pool_size(dsn: &str, pool_size: usize) -> Result<Self, StorageError> {
        Self::connect_with_pool_size_and_pending_limit(
            dsn,
            pool_size,
            crate::DEFAULT_MAX_PENDING_JOBS,
        )
    }

    pub fn connect_with_pool_size_and_pending_limit(
        dsn: &str,
        pool_size: usize,
        max_pending_jobs: usize,
    ) -> Result<Self, StorageError> {
        if max_pending_jobs == 0 || max_pending_jobs > crate::DEFAULT_MAX_PENDING_JOBS {
            return Err(StorageError::Conflict(format!(
                "JobQueue max_pending_jobs 必须在 1..={} 内",
                crate::DEFAULT_MAX_PENDING_JOBS
            )));
        }
        Ok(Self {
            storage: PostgresStorage::connect_with_pool_size(dsn, pool_size)?,
            max_pending_jobs,
        })
    }

    pub fn enqueue(
        &self,
        job: JobSpec,
        run: JobRun,
        enqueued_ts: u64,
    ) -> Result<PathBuf, StorageError> {
        let envelope = QueuedJob {
            job,
            run,
            enqueued_ts,
        };
        self.validate_enqueue_job_request(&envelope)?;
        let run_id = u64_text(envelope.run.run_id);
        let json = serde_json::to_string(&envelope)
            .map_err(|error| StorageError::Io(format!("任务序列化失败: {error}")))?;
        let mut client = self.storage.lock_client()?;
        let mut transaction = client.transaction().map_err(pg_error)?;
        lock_transaction(&mut transaction, QUEUE_LOCK_KEY + 2)?;
        let existing: Option<String> = transaction
            .query_opt(
                "SELECT envelope_json FROM qx_jobs WHERE run_id = $1 AND done = FALSE",
                &[&run_id],
            )
            .map_err(pg_error)?
            .map(|row| row.get(0));
        if let Some(existing) = existing {
            let old: QueuedJob = serde_json::from_str(&existing)
                .map_err(|error| StorageError::Io(format!("任务 JSON 非法: {error}")))?;
            self.validate_existing_job(&old, &envelope)?;
            transaction.commit().map_err(pg_error)?;
            return Ok(marker_path("jobs", envelope.run.run_id));
        }
        let pending_count: i64 = transaction
            .query_one("SELECT COUNT(*) FROM qx_jobs WHERE done = FALSE", &[])
            .map_err(pg_error)?
            .get(0);
        if pending_count as usize >= self.max_pending_jobs {
            return Err(StorageError::Conflict(format!(
                "JobQueue pending capacity reached: {pending_count}/{}",
                self.max_pending_jobs
            )));
        }
        transaction
            .execute(
                "INSERT INTO qx_jobs(run_id, envelope_json, done) VALUES ($1, $2, FALSE)",
                &[&run_id, &json],
            )
            .map_err(pg_error)?;
        transaction.commit().map_err(pg_error)?;
        Ok(marker_path("jobs", envelope.run.run_id))
    }

    pub fn available(&self, now: u64) -> Result<Vec<QueuedJob>, StorageError> {
        let mut client = self.storage.lock_client()?;
        let rows = client
            .query(
                "SELECT j.envelope_json, l.expires_ts
                 FROM qx_jobs j LEFT JOIN qx_job_leases l ON l.run_id = j.run_id
                 WHERE j.done = FALSE ORDER BY j.run_id::numeric",
                &[],
            )
            .map_err(pg_error)?;
        let mut jobs = Vec::new();
        for row in rows {
            let expires: Option<String> = row.get(1);
            if expires
                .as_deref()
                .map(|value| parse_u64(value, "expires_ts"))
                .transpose()?
                .is_some_and(|value| value > now)
            {
                continue;
            }
            let job: QueuedJob = serde_json::from_str(row.get(0))
                .map_err(|error| StorageError::Io(format!("任务 JSON 非法: {error}")))?;
            job.validate()?;
            jobs.push(job);
        }
        jobs.sort_by(crate::job_queue::compare_queued_job_order);
        Ok(jobs)
    }

    pub fn available_for_owner(
        &self,
        now: u64,
        worker_id: &str,
        limit: usize,
    ) -> Result<Vec<QueuedJob>, StorageError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let limit = limit.min(i64::MAX as usize) as i64;
        let mut client = self.storage.lock_client()?;
        let rows = client
            .query(
                "SELECT j.envelope_json
                 FROM qx_jobs j LEFT JOIN qx_job_leases l ON l.run_id = j.run_id
                 WHERE j.done = FALSE
                   AND (l.expires_ts IS NULL OR l.expires_ts::numeric <= $1::text::numeric)
                   AND ((j.envelope_json::jsonb #>> '{job,owner}') = $2
                        OR (j.envelope_json::jsonb #>> '{job,owner}') = '*')
                 ORDER BY (j.envelope_json::jsonb #>> '{run,trading_day}'), j.run_id::numeric
                 LIMIT $3",
                &[&u64_text(now), &worker_id, &limit],
            )
            .map_err(pg_error)?;
        let mut jobs = Vec::with_capacity(rows.len());
        for row in rows {
            let job: QueuedJob = serde_json::from_str(row.get(0))
                .map_err(|error| StorageError::Io(format!("任务 JSON 非法: {error}")))?;
            job.validate()?;
            jobs.push(job);
        }
        Ok(jobs)
    }

    pub fn claim(
        &self,
        run_id: u64,
        worker: &str,
        now: u64,
        lease_seconds: u64,
    ) -> Result<JobLease, StorageError> {
        self.validate_claim_job_request(worker, lease_seconds)?;
        let run_id_text = u64_text(run_id);
        let mut client = self.storage.lock_client()?;
        let mut transaction = client.transaction().map_err(pg_error)?;
        lock_transaction(&mut transaction, QUEUE_LOCK_KEY + 2)?;
        let exists = transaction
            .query_opt(
                "SELECT run_id FROM qx_jobs WHERE run_id = $1 AND done = FALSE",
                &[&run_id_text],
            )
            .map_err(pg_error)?
            .is_some();
        if !exists {
            return Err(StorageError::NotFound(format!("run_id {run_id}")));
        }
        let current: Option<(String, String, String)> = transaction
            .query_opt(
                "SELECT owner, expires_ts, fencing_token
                 FROM qx_job_leases WHERE run_id = $1 FOR UPDATE",
                &[&run_id_text],
            )
            .map_err(pg_error)?
            .map(|row| (row.get(0), row.get(1), row.get(2)));
        let current = current
            .map(|(current_owner, expires, token)| {
                Ok(super::lease_rules::LeaseSnapshot {
                    owner: current_owner,
                    expires_ts: parse_u64(&expires, "expires_ts")?,
                    fencing_token: parse_u64(&token, "fencing_token")?,
                })
            })
            .transpose()?;
        let fencing_token =
            super::lease_rules::claim_fencing_token(current.as_ref(), worker, now, run_id)?;
        let expires_ts = now.saturating_add(lease_seconds);
        let expires_text = u64_text(expires_ts);
        let token_text = u64_text(fencing_token);
        transaction
            .execute(
                "INSERT INTO qx_job_leases(run_id, owner, expires_ts, fencing_token)
                 VALUES ($1, $2, $3, $4)
                 ON CONFLICT(run_id) DO UPDATE SET owner = EXCLUDED.owner,
                     expires_ts = EXCLUDED.expires_ts, fencing_token = EXCLUDED.fencing_token",
                &[&run_id_text, &worker, &expires_text, &token_text],
            )
            .map_err(pg_error)?;
        transaction.commit().map_err(pg_error)?;
        Ok(JobLease {
            run_id,
            owner: worker.into(),
            expires_ts,
            fencing_token,
        })
    }

    pub fn ack_at(
        &self,
        run_id: u64,
        worker: &str,
        fencing_token: u64,
        now: u64,
    ) -> Result<PathBuf, StorageError> {
        let run_id_text = u64_text(run_id);
        let mut client = self.storage.lock_client()?;
        let mut transaction = client.transaction().map_err(pg_error)?;
        lock_transaction(&mut transaction, QUEUE_LOCK_KEY + 2)?;
        let lease_row = transaction
            .query_opt(
                "SELECT owner, expires_ts, fencing_token
                 FROM qx_job_leases WHERE run_id = $1 FOR UPDATE",
                &[&run_id_text],
            )
            .map_err(pg_error)?
            .ok_or_else(|| StorageError::NotFound(format!("run_id {run_id} 租约")))?;
        let lease: (String, String, String) =
            (lease_row.get(0), lease_row.get(1), lease_row.get(2));
        let expires = parse_u64(&lease.1, "expires_ts")?;
        let token = parse_u64(&lease.2, "fencing_token")?;
        if lease.0 != worker || token != fencing_token {
            return Err(StorageError::Unauthorized(format!(
                "worker {} 的任务租约 fencing token 无效",
                worker
            )));
        }
        if expires <= now {
            return Err(StorageError::LeaseExpired { run_id });
        }
        let updated = transaction
            .execute(
                "UPDATE qx_jobs SET done = TRUE WHERE run_id = $1 AND done = FALSE",
                &[&run_id_text],
            )
            .map_err(pg_error)?;
        if updated != 1 {
            return Err(StorageError::NotFound(format!("run_id {run_id}")));
        }
        transaction
            .execute(
                "DELETE FROM qx_job_leases WHERE run_id = $1",
                &[&run_id_text],
            )
            .map_err(pg_error)?;
        transaction.commit().map_err(pg_error)?;
        Ok(marker_path("jobs", run_id))
    }

    pub fn recover_expired(&self, now: u64) -> Result<Vec<u64>, StorageError> {
        let now = u64_text(now);
        let mut client = self.storage.lock_client()?;
        let rows = client
            .query(
                "SELECT run_id FROM qx_job_leases
                 WHERE expires_ts::numeric <= $1::text::numeric ORDER BY run_id::numeric",
                &[&now],
            )
            .map_err(pg_error)?;
        rows.into_iter()
            .map(|row| parse_u64(row.get(0), "run_id"))
            .collect()
    }
}

impl JobQueueBackend for PostgresJobQueue {
    fn enqueue_job(
        &self,
        job: JobSpec,
        run: JobRun,
        enqueued_ts: u64,
    ) -> Result<PathBuf, StorageError> {
        self.enqueue(job, run, enqueued_ts)
    }

    fn available_jobs(&self, now: u64) -> Result<Vec<QueuedJob>, StorageError> {
        self.available(now)
    }

    fn available_jobs_for_owner(
        &self,
        now: u64,
        worker_id: &str,
        limit: usize,
    ) -> Result<Vec<QueuedJob>, StorageError> {
        self.available_for_owner(now, worker_id, limit)
    }

    fn claim_job(
        &self,
        run_id: u64,
        worker: &str,
        now: u64,
        lease_seconds: u64,
    ) -> Result<JobLease, StorageError> {
        self.claim(run_id, worker, now, lease_seconds)
    }

    fn ack_job_at(
        &self,
        run_id: u64,
        worker: &str,
        fencing_token: u64,
        now: u64,
    ) -> Result<PathBuf, StorageError> {
        self.ack_at(run_id, worker, fencing_token, now)
    }

    fn recover_expired_leases(&self, now: u64) -> Result<Vec<u64>, StorageError> {
        self.recover_expired(now)
    }
}

#[cfg(test)]
#[path = "postgres/schema_migrations.rs"]
mod schema_migrations;
