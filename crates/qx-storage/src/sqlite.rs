//! SQLite 持久化后端。
//!
//! 该模块把文件后端已经验证过的审计链、幂等键、租约和 fencing token
//! 语义搬到事务数据库中。它不改变上层 trait，也不把 SQLite 类型泄漏到
//! Kernel 或调度器；生产环境可以在同一 trait 上替换为 PostgreSQL/MQ 实现。

use super::consumer_cursor::validate_consumer_cursor_advance_with_message;
use super::{
    audit_entry_hash, audit_sync_prefix_len, validate_audit_chain, AuditEntry, ConsumerCheckpoint,
    ConsumerProjection, ConsumerStateStore, ControlCommandLease, ControlCommandQueueBackend,
    DeadLetterRecord, EventLogStore, JobLease, JobQueueBackend, OutboxEvent, OutboxLease,
    OutboxStore, QueuedControlCommand, QueuedJob, StorageError, TransactionalConsumerStateStore,
};
use super::{validate_event_log, validate_event_log_name};
use qx_control::{AuditRecord, ControlCommand, ControlPlane};
use qx_core::{Event, EventLog, QxResult};
use qx_protocol::{AccountSnapshot, ProtocolError, SnapshotStore};
use qx_scheduler::{JobRun, JobSpec};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[path = "sqlite/dedup.rs"]
mod dedup;
use dedup::{validate_event_log_dedup_keys, validate_event_log_dedup_tail};
#[path = "sqlite/manifest.rs"]
mod manifest;
use manifest::{read_event_log_state, write_event_log_state, EventLogManifestDigest};

fn db_string(value: u64) -> String {
    value.to_string()
}

fn parse_db_u64(value: &str, field: &str) -> Result<u64, StorageError> {
    value
        .parse::<u64>()
        .map_err(|error| StorageError::Io(format!("SQLite {field} 非法: {error}")))
}

fn map_sqlite(error: rusqlite::Error) -> StorageError {
    StorageError::Io(format!("SQLite: {error}"))
}

fn parse_sqlite_u64(value: &str) -> Result<u64, rusqlite::Error> {
    value
        .parse::<u64>()
        .map_err(|_| rusqlite::Error::InvalidQuery)
}

/// 读回侧的 u32 范围检查。原先写的是 `as u32`，会把越界值静默截断：手工改库把
/// `attempts` 或 `schema_version` 写成超过 `u32::MAX`（或负值）会回绕成一个看起来
/// 正常的小值——前者被误判成「仍在正常重试」，后者被误判成「更老的 schema」，
/// 读侧可能按错的格式解 payload。写侧本身有上界（`LEAST(attempts + 1, 4294967295)`），
/// 正常链路碰不到；这里只在越界时拒读该行，而不是给一个错值。
fn parse_sqlite_u32(value: &str) -> Result<u32, rusqlite::Error> {
    let raw = value
        .parse::<u64>()
        .map_err(|_| rusqlite::Error::InvalidQuery)?;
    u32::try_from(raw).map_err(|_| rusqlite::Error::InvalidQuery)
}

fn open(path: &Path) -> Result<Connection, StorageError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| StorageError::Io(error.to_string()))?;
    }
    let mut connection = Connection::open(path).map_err(map_sqlite)?;
    connection
        .execute_batch("PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;")
        .map_err(map_sqlite)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(map_sqlite)?;
    let has_existing_schema_tables: bool = transaction
        .query_row(
            "SELECT EXISTS (
                 SELECT 1 FROM sqlite_master
                 WHERE type = 'table'
                   AND name NOT LIKE 'sqlite_%'
                   AND name <> 'qx_schema_migrations'
             )",
            [],
            |row| row.get(0),
        )
        .map_err(map_sqlite)?;
    transaction
        .execute_batch(super::schema_migrations::CREATE_SCHEMA_MIGRATIONS_SQL)
        .map_err(map_sqlite)?;
    let mut versions = {
        let mut statement = transaction
            .prepare("SELECT version FROM qx_schema_migrations ORDER BY version")
            .map_err(map_sqlite)?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(map_sqlite)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(map_sqlite)?
    };
    let pending =
        super::schema_migrations::pending_schema_versions(&versions, has_existing_schema_tables)?;
    for version in pending {
        match version {
            "1" => transaction
                .execute_batch(super::schema_migrations::SQLITE_V1_SCHEMA)
                .map_err(map_sqlite)?,
            "2" => transaction
                .execute_batch(super::schema_migrations::SQLITE_V2_SCHEMA)
                .map_err(map_sqlite)?,
            "3" => transaction
                .execute_batch(super::schema_migrations::SQLITE_V3_SCHEMA)
                .map_err(map_sqlite)?,
            "4" => transaction
                .execute_batch(super::schema_migrations::SQLITE_V4_SCHEMA)
                .map_err(map_sqlite)?,
            "5" => transaction
                .execute_batch(super::schema_migrations::SQLITE_V5_SCHEMA)
                .map_err(map_sqlite)?,
            _ => unreachable!("migration plan only contains known schema versions"),
        }
        transaction
            .execute(
                "INSERT INTO qx_schema_migrations(version, applied_ts) VALUES (?1, '0')",
                params![version],
            )
            .map_err(map_sqlite)?;
        versions.push(version.into());
    }
    super::schema_migrations::validate_schema_versions(&versions)?;
    transaction.commit().map_err(map_sqlite)?;
    Ok(connection)
}

/// Explicitly adopt an unversioned SQLite database whose schema exactly matches this crate's
/// known v1 or v2 migrations. The caller must take a backup first; unknown objects or any schema
/// drift are rejected without writing the migration ledger.
pub fn adopt_legacy_sqlite_schema(path: impl AsRef<Path>) -> Result<u32, StorageError> {
    let path = path.as_ref();
    if !path.is_file() {
        return Err(StorageError::Conflict(
            "SQLite 历史数据库文件不存在；显式认领不会创建新数据库".into(),
        ));
    }
    let mut connection = Connection::open(path).map_err(map_sqlite)?;
    connection
        .execute_batch("PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;")
        .map_err(map_sqlite)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(map_sqlite)?;
    let ledger_exists: bool = transaction
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type='table' AND name='qx_schema_migrations')",
            [],
            |row| row.get(0),
        )
        .map_err(map_sqlite)?;
    if ledger_exists {
        return Err(StorageError::Conflict(
            "SQLite schema 已有迁移台账，不适用历史 schema 认领".into(),
        ));
    }
    let actual = {
        let mut statement = transaction
            .prepare(
                "SELECT type, name, sql FROM sqlite_master
                 WHERE name NOT LIKE 'sqlite_%' AND sql IS NOT NULL
                 ORDER BY type, name",
            )
            .map_err(map_sqlite)?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(map_sqlite)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(map_sqlite)?
            .into_iter()
            .map(|(kind, name, sql)| ((kind, name), normalize_schema_sql(&sql)))
            .collect::<BTreeMap<_, _>>()
    };
    let legacy_version = [
        (
            1,
            expected_sqlite_schema(super::schema_migrations::SQLITE_V1_SCHEMA, ""),
        ),
        (
            2,
            expected_sqlite_schema(
                super::schema_migrations::SQLITE_V1_SCHEMA,
                super::schema_migrations::SQLITE_V2_SCHEMA,
            ),
        ),
    ]
    .into_iter()
    .find_map(|(version, expected)| (actual == expected).then_some(version))
    .ok_or_else(|| {
        StorageError::Conflict(
            "SQLite schema 与已知 v1/v2 不完全一致；未写入迁移台账，请人工迁移或恢复备份".into(),
        )
    })?;
    transaction
        .execute_batch(super::schema_migrations::CREATE_SCHEMA_MIGRATIONS_SQL)
        .map_err(map_sqlite)?;
    transaction
        .execute(
            "INSERT INTO qx_schema_migrations(version, applied_ts) VALUES ('1', 'manual-adoption')",
            [],
        )
        .map_err(map_sqlite)?;
    if legacy_version == 2 {
        transaction
            .execute(
                "INSERT INTO qx_schema_migrations(version, applied_ts) VALUES ('2', 'manual-adoption')",
                [],
            )
            .map_err(map_sqlite)?;
    }
    transaction.commit().map_err(map_sqlite)?;
    Ok(legacy_version)
}

fn expected_sqlite_schema(v1: &str, v2: &str) -> BTreeMap<(String, String), String> {
    v1.split(';')
        .chain(v2.split(';'))
        .filter_map(|statement| {
            let tokens = statement.split_whitespace().collect::<Vec<_>>();
            if tokens.len() < 3 || !tokens[0].eq_ignore_ascii_case("CREATE") {
                return None;
            }
            let kind_index = if tokens[1].eq_ignore_ascii_case("UNIQUE") {
                2
            } else {
                1
            };
            let kind = tokens.get(kind_index)?.to_ascii_lowercase();
            let mut name_index = kind_index + 1;
            if tokens
                .get(name_index)
                .is_some_and(|token| token.eq_ignore_ascii_case("IF"))
            {
                name_index += 3;
            }
            let name = tokens.get(name_index)?;
            Some((
                (kind, name.to_ascii_lowercase()),
                normalize_schema_sql(statement),
            ))
        })
        .collect()
}

fn normalize_schema_sql(sql: &str) -> String {
    sql.split_whitespace()
        .collect::<String>()
        .to_ascii_lowercase()
        .replace("ifnotexists", "")
        .trim_end_matches(';')
        .to_string()
}

#[derive(Clone, Debug)]
pub struct SqliteAuditStore {
    path: PathBuf,
}

#[derive(Clone, Debug)]
pub struct SqliteSnapshotStore {
    path: PathBuf,
}

#[derive(Clone, Debug)]
pub struct SqliteControlStore {
    path: PathBuf,
}

#[derive(Clone, Debug)]
pub struct SqliteControlCommandQueue {
    path: PathBuf,
}

#[derive(Clone, Debug)]
pub struct SqliteOutboxStore {
    path: PathBuf,
}

#[derive(Clone, Debug)]
pub struct SqliteConsumerStateStore {
    path: PathBuf,
}

/// SQLite 事务 EventLog：append-only 行存 + manifest 摘要校验。
#[derive(Clone, Debug)]
pub struct SqliteEventLogStore {
    path: PathBuf,
}

impl SqliteConsumerStateStore {
    pub fn new(path: impl Into<PathBuf>) -> Result<Self, StorageError> {
        let store = Self { path: path.into() };
        let _ = open(&store.path)?;
        Ok(store)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl ConsumerStateStore for SqliteConsumerStateStore {
    fn load_checkpoint(
        &self,
        group_id: &str,
        topic: &str,
        partition_key: &str,
    ) -> Result<Option<ConsumerCheckpoint>, StorageError> {
        self.validate_load_checkpoint_request(group_id, topic, partition_key)?;
        let connection = open(&self.path)?;
        connection
            .query_row(
                "SELECT offset, event_id, updated_ts FROM qx_consumer_checkpoints
                 WHERE group_id = ?1 AND topic = ?2 AND partition_key = ?3",
                params![group_id, topic, partition_key],
                |row| {
                    Ok(ConsumerCheckpoint {
                        group_id: group_id.into(),
                        topic: topic.into(),
                        partition_key: partition_key.into(),
                        offset: parse_sqlite_u64(&row.get::<_, String>(0)?)?,
                        event_id: row.get(1)?,
                        updated_ts: parse_sqlite_u64(&row.get::<_, String>(2)?)?,
                    })
                },
            )
            .optional()
            .map_err(map_sqlite)
    }

    fn is_processed(&self, group_id: &str, event_id: &str) -> Result<bool, StorageError> {
        self.validate_is_processed_request(group_id, event_id)?;
        let connection = open(&self.path)?;
        connection
            .query_row(
                "SELECT 1 FROM qx_consumer_processed WHERE group_id = ?1 AND event_id = ?2",
                params![group_id, event_id],
                |_| Ok(()),
            )
            .optional()
            .map(|value| value.is_some())
            .map_err(map_sqlite)
    }

    fn commit_processed(&self, checkpoint: ConsumerCheckpoint) -> Result<(), StorageError> {
        self.validate_commit_processed_request(&checkpoint)?;
        let mut connection = open(&self.path)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let inserted = transaction
            .execute(
                "INSERT OR IGNORE INTO qx_consumer_processed(group_id, event_id)
                 VALUES (?1, ?2)",
                params![checkpoint.group_id, checkpoint.event_id],
            )
            .map_err(map_sqlite)?;
        if inserted == 0 {
            transaction.commit().map_err(map_sqlite)?;
            return Ok(());
        }
        let previous: Option<(String, String)> = transaction
            .query_row(
                "SELECT offset, event_id FROM qx_consumer_checkpoints
                 WHERE group_id = ?1 AND topic = ?2 AND partition_key = ?3",
                params![
                    checkpoint.group_id,
                    checkpoint.topic,
                    checkpoint.partition_key
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(map_sqlite)?;
        if let Some((offset, event_id)) = previous {
            let previous_offset = parse_db_u64(&offset, "consumer.offset")?;
            validate_consumer_cursor_advance_with_message(
                previous_offset,
                &event_id,
                checkpoint.offset,
                &checkpoint.event_id,
                "consumer checkpoint 顺序或 event_id 非法",
            )?;
        }
        transaction
            .execute(
                "INSERT INTO qx_consumer_checkpoints
                 (group_id, topic, partition_key, offset, event_id, updated_ts)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(group_id, topic, partition_key) DO UPDATE SET
                   offset = excluded.offset, event_id = excluded.event_id,
                   updated_ts = excluded.updated_ts",
                params![
                    checkpoint.group_id,
                    checkpoint.topic,
                    checkpoint.partition_key,
                    db_string(checkpoint.offset),
                    checkpoint.event_id,
                    db_string(checkpoint.updated_ts),
                ],
            )
            .map_err(map_sqlite)?;
        transaction.commit().map_err(map_sqlite)
    }

    fn append_dead_letter(&self, record: DeadLetterRecord) -> Result<(), StorageError> {
        self.validate_append_dead_letter_request(&record)?;
        let connection = open(&self.path)?;
        connection
            .execute(
                "INSERT OR IGNORE INTO qx_consumer_dead_letters
                 (group_id, event_id, attempts, record_json) VALUES (?1, ?2, ?3, ?4)",
                params![
                    record.group_id,
                    record.event_id,
                    record.attempts as i64,
                    serde_json::to_string(&record)
                        .map_err(|error| StorageError::Io(error.to_string()))?,
                ],
            )
            .map_err(map_sqlite)?;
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
        let connection = open(&self.path)?;
        let sql = format!(
            "SELECT record_json FROM qx_consumer_dead_letters
             WHERE group_id = ?1 ORDER BY {} LIMIT ?2",
            crate::consumer_state_store::DEAD_LETTER_ORDER_BY,
        );
        let mut statement = connection.prepare(&sql).map_err(map_sqlite)?;
        let rows = statement
            .query_map(params![group_id, limit], |row| row.get::<_, String>(0))
            .map_err(map_sqlite)?;
        rows.map(|row| {
            let content = row.map_err(map_sqlite)?;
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
        let connection = open(&self.path)?;
        let sql = format!(
            "SELECT record_json FROM qx_consumer_dead_letters
             WHERE group_id = ?1 AND event_id = ?2 ORDER BY {} LIMIT ?3",
            crate::consumer_state_store::DEAD_LETTER_LATEST_ATTEMPT_ORDER_BY,
        );
        let mut statement = connection.prepare(&sql).map_err(map_sqlite)?;
        let rows = statement
            .query_map(params![group_id, event_id, limit], |row| {
                row.get::<_, String>(0)
            })
            .map_err(map_sqlite)?;
        rows.map(|row| {
            let content = row.map_err(map_sqlite)?;
            serde_json::from_str(&content)
                .map_err(|error| StorageError::Io(format!("死信记录解析失败: {error}")))
        })
        .collect()
    }
}

impl TransactionalConsumerStateStore for SqliteConsumerStateStore {
    fn commit_processed_with_projection(
        &self,
        checkpoint: ConsumerCheckpoint,
        projection: ConsumerProjection,
    ) -> Result<(), StorageError> {
        self.validate_commit_processed_with_projection_request(&checkpoint, &projection)?;
        let mut connection = open(&self.path)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let inserted = transaction
            .execute(
                "INSERT OR IGNORE INTO qx_consumer_processed(group_id, event_id)
                 VALUES (?1, ?2)",
                params![checkpoint.group_id, checkpoint.event_id],
            )
            .map_err(map_sqlite)?;
        if inserted == 0 {
            transaction.commit().map_err(map_sqlite)?;
            return Ok(());
        }
        let previous: Option<(String, String)> = transaction
            .query_row(
                "SELECT offset, event_id FROM qx_consumer_checkpoints
                 WHERE group_id = ?1 AND topic = ?2 AND partition_key = ?3",
                params![
                    checkpoint.group_id,
                    checkpoint.topic,
                    checkpoint.partition_key
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(map_sqlite)?;
        if let Some((offset, event_id)) = previous {
            let previous_offset = parse_db_u64(&offset, "consumer.offset")?;
            validate_consumer_cursor_advance_with_message(
                previous_offset,
                &event_id,
                checkpoint.offset,
                &checkpoint.event_id,
                "consumer checkpoint 顺序或 event_id 非法",
            )?;
        }
        let previous_projection: Option<(String, String)> = transaction
            .query_row(
                "SELECT offset, event_id FROM qx_consumer_projections
                 WHERE group_id = ?1 AND projection_key = ?2",
                params![projection.group_id, projection.projection_key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(map_sqlite)?;
        if let Some((offset, event_id)) = previous_projection {
            let previous_offset = parse_db_u64(&offset, "consumer.projection.offset")?;
            validate_consumer_cursor_advance_with_message(
                previous_offset,
                &event_id,
                projection.offset,
                &projection.event_id,
                "consumer projection 顺序或 event_id 非法",
            )?;
        }
        transaction
            .execute(
                "INSERT INTO qx_consumer_projections
                 (group_id, projection_key, topic, partition_key, offset, event_id, payload, updated_ts)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(group_id, projection_key) DO UPDATE SET
                   topic = excluded.topic, partition_key = excluded.partition_key,
                   offset = excluded.offset, event_id = excluded.event_id,
                   payload = excluded.payload, updated_ts = excluded.updated_ts",
                params![
                    projection.group_id,
                    projection.projection_key,
                    projection.topic,
                    projection.partition_key,
                    db_string(projection.offset),
                    projection.event_id,
                    projection.payload,
                    db_string(projection.updated_ts),
                ],
            )
            .map_err(map_sqlite)?;
        transaction
            .execute(
                "INSERT INTO qx_consumer_checkpoints
                 (group_id, topic, partition_key, offset, event_id, updated_ts)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(group_id, topic, partition_key) DO UPDATE SET
                   offset = excluded.offset, event_id = excluded.event_id,
                   updated_ts = excluded.updated_ts",
                params![
                    checkpoint.group_id,
                    checkpoint.topic,
                    checkpoint.partition_key,
                    db_string(checkpoint.offset),
                    checkpoint.event_id,
                    db_string(checkpoint.updated_ts),
                ],
            )
            .map_err(map_sqlite)?;
        transaction.commit().map_err(map_sqlite)
    }

    fn append_dead_letter_and_commit(
        &self,
        record: DeadLetterRecord,
        checkpoint: ConsumerCheckpoint,
    ) -> Result<(), StorageError> {
        self.validate_append_dead_letter_and_commit_request(&record, &checkpoint)?;
        let content =
            serde_json::to_string(&record).map_err(|error| StorageError::Io(error.to_string()))?;
        let mut connection = open(&self.path)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let inserted = transaction
            .execute(
                "INSERT OR IGNORE INTO qx_consumer_processed(group_id, event_id)
                 VALUES (?1, ?2)",
                params![checkpoint.group_id, checkpoint.event_id],
            )
            .map_err(map_sqlite)?;
        if inserted == 0 {
            transaction.commit().map_err(map_sqlite)?;
            return Ok(());
        }
        let previous: Option<(String, String)> = transaction
            .query_row(
                "SELECT offset, event_id FROM qx_consumer_checkpoints
                 WHERE group_id = ?1 AND topic = ?2 AND partition_key = ?3",
                params![
                    checkpoint.group_id,
                    checkpoint.topic,
                    checkpoint.partition_key
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(map_sqlite)?;
        if let Some((offset, event_id)) = previous {
            let previous_offset = parse_db_u64(&offset, "consumer.offset")?;
            validate_consumer_cursor_advance_with_message(
                previous_offset,
                &event_id,
                checkpoint.offset,
                &checkpoint.event_id,
                "consumer checkpoint 顺序或 event_id 非法",
            )?;
        }
        transaction
            .execute(
                "INSERT OR IGNORE INTO qx_consumer_dead_letters
                 (group_id, event_id, attempts, record_json) VALUES (?1, ?2, ?3, ?4)",
                params![
                    record.group_id,
                    record.event_id,
                    record.attempts as i64,
                    content,
                ],
            )
            .map_err(map_sqlite)?;
        transaction
            .execute(
                "INSERT INTO qx_consumer_checkpoints
                 (group_id, topic, partition_key, offset, event_id, updated_ts)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(group_id, topic, partition_key) DO UPDATE SET
                   offset = excluded.offset, event_id = excluded.event_id,
                   updated_ts = excluded.updated_ts",
                params![
                    checkpoint.group_id,
                    checkpoint.topic,
                    checkpoint.partition_key,
                    db_string(checkpoint.offset),
                    checkpoint.event_id,
                    db_string(checkpoint.updated_ts),
                ],
            )
            .map_err(map_sqlite)?;
        transaction.commit().map_err(map_sqlite)
    }

    fn load_projection(
        &self,
        group_id: &str,
        projection_key: &str,
    ) -> Result<Option<ConsumerProjection>, StorageError> {
        self.validate_load_projection_request(group_id, projection_key)?;
        let connection = open(&self.path)?;
        connection
            .query_row(
                "SELECT topic, partition_key, offset, event_id, payload, updated_ts
                 FROM qx_consumer_projections
                 WHERE group_id = ?1 AND projection_key = ?2",
                params![group_id, projection_key],
                |row| {
                    Ok(ConsumerProjection {
                        group_id: group_id.into(),
                        projection_key: projection_key.into(),
                        topic: row.get(0)?,
                        partition_key: row.get(1)?,
                        offset: parse_sqlite_u64(&row.get::<_, String>(2)?)?,
                        event_id: row.get(3)?,
                        payload: row.get(4)?,
                        updated_ts: parse_sqlite_u64(&row.get::<_, String>(5)?)?,
                    })
                },
            )
            .optional()
            .map_err(map_sqlite)
    }
}

impl SqliteOutboxStore {
    pub fn new(path: impl Into<PathBuf>) -> Result<Self, StorageError> {
        let store = Self { path: path.into() };
        let _ = open(&store.path)?;
        Ok(store)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn append(&self, event: OutboxEvent) -> Result<(), StorageError> {
        self.validate_append_request(&event)?;
        let mut connection = open(&self.path)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        append_outbox_event(&transaction, &event)?;
        transaction.commit().map_err(map_sqlite)
    }

    pub fn available(&self, now: u64, limit: usize) -> Result<Vec<OutboxEvent>, StorageError> {
        let connection = open(&self.path)?;
        // 用尽投递预算的行排在最后再截页：它们仍要被运维看得见（K2 的人工出口），
        // 但不能占住页首把后面投得出去的事件挤出一页——阈值由 `?2` 绑定，SQL 里不写第二个 8。
        let sql = format!(
            "SELECT e.event_id, e.topic, e.partition_key, e.sequence, e.schema_version,
                        e.trace_id, e.payload, e.created_ts, e.attempts
                 FROM qx_outbox_events e
                 LEFT JOIN qx_outbox_leases l ON l.event_id = e.event_id
                 WHERE l.event_id IS NULL OR CAST(l.expires_ts AS INTEGER) <= CAST(?1 AS INTEGER)
                 {order_by}
                 LIMIT ?3",
            order_by = crate::outbox_page::SQLITE_OUTBOX_PAGE_ORDER_BY,
        );
        let mut statement = connection.prepare(&sql).map_err(map_sqlite)?;
        let rows = statement
            .query_map(
                params![
                    db_string(now),
                    db_string(crate::OUTBOX_MAX_ATTEMPTS as u64),
                    i64::try_from(limit).unwrap_or(i64::MAX),
                ],
                |row| {
                    Ok(OutboxEvent {
                        event_id: row.get(0)?,
                        topic: row.get(1)?,
                        partition_key: row.get(2)?,
                        sequence: parse_sqlite_u64(&row.get::<_, String>(3)?)?,
                        schema_version: u32::try_from(row.get::<_, i64>(4)?)
                            .map_err(|_| rusqlite::Error::InvalidQuery)?,
                        trace_id: row.get(5)?,
                        payload: row.get(6)?,
                        created_ts: parse_sqlite_u64(&row.get::<_, String>(7)?)?,
                        attempts: parse_sqlite_u32(&row.get::<_, String>(8)?)?,
                    })
                },
            )
            .map_err(map_sqlite)?;
        rows.map(|row| {
            let event = row.map_err(map_sqlite)?;
            event.validate()?;
            Ok(event)
        })
        .collect()
    }

    /// 不问页数、不读 payload 的停摆条数：`available` 被 `limit` 截断后，逐行数出来的
    /// parked 只是这一页的观察值，而运维要的是库里的状态量（V11 R7-d）。
    pub fn count_parked(&self) -> Result<u64, StorageError> {
        let connection = open(&self.path)?;
        let count: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM qx_outbox_events
                 WHERE CAST(attempts AS INTEGER) >= CAST(?1 AS INTEGER)",
                params![db_string(crate::OUTBOX_MAX_ATTEMPTS as u64)],
                |row| row.get(0),
            )
            .map_err(map_sqlite)?;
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
        let mut connection = open(&self.path)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let exists: Option<String> = transaction
            .query_row(
                "SELECT event_id FROM qx_outbox_events WHERE event_id = ?1",
                params![event_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(map_sqlite)?;
        if exists.is_none() {
            return Err(StorageError::NotFound(format!(
                "Outbox event_id {event_id}"
            )));
        }
        let current: Option<(String, String, String)> = transaction
            .query_row(
                "SELECT owner, expires_ts, fencing_token FROM qx_outbox_leases WHERE event_id = ?1",
                params![event_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(map_sqlite)?;
        let current = current
            .map(|(current_owner, expires, token)| {
                Ok(super::lease_rules::LeaseSnapshot {
                    owner: current_owner,
                    expires_ts: parse_db_u64(&expires, "outbox.expires_ts")?,
                    fencing_token: parse_db_u64(&token, "outbox.fencing_token")?,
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
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(event_id) DO UPDATE SET owner = excluded.owner,
                   expires_ts = excluded.expires_ts, fencing_token = excluded.fencing_token",
                params![
                    lease.event_id,
                    lease.owner,
                    db_string(lease.expires_ts),
                    db_string(lease.fencing_token),
                ],
            )
            .map_err(map_sqlite)?;
        transaction.commit().map_err(map_sqlite)?;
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
        let mut connection = open(&self.path)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let lease: (String, String, String) = transaction
            .query_row(
                "SELECT owner, expires_ts, fencing_token FROM qx_outbox_leases WHERE event_id = ?1",
                params![event_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .map_err(|error| match error {
                rusqlite::Error::QueryReturnedNoRows => {
                    StorageError::NotFound(format!("Outbox lease {event_id}"))
                }
                other => map_sqlite(other),
            })?;
        let expires_ts = parse_db_u64(&lease.1, "outbox.expires_ts")?;
        let current_token = parse_db_u64(&lease.2, "outbox.fencing_token")?;
        if lease.0 != owner || current_token != fencing_token {
            return Err(StorageError::Unauthorized(format!(
                "Outbox event_id {event_id} 的 worker 或 fencing token 无效"
            )));
        }
        if expires_ts <= now {
            return Err(StorageError::LeaseExpired { run_id: 0 });
        }
        if retry {
            // P1c（§4.9）：尝试计数与文件后端共用 `qx-core` 统一策略的递增口径
            // （`next_attempt_count`，u32 饱和），不再由各后端就地推导算术；
            // 事件行缺失时保持旧 UPDATE 的 0 行影响语义（静默跳过）。
            let current: Option<String> = transaction
                .query_row(
                    "SELECT attempts FROM qx_outbox_events WHERE event_id = ?1",
                    params![event_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(map_sqlite)?;
            if let Some(raw) = current {
                let attempts = parse_sqlite_u32(&raw).map_err(map_sqlite)?;
                let next = qx_core::retry::RetryPolicy::next_attempt_count(attempts);
                transaction
                    .execute(
                        "UPDATE qx_outbox_events SET attempts = ?2 WHERE event_id = ?1",
                        params![event_id, db_string(next as u64)],
                    )
                    .map_err(map_sqlite)?;
            }
        } else {
            transaction
                .execute(
                    "DELETE FROM qx_outbox_events WHERE event_id = ?1",
                    params![event_id],
                )
                .map_err(map_sqlite)?;
        }
        transaction
            .execute(
                "DELETE FROM qx_outbox_leases WHERE event_id = ?1",
                params![event_id],
            )
            .map_err(map_sqlite)?;
        transaction.commit().map_err(map_sqlite)
    }
}

/// 在调用方事务中幂等追加一条 Outbox 事实。
///
/// `event_id` 主键就是重试幂等键；同一 `event_id` 携带不同事实时按冲突处理，
/// 与 `SqliteOutboxStore::append` 和 PostgreSQL 的 `append_outbox_in_transaction`
/// 保持同一条语义。调用方必须先 `event.validate()`。
fn append_outbox_event(connection: &Connection, event: &OutboxEvent) -> Result<(), StorageError> {
    let existing: Option<OutboxEvent> = connection
        .query_row(
            "SELECT topic, partition_key, sequence, schema_version, trace_id, payload, created_ts, attempts
             FROM qx_outbox_events WHERE event_id = ?1",
            params![event.event_id],
            |row| {
                Ok(OutboxEvent {
                    event_id: event.event_id.clone(),
                    topic: row.get(0)?,
                    partition_key: row.get(1)?,
                    sequence: parse_sqlite_u64(&row.get::<_, String>(2)?)?,
                    schema_version: u32::try_from(row.get::<_, i64>(3)?)
                        .map_err(|_| rusqlite::Error::InvalidQuery)?,
                    trace_id: row.get(4)?,
                    payload: row.get(5)?,
                    created_ts: parse_sqlite_u64(&row.get::<_, String>(6)?)?,
                    attempts: parse_sqlite_u64(&row.get::<_, String>(7)?)? as u32,
                })
            },
        )
        .optional()
        .map_err(map_sqlite)?;
    if let Some(existing) = existing {
        <SqliteOutboxStore as OutboxStore>::validate_existing_event(&existing, event)?;
        return Ok(());
    }
    connection
        .execute(
            "INSERT INTO qx_outbox_events
             (event_id, topic, partition_key, sequence, schema_version, trace_id, payload, created_ts, attempts)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                event.event_id,
                event.topic,
                event.partition_key,
                db_string(event.sequence),
                event.schema_version as i64,
                event.trace_id,
                event.payload,
                db_string(event.created_ts),
                db_string(event.attempts as u64),
            ],
        )
        .map_err(map_sqlite)?;
    Ok(())
}

impl OutboxStore for SqliteOutboxStore {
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

impl SqliteSnapshotStore {
    pub fn new(path: impl Into<PathBuf>) -> Result<Self, StorageError> {
        let store = Self { path: path.into() };
        let connection = open(&store.path)?;
        connection
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS qx_snapshots (
                    snapshot_id TEXT NOT NULL,
                    state_hash TEXT NOT NULL,
                    content TEXT NOT NULL,
                    PRIMARY KEY(snapshot_id, state_hash)
                );",
            )
            .map_err(map_sqlite)?;
        Ok(store)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn save(&self, snapshot: &AccountSnapshot) -> Result<PathBuf, ProtocolError> {
        snapshot.validate()?;
        let mut connection = open(&self.path).map_err(storage_protocol_error)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| ProtocolError::Io(format!("SQLite: {error}")))?;
        let snapshot_id = db_string(snapshot.header.snapshot_id);
        let state_hash = db_string(snapshot.state_hash());
        let content = snapshot.to_json()?;
        let existing: Option<String> = transaction
            .query_row(
                "SELECT content FROM qx_snapshots
                 WHERE snapshot_id = ?1 AND state_hash = ?2",
                params![snapshot_id, state_hash],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| ProtocolError::Io(format!("SQLite: {error}")))?;
        if let Some(existing) = existing {
            if existing == content {
                transaction
                    .commit()
                    .map_err(|error| ProtocolError::Io(format!("SQLite: {error}")))?;
                return Ok(self.path.clone());
            }
            return Err(ProtocolError::StateHashMismatch);
        }
        transaction
            .execute(
                "INSERT INTO qx_snapshots(snapshot_id, state_hash, content)
                 VALUES (?1, ?2, ?3)",
                params![snapshot_id, state_hash, content],
            )
            .map_err(|error| ProtocolError::Io(format!("SQLite: {error}")))?;
        transaction
            .commit()
            .map_err(|error| ProtocolError::Io(format!("SQLite: {error}")))?;
        Ok(self.path.clone())
    }

    pub fn load_json(&self, snapshot_id: u64, state_hash: u64) -> Result<String, ProtocolError> {
        let connection = open(&self.path).map_err(storage_protocol_error)?;
        let content: String = connection
            .query_row(
                "SELECT content FROM qx_snapshots
                 WHERE snapshot_id = ?1 AND state_hash = ?2",
                params![db_string(snapshot_id), db_string(state_hash)],
                |row| row.get(0),
            )
            .map_err(|error| ProtocolError::Io(format!("SQLite: {error}")))?;
        let snapshot = AccountSnapshot::from_json(&content)?;
        if snapshot.header.snapshot_id != snapshot_id || snapshot.state_hash() != state_hash {
            return Err(ProtocolError::StateHashMismatch);
        }
        Ok(content)
    }
}

fn storage_protocol_error(error: StorageError) -> ProtocolError {
    ProtocolError::Io(format!("存储失败: {error:?}"))
}

impl SqliteControlStore {
    pub fn new(path: impl Into<PathBuf>) -> Result<Self, StorageError> {
        let store = Self { path: path.into() };
        let _ = open(&store.path)?;
        Ok(store)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load_if_exists(&self) -> Result<Option<ControlPlane>, StorageError> {
        let connection = open(&self.path)?;
        let content: Option<String> = connection
            .query_row(
                "SELECT content FROM qx_control_state WHERE state_id = 1",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(map_sqlite)?;
        content
            .map(|content| ControlPlane::from_json(&content).map_err(StorageError::Io))
            .transpose()
    }

    /// SQLite Immediate transaction version of the file control-state update.
    /// Business errors are returned untouched and do not commit a partial state.
    pub fn transact_control<T, E, F>(
        &self,
        update: F,
    ) -> Result<(ControlPlane, Result<T, E>), StorageError>
    where
        F: FnOnce(&mut ControlPlane) -> Result<T, E>,
    {
        let mut connection = open(&self.path)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let content: Option<String> = transaction
            .query_row(
                "SELECT content FROM qx_control_state WHERE state_id = 1",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(map_sqlite)?;
        let mut plane = match content {
            Some(content) => ControlPlane::from_json(&content).map_err(StorageError::Io)?,
            None => ControlPlane::default(),
        };
        let result = update(&mut plane);
        if result.is_ok() {
            let content = plane.to_json().map_err(StorageError::Io)?;
            transaction
                .execute(
                    "INSERT INTO qx_control_state(state_id, content)
                     VALUES (1, ?1)
                     ON CONFLICT(state_id) DO UPDATE SET content = excluded.content",
                    params![content],
                )
                .map_err(map_sqlite)?;
        }
        transaction.commit().map_err(map_sqlite)?;
        if result.is_ok() {
            // 与文件后端同一口径：控制面事务成功后，把新增的审计尾部追加进
            // `qx_audit_entries` 的哈希链。链落后于快照会被下一次事务自愈。
            SqliteAuditStore::new(&self.path)?.sync_control(&plane)?;
        }
        Ok((plane, result))
    }
}

impl SqliteControlCommandQueue {
    pub fn new(path: impl Into<PathBuf>) -> Result<Self, StorageError> {
        let queue = Self { path: path.into() };
        let _ = open(&queue.path)?;
        Ok(queue)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn enqueue(
        &self,
        command: ControlCommand,
        enqueued_ts: u64,
    ) -> Result<PathBuf, StorageError> {
        self.validate_enqueue_request(&command)?;
        let json = serde_json::to_string(&command)
            .map_err(|error| StorageError::Io(format!("控制命令序列化失败: {error}")))?;
        let mut connection = open(&self.path)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let key = db_string(command.command_id);
        let existing: Option<(String, i64)> = transaction
            .query_row(
                "SELECT command_json, done FROM qx_control_commands WHERE command_id = ?1",
                params![key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(map_sqlite)?;
        if let Some((existing, _done)) = existing {
            let existing_command: ControlCommand = serde_json::from_str(&existing)
                .map_err(|error| StorageError::Io(format!("控制命令 JSON 非法: {error}")))?;
            self.validate_existing_command(&existing_command, &command)?;
            transaction.commit().map_err(map_sqlite)?;
            return Ok(self.path.clone());
        }
        let pending_count: i64 = transaction
            .query_row(
                "SELECT COUNT(*) FROM qx_control_commands WHERE done = 0",
                [],
                |row| row.get(0),
            )
            .map_err(map_sqlite)?;
        if pending_count >= crate::DEFAULT_MAX_PENDING_CONTROL_COMMANDS as i64 {
            return Err(StorageError::Conflict(format!(
                "ControlCommandQueue pending capacity reached: {pending_count}/{}",
                crate::DEFAULT_MAX_PENDING_CONTROL_COMMANDS
            )));
        }
        transaction
            .execute(
                "INSERT INTO qx_control_commands
                 (command_id, command_json, enqueued_ts, done)
                 VALUES (?1, ?2, ?3, 0)",
                params![key, json, db_string(enqueued_ts)],
            )
            .map_err(map_sqlite)?;
        transaction.commit().map_err(map_sqlite)?;
        Ok(self.path.clone())
    }

    pub fn available(&self, now: u64) -> Result<Vec<QueuedControlCommand>, StorageError> {
        let connection = open(&self.path)?;
        let mut statement = connection
            .prepare(
                "SELECT c.command_json, c.enqueued_ts, l.expires_ts
                 FROM qx_control_commands c
                 LEFT JOIN qx_control_command_leases l ON l.command_id = c.command_id
                 WHERE c.done = 0",
            )
            .map_err(map_sqlite)?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })
            .map_err(map_sqlite)?;
        let mut commands = Vec::new();
        for row in rows {
            let (json, enqueued_ts, expires_ts) = row.map_err(map_sqlite)?;
            if expires_ts
                .as_deref()
                .map(|expires| parse_db_u64(expires, "expires_ts"))
                .transpose()?
                .map(|expires| expires > now)
                .unwrap_or(false)
            {
                continue;
            }
            let command: ControlCommand = serde_json::from_str(&json)
                .map_err(|error| StorageError::Io(format!("控制命令 JSON 非法: {error}")))?;
            command
                .validate()
                .map_err(|error| StorageError::Conflict(format!("控制命令非法: {error:?}")))?;
            commands.push(QueuedControlCommand {
                command,
                enqueued_ts: parse_db_u64(&enqueued_ts, "enqueued_ts")?,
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
        let mut connection = open(&self.path)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let key = db_string(command_id);
        let exists: Option<i64> = transaction
            .query_row(
                "SELECT done FROM qx_control_commands WHERE command_id = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()
            .map_err(map_sqlite)?;
        if exists != Some(0) {
            return Err(StorageError::NotFound(format!("command_id {command_id}")));
        }
        let current: Option<(String, String, String)> = transaction
            .query_row(
                "SELECT owner, expires_ts, fencing_token
                 FROM qx_control_command_leases WHERE command_id = ?1",
                params![key],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(map_sqlite)?;
        let current = current
            .map(|(current_owner, expires, token)| {
                Ok(super::lease_rules::LeaseSnapshot {
                    owner: current_owner,
                    expires_ts: parse_db_u64(&expires, "expires_ts")?,
                    fencing_token: parse_db_u64(&token, "fencing_token")?,
                })
            })
            .transpose()?;
        let fencing_token =
            super::lease_rules::claim_fencing_token(current.as_ref(), owner, now, command_id)?;
        let expires_ts = now.saturating_add(lease_seconds);
        transaction
            .execute(
                "INSERT INTO qx_control_command_leases
                 (command_id, owner, expires_ts, fencing_token)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(command_id) DO UPDATE SET
                    owner = excluded.owner,
                    expires_ts = excluded.expires_ts,
                    fencing_token = excluded.fencing_token",
                params![key, owner, db_string(expires_ts), db_string(fencing_token)],
            )
            .map_err(map_sqlite)?;
        transaction.commit().map_err(map_sqlite)?;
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
        let mut connection = open(&self.path)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let key = db_string(command_id);
        let lease: (String, String, String) = transaction
            .query_row(
                "SELECT owner, expires_ts, fencing_token
                 FROM qx_control_command_leases WHERE command_id = ?1",
                params![key],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .map_err(map_sqlite)?;
        let expires = parse_db_u64(&lease.1, "expires_ts")?;
        let stored_token = parse_db_u64(&lease.2, "fencing_token")?;
        if expires <= now {
            return Err(StorageError::LeaseExpired { run_id: command_id });
        }
        if lease.0 != owner || stored_token != fencing_token {
            return Err(StorageError::Unauthorized(format!(
                "worker {} 的控制命令租约 fencing token 无效",
                owner
            )));
        }
        let changed = transaction
            .execute(
                "UPDATE qx_control_commands SET done = 1 WHERE command_id = ?1 AND done = 0",
                params![key],
            )
            .map_err(map_sqlite)?;
        if changed == 0 {
            return Err(StorageError::NotFound(format!("command_id {command_id}")));
        }
        transaction
            .execute(
                "DELETE FROM qx_control_command_leases WHERE command_id = ?1",
                params![key],
            )
            .map_err(map_sqlite)?;
        transaction.commit().map_err(map_sqlite)?;
        Ok(self.path.clone())
    }
}

impl SnapshotStore for SqliteSnapshotStore {
    fn save(&self, snapshot: &AccountSnapshot) -> Result<PathBuf, ProtocolError> {
        Self::save(self, snapshot)
    }

    fn load_json(&self, snapshot_id: u64, state_hash: u64) -> Result<String, ProtocolError> {
        Self::load_json(self, snapshot_id, state_hash)
    }
}

impl SqliteAuditStore {
    pub fn new(path: impl Into<PathBuf>) -> Result<Self, StorageError> {
        let store = Self { path: path.into() };
        let _ = open(&store.path)?;
        Ok(store)
    }

    pub fn append(&self, record: AuditRecord) -> Result<PathBuf, StorageError> {
        let mut connection = open(&self.path)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let last: Option<(i64, String, String)> = transaction
            .query_row(
                "SELECT sequence, previous_hash, entry_hash
                 FROM qx_audit_entries ORDER BY sequence DESC LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(map_sqlite)?;
        let (sequence, previous_hash) = last
            .as_ref()
            .map_or((0, "0".into()), |(sequence, _, hash)| {
                (sequence + 1, hash.clone())
            });
        if let Some((_, record_json, _)) = transaction
            .query_row(
                "SELECT sequence, record_json, entry_hash
                 FROM qx_audit_entries ORDER BY sequence DESC LIMIT 1",
                [],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(map_sqlite)?
        {
            let current: AuditRecord = serde_json::from_str(&record_json)
                .map_err(|error| StorageError::Io(format!("审计 JSON 非法: {error}")))?;
            if current == record {
                transaction.commit().map_err(map_sqlite)?;
                return Ok(self.path.clone());
            }
        }
        let previous_hash_u64 = parse_db_u64(&previous_hash, "previous_hash")?;
        let entry_hash = audit_entry_hash(sequence as u64, previous_hash_u64, &record);
        let record_json = serde_json::to_string(&record)
            .map_err(|error| StorageError::Io(format!("审计序列化失败: {error}")))?;
        transaction
            .execute(
                "INSERT INTO qx_audit_entries
                 (sequence, record_json, previous_hash, entry_hash)
                 VALUES (?1, ?2, ?3, ?4)",
                params![sequence, record_json, previous_hash, db_string(entry_hash)],
            )
            .map_err(map_sqlite)?;
        transaction.commit().map_err(map_sqlite)?;
        Ok(self.path.clone())
    }

    pub fn read(&self) -> Result<Vec<AuditEntry>, StorageError> {
        let connection = open(&self.path)?;
        let mut statement = connection
            .prepare(
                "SELECT sequence, record_json, previous_hash, entry_hash
                 FROM qx_audit_entries ORDER BY sequence ASC",
            )
            .map_err(map_sqlite)?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })
            .map_err(map_sqlite)?;
        let mut entries = Vec::new();
        for row in rows {
            let (sequence, record_json, previous_hash, entry_hash) = row.map_err(map_sqlite)?;
            let record = serde_json::from_str(&record_json)
                .map_err(|error| StorageError::Io(format!("审计 JSON 非法: {error}")))?;
            entries.push(AuditEntry {
                sequence: u64::try_from(sequence)
                    .map_err(|_| StorageError::Conflict("审计 sequence 为负数".into()))?,
                record,
                previous_hash: parse_db_u64(&previous_hash, "previous_hash")?,
                entry_hash: parse_db_u64(&entry_hash, "entry_hash")?,
            });
        }
        validate_audit_chain(&entries)?;
        Ok(entries)
    }

    pub fn sync_control(&self, plane: &ControlPlane) -> Result<usize, StorageError> {
        let existing = self.read()?;
        let records = plane.audit();
        let common =
            audit_sync_prefix_len(&existing, records, "控制面审计与 SQLite 审计前缀不一致")?;
        let mut appended = 0;
        for record in records.iter().skip(common) {
            self.append(record.clone())?;
            appended += 1;
        }
        Ok(appended)
    }
}

#[derive(Clone, Debug)]
pub struct SqliteJobQueue {
    path: PathBuf,
    max_pending_jobs: usize,
}

/// SQLite 事务令牌桶，适用于多个 API 进程共享的强一致限流状态。
#[derive(Clone, Debug)]
pub struct SqliteTokenBucket {
    path: PathBuf,
    name: String,
    capacity: u64,
    refill_per_second: u64,
}

impl SqliteTokenBucket {
    pub fn new(
        path: impl Into<PathBuf>,
        name: impl Into<String>,
        capacity: u64,
        refill_per_second: u64,
    ) -> Result<Self, StorageError> {
        let name = name.into();
        if name.trim().is_empty()
            || !name
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
            || capacity == 0
        {
            return Err(StorageError::InvalidName(name));
        }
        let bucket = Self {
            path: path.into(),
            name,
            capacity,
            refill_per_second,
        };
        let connection = open(&bucket.path)?;
        connection
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS qx_token_buckets (
                    name TEXT PRIMARY KEY NOT NULL,
                    tokens TEXT NOT NULL,
                    last_ts TEXT NOT NULL
                );",
            )
            .map_err(map_sqlite)?;
        Ok(bucket)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn try_acquire(&self, now: u64, weight: u64) -> Result<bool, StorageError> {
        if weight == 0 || weight > self.capacity {
            return Err(StorageError::Conflict(
                "令牌桶请求权重必须在 1..=capacity 内".into(),
            ));
        }
        let mut connection = open(&self.path)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let current: Option<(String, String)> = transaction
            .query_row(
                "SELECT tokens, last_ts FROM qx_token_buckets WHERE name = ?1",
                params![self.name],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(map_sqlite)?;
        let (mut tokens, last_ts) = match current {
            Some((tokens, last_ts)) => (
                parse_db_u64(&tokens, "tokens")?,
                parse_db_u64(&last_ts, "last_ts")?,
            ),
            None => (self.capacity, now),
        };
        if tokens > self.capacity {
            return Err(StorageError::Conflict("令牌桶余额超过容量".into()));
        }
        let elapsed = now.saturating_sub(last_ts);
        tokens = tokens
            .saturating_add(elapsed.saturating_mul(self.refill_per_second))
            .min(self.capacity);
        let granted = tokens >= weight;
        if granted {
            tokens -= weight;
        }
        transaction
            .execute(
                "INSERT INTO qx_token_buckets(name, tokens, last_ts)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(name) DO UPDATE SET
                    tokens = excluded.tokens,
                    last_ts = excluded.last_ts",
                params![self.name, db_string(tokens), db_string(now)],
            )
            .map_err(map_sqlite)?;
        transaction.commit().map_err(map_sqlite)?;
        Ok(granted)
    }
}

impl ControlCommandQueueBackend for SqliteControlCommandQueue {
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

impl SqliteJobQueue {
    pub fn new(path: impl Into<PathBuf>) -> Result<Self, StorageError> {
        Self::with_pending_limit(path, crate::DEFAULT_MAX_PENDING_JOBS)
    }

    pub fn with_pending_limit(
        path: impl Into<PathBuf>,
        max_pending_jobs: usize,
    ) -> Result<Self, StorageError> {
        if max_pending_jobs == 0 || max_pending_jobs > crate::DEFAULT_MAX_PENDING_JOBS {
            return Err(StorageError::Conflict(format!(
                "JobQueue max_pending_jobs 必须在 1..={} 内",
                crate::DEFAULT_MAX_PENDING_JOBS
            )));
        }
        let queue = Self {
            path: path.into(),
            max_pending_jobs,
        };
        let _ = open(&queue.path)?;
        Ok(queue)
    }

    pub fn path(&self) -> &Path {
        &self.path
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
        let mut connection = open(&self.path)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let run_id = db_string(envelope.run.run_id);
        let existing: Option<String> = transaction
            .query_row(
                "SELECT envelope_json FROM qx_jobs WHERE run_id = ?1 AND done = 0",
                params![run_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(map_sqlite)?;
        let json = serde_json::to_string(&envelope)
            .map_err(|error| StorageError::Io(format!("任务序列化失败: {error}")))?;
        if let Some(existing) = existing {
            let existing_envelope: QueuedJob = serde_json::from_str(&existing)
                .map_err(|error| StorageError::Io(format!("任务 JSON 非法: {error}")))?;
            self.validate_existing_job(&existing_envelope, &envelope)?;
            transaction.commit().map_err(map_sqlite)?;
            return Ok(self.path.clone());
        }
        let pending_count: i64 = transaction
            .query_row("SELECT COUNT(*) FROM qx_jobs WHERE done = 0", [], |row| {
                row.get(0)
            })
            .map_err(map_sqlite)?;
        if pending_count as usize >= self.max_pending_jobs {
            return Err(StorageError::Conflict(format!(
                "JobQueue pending capacity reached: {pending_count}/{}",
                self.max_pending_jobs
            )));
        }
        transaction
            .execute(
                "INSERT INTO qx_jobs(run_id, envelope_json, done) VALUES (?1, ?2, 0)",
                params![run_id, json],
            )
            .map_err(map_sqlite)?;
        transaction.commit().map_err(map_sqlite)?;
        Ok(self.path.clone())
    }

    pub fn available(&self, now: u64) -> Result<Vec<QueuedJob>, StorageError> {
        let connection = open(&self.path)?;
        let mut statement = connection
            .prepare(
                "SELECT j.envelope_json, l.expires_ts
                 FROM qx_jobs j LEFT JOIN qx_job_leases l ON l.run_id = j.run_id
                 WHERE j.done = 0 ORDER BY j.run_id",
            )
            .map_err(map_sqlite)?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })
            .map_err(map_sqlite)?;
        let mut jobs = Vec::new();
        for row in rows {
            let (json, expires_ts) = row.map_err(map_sqlite)?;
            let available = match expires_ts {
                None => true,
                Some(expires) => parse_db_u64(&expires, "expires_ts")? <= now,
            };
            if available {
                let job: QueuedJob = serde_json::from_str(&json)
                    .map_err(|error| StorageError::Io(format!("任务 JSON 非法: {error}")))?;
                job.validate()?;
                jobs.push(job);
            }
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
        let connection = open(&self.path)?;
        let mut statement = connection
            .prepare(
                "SELECT j.envelope_json
                 FROM qx_jobs j LEFT JOIN qx_job_leases l ON l.run_id = j.run_id
                 WHERE j.done = 0
                   AND (l.expires_ts IS NULL OR CAST(l.expires_ts AS INTEGER) <= ?1)
                   AND (json_extract(j.envelope_json, '$.job.owner') = ?2
                        OR json_extract(j.envelope_json, '$.job.owner') = '*')
                 ORDER BY json_extract(j.envelope_json, '$.run.trading_day'),
                          length(j.run_id), j.run_id
                 LIMIT ?3",
            )
            .map_err(map_sqlite)?;
        let limit = limit.min(i64::MAX as usize) as i64;
        let rows = statement
            .query_map(params![db_string(now), worker_id, limit], |row| {
                row.get::<_, String>(0)
            })
            .map_err(map_sqlite)?;
        let mut jobs = Vec::new();
        for row in rows {
            let json = row.map_err(map_sqlite)?;
            let job: QueuedJob = serde_json::from_str(&json)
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
        let mut connection = open(&self.path)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let run_key = db_string(run_id);
        let envelope: Option<String> = transaction
            .query_row(
                "SELECT envelope_json FROM qx_jobs WHERE run_id = ?1 AND done = 0",
                params![run_key],
                |row| row.get(0),
            )
            .optional()
            .map_err(map_sqlite)?;
        let envelope =
            envelope.ok_or_else(|| StorageError::NotFound(format!("run_id {run_id}")))?;
        let queued: QueuedJob = serde_json::from_str(&envelope)
            .map_err(|error| StorageError::Io(format!("任务 JSON 非法: {error}")))?;
        queued.validate()?;
        let current: Option<(String, String, String)> = transaction
            .query_row(
                "SELECT owner, expires_ts, fencing_token FROM qx_job_leases WHERE run_id = ?1",
                params![run_key],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(map_sqlite)?;
        let current = current
            .map(|(owner, expires, token)| {
                Ok(super::lease_rules::LeaseSnapshot {
                    owner,
                    expires_ts: parse_db_u64(&expires, "expires_ts")?,
                    fencing_token: parse_db_u64(&token, "fencing_token")?,
                })
            })
            .transpose()?;
        let fencing_token =
            super::lease_rules::claim_fencing_token(current.as_ref(), worker, now, run_id)?;
        let expires_ts = now.saturating_add(lease_seconds);
        transaction
            .execute(
                "INSERT INTO qx_job_leases(run_id, owner, expires_ts, fencing_token)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(run_id) DO UPDATE SET
                    owner = excluded.owner,
                    expires_ts = excluded.expires_ts,
                    fencing_token = excluded.fencing_token",
                params![
                    run_key,
                    worker,
                    db_string(expires_ts),
                    db_string(fencing_token)
                ],
            )
            .map_err(map_sqlite)?;
        transaction.commit().map_err(map_sqlite)?;
        Ok(JobLease {
            run_id,
            owner: worker.into(),
            expires_ts,
            fencing_token,
        })
    }

    pub fn ack(&self, run_id: u64, worker: &str) -> Result<PathBuf, StorageError> {
        let connection = open(&self.path)?;
        let lease: (String, String) = connection
            .query_row(
                "SELECT owner, fencing_token FROM qx_job_leases WHERE run_id = ?1",
                params![db_string(run_id)],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(map_sqlite)?;
        if lease.0 != worker {
            return Err(StorageError::Unauthorized(format!(
                "worker {} 不能确认 worker {} 的任务",
                worker, lease.0
            )));
        }
        self.ack_at(
            run_id,
            worker,
            parse_db_u64(&lease.1, "fencing_token")?,
            u64::MAX,
        )
    }

    pub fn ack_at(
        &self,
        run_id: u64,
        worker: &str,
        fencing_token: u64,
        now: u64,
    ) -> Result<PathBuf, StorageError> {
        let mut connection = open(&self.path)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let lease: (String, String, String) = transaction
            .query_row(
                "SELECT owner, expires_ts, fencing_token FROM qx_job_leases WHERE run_id = ?1",
                params![db_string(run_id)],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .map_err(map_sqlite)?;
        let expires_ts = parse_db_u64(&lease.1, "expires_ts")?;
        let stored_token = parse_db_u64(&lease.2, "fencing_token")?;
        if expires_ts <= now && now != u64::MAX {
            return Err(StorageError::LeaseExpired { run_id });
        }
        if lease.0 != worker || stored_token != fencing_token {
            return Err(StorageError::Unauthorized(format!(
                "worker {} 的租约 fencing token 无效",
                worker
            )));
        }
        let changed = transaction
            .execute(
                "UPDATE qx_jobs SET done = 1 WHERE run_id = ?1 AND done = 0",
                params![db_string(run_id)],
            )
            .map_err(map_sqlite)?;
        if changed == 0 {
            return Err(StorageError::NotFound(format!("run_id {run_id}")));
        }
        transaction
            .execute(
                "DELETE FROM qx_job_leases WHERE run_id = ?1",
                params![db_string(run_id)],
            )
            .map_err(map_sqlite)?;
        transaction.commit().map_err(map_sqlite)?;
        Ok(self.path.clone())
    }

    pub fn recover_expired(&self, now: u64) -> Result<Vec<u64>, StorageError> {
        let connection = open(&self.path)?;
        let mut statement = connection
            .prepare("SELECT run_id, expires_ts FROM qx_job_leases ORDER BY run_id")
            .map_err(map_sqlite)?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(map_sqlite)?;
        let mut recovered = Vec::new();
        for row in rows {
            let (run_id, expires_ts) = row.map_err(map_sqlite)?;
            if parse_db_u64(&expires_ts, "expires_ts")? <= now {
                recovered.push(parse_db_u64(&run_id, "run_id")?);
            }
        }
        recovered.sort_unstable();
        Ok(recovered)
    }
}

impl JobQueueBackend for SqliteJobQueue {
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

// ----------------------------- Event Log ---------------------------------

/// EventLog 名称沿用文件/分段/PostgreSQL 后端的同一套白名单规则，避免同一
/// 运行时日志名在不同后端之间被降级接受。
/// SQLite INTEGER 是带符号 64 位；超出范围的 seq 必须显式失败，
/// 不能被静默截断成另一个事实身份。
fn event_seq_column(seq: u64) -> Result<i64, StorageError> {
    i64::try_from(seq)
        .map_err(|_| StorageError::Conflict(format!("事件 seq {seq} 超出 SQLite INTEGER 范围")))
}

fn event_row_index(index: usize) -> Result<i64, StorageError> {
    i64::try_from(index).map_err(|_| StorageError::Conflict("事件行号超出范围".into()))
}

fn event_row_count(value: i64) -> Result<u64, StorageError> {
    u64::try_from(value).map_err(|_| StorageError::Conflict("事件日志计数为负数".into()))
}

fn encode_event_json(event: &Event) -> Result<String, StorageError> {
    serde_json::to_string(event)
        .map_err(|error| StorageError::Io(format!("SQLite 事件序列化失败: {error}")))
}

fn decode_event_json(value: &str) -> Result<Event, StorageError> {
    serde_json::from_str(value)
        .map_err(|error| StorageError::Io(format!("SQLite 事件 JSON 非法: {error}")))
}

fn insert_event_row(
    connection: &Connection,
    name: &str,
    position: i64,
    event: &Event,
) -> Result<(), StorageError> {
    let seq = event_seq_column(event.seq)?;
    let event_ts = db_string(event.ts);
    let dedup_key = event.metadata.dedup_key.as_str();
    let event_json = encode_event_json(event)?;
    connection.execute(
        "INSERT INTO qx_event_log_entries(name, position, seq, event_ts, prio, dedup_key, event_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            name,
            position,
            seq,
            event_ts,
            i64::from(event.prio),
            dedup_key,
            event_json
        ],
    )
    .map_err(map_sqlite)?;
    Ok(())
}

fn stored_event_at_seq(
    connection: &Connection,
    name: &str,
    seq: u64,
) -> Result<Option<Event>, StorageError> {
    let seq = event_seq_column(seq)?;
    connection
        .query_row(
            "SELECT event_json FROM qx_event_log_entries WHERE name = ?1 AND seq = ?2",
            params![name, seq],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(map_sqlite)?
        .map(|value| decode_event_json(&value))
        .transpose()
}

fn stored_event_by_dedup_key(
    connection: &Connection,
    name: &str,
    dedup_key: &str,
) -> Result<Option<Event>, StorageError> {
    if dedup_key.is_empty() {
        return Ok(None);
    }
    connection
        .query_row(
            "SELECT event_json FROM qx_event_log_entries WHERE name = ?1 AND dedup_key = ?2",
            params![name, dedup_key],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(map_sqlite)?
        .map(|value| decode_event_json(&value))
        .transpose()
}

/// 顺序读整条日志，并复用 Kernel 的 seq/因果排序校验和 manifest 摘要比对；
/// 语义与 `SegmentedEventLogStore::read_if_exists` 一致。
fn load_event_log(connection: &Connection, name: &str) -> Result<Option<EventLog>, StorageError> {
    let (event_count, next_seq, digest) = match read_event_log_state(connection, name)? {
        Some(state) => state,
        None => return Ok(None),
    };
    let mut statement = connection
        .prepare(
            "SELECT position, event_json FROM qx_event_log_entries
             WHERE name = ?1 ORDER BY position ASC",
        )
        .map_err(map_sqlite)?;
    let rows = statement
        .query_map(params![name], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(map_sqlite)?;
    let mut log = EventLog::new();
    for (expected_position, row) in rows.enumerate() {
        let expected_position = expected_position as i64;
        let (position, event_json) = row.map_err(map_sqlite)?;
        if position != expected_position {
            return Err(StorageError::Conflict(format!(
                "事件日志 position 不连续：期望 {expected_position}，实际 {position}"
            )));
        }
        log.append(decode_event_json(&event_json)?);
    }
    validate_event_log(&log)?;
    let digest_matches = match digest {
        EventLogManifestDigest::Legacy(expected) => {
            log.digest() == expected || log.legacy_q68_digest() == expected
        }
        EventLogManifestDigest::RollingV2(expected) => {
            log.event_digest() == expected || log.legacy_q68_event_digest() == expected
        }
    };
    if log.len() as u64 != event_count || log.next_seq() != next_seq || !digest_matches {
        return Err(StorageError::Conflict(
            "事件日志 manifest 与事件内容摘要不一致".into(),
        ));
    }
    Ok(Some(log))
}

/// 在调用方事务内把整条日志按 append-only 语义落库。
///
/// 已存在的前缀必须逐事件相等；日志未增长时只重写 manifest，使同一内容的
/// 重复保存成为幂等重试而不是错误。
fn write_event_log_in_transaction(
    connection: &Connection,
    name: &str,
    log: &EventLog,
) -> Result<(), StorageError> {
    validate_event_log(log)?;
    validate_event_log_dedup_keys(log.events())?;
    let stored = load_event_log(connection, name)?.unwrap_or_default();
    if stored.len() > log.len()
        || stored
            .events()
            .iter()
            .zip(log.events())
            .any(|(old, new)| old != new)
    {
        return Err(StorageError::NonAppendOnly(name.into()));
    }
    let start = stored.len();
    if start == log.len() {
        return write_event_log_state(connection, name, log);
    }
    for (offset, event) in log.events()[start..].iter().enumerate() {
        insert_event_row(connection, name, event_row_index(start + offset)?, event)?;
    }
    write_event_log_state(connection, name, log)
}

/// 增量追加：只写 `log` 相对已落库状态**多出来的尾部**，不重读整条历史（方案 §5.4 P1-1 / G4）。
///
/// [`write_event_log_in_transaction`] 每次都要 `load_event_log` 把已落库的 N 条事件读回来
/// 逐行比对，N 条历史下每追加一批就重读并反序列化 N 条 JSON，写放大随 N 线性增长。这里改成：
/// 只读 manifest（O(1) I/O），用 [`EventLog::digest_of_prefix`] 在**内存里**核对已落库前缀
/// 逐条未变（manifest 的摘要正是"只有 start 条时"算出来的那一个），再只插尾部的新行。
/// append-only 的强度与逐行比对等价（同 `load_event_log` 的摘要口径），省掉的是 I/O 与反序列化。
fn append_event_log_in_transaction(
    connection: &Connection,
    name: &str,
    log: &EventLog,
) -> Result<(), StorageError> {
    let (start, prefix_intact) = match read_event_log_state(connection, name)? {
        Some((count, _, digest)) => {
            let start = usize::try_from(count)
                .map_err(|_| StorageError::Conflict("事件日志计数超出范围".into()))?;
            let prefix_digest_matches = match digest {
                EventLogManifestDigest::Legacy(expected) => {
                    log.digest_of_prefix(start) == Some(expected)
                        || log.legacy_q68_digest_of_prefix(start) == Some(expected)
                }
                EventLogManifestDigest::RollingV2(expected) => {
                    log.event_digest_of_prefix(start) == Some(expected)
                        || log.legacy_q68_event_digest_of_prefix(start) == Some(expected)
                }
            };
            (start, prefix_digest_matches)
        }
        None => (0, true),
    };
    if !prefix_intact {
        return Err(StorageError::NonAppendOnly(name.into()));
    }
    validate_event_log_dedup_tail(connection, name, &log.events()[start..])?;
    for (offset, event) in log.events()[start..].iter().enumerate() {
        insert_event_row(connection, name, event_row_index(start + offset)?, event)?;
    }
    write_event_log_state(connection, name, log)
}

/// 在调用方事务内幂等追加事件，并同步刷新 manifest。
///
/// 幂等/冲突判定与日志变更**分两段**：先把整批的"要不要写"判完（只读查询），一条不过就整批
/// 拒绝、`log` 与库都一字不改；判完再用 [`EventLog::append_batch`] 一次性把整批提交进内存日志。
/// 旧写法边判边 `append_checked` + 边插行，中途失败时事务会回滚库、但调用方手上的 `log` 已经
/// 吃进了半批事件——恢复重放会看到一段库里根本没有的历史（P1-1 / DD-2）。
fn append_events_in_transaction(
    connection: &Connection,
    name: &str,
    events: &[Event],
    log: &mut EventLog,
) -> Result<usize, StorageError> {
    let mut fresh: Vec<Event> = Vec::new();
    for event in events {
        let dedup_key = event.metadata.dedup_key.as_str();
        if let Some(stored) = stored_event_by_dedup_key(connection, name, dedup_key)? {
            if stored == *event {
                continue;
            }
            return Err(StorageError::Conflict(format!(
                "dedup_key {dedup_key} 已被不同事件占用"
            )));
        }
        if let Some(stored) = stored_event_at_seq(connection, name, event.seq)? {
            if stored == *event {
                continue;
            }
            return Err(StorageError::NonAppendOnly(name.into()));
        }
        fresh.push(event.clone());
    }
    if fresh.is_empty() {
        return Ok(0);
    }
    // 单事务批量提交：整批要么同时进内存日志与库，要么一条不落。
    log.append_batch(&fresh).map_err(StorageError::Core)?;
    let first = log.len() - fresh.len();
    for (offset, event) in fresh.iter().enumerate() {
        insert_event_row(connection, name, event_row_index(first + offset)?, event)?;
    }
    write_event_log_state(connection, name, log)?;
    Ok(fresh.len())
}

impl SqliteEventLogStore {
    pub fn new(path: impl Into<PathBuf>) -> Result<Self, StorageError> {
        let store = Self { path: path.into() };
        let _ = open(&store.path)?;
        Ok(store)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// append-only 保存整条日志；返回数据库文件路径作为写入标记，
    /// 与文件后端的 `write` 返回路径保持同一调用约定。
    pub fn write(&self, name: &str, log: &EventLog) -> Result<PathBuf, StorageError> {
        validate_event_log_name(name)?;
        let mut connection = open(&self.path)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        write_event_log_in_transaction(&transaction, name, log)?;
        transaction.commit().map_err(map_sqlite)?;
        Ok(self.path.clone())
    }

    /// 与 PostgreSQL 后端同构的事务入口：EventLog 追加和 Outbox 投影要么
    /// 一起提交，要么一起回滚，禁止“先写事实、后丢出站事件”。
    pub fn write_with_outbox(
        &self,
        name: &str,
        log: &EventLog,
        outbox_events: &[OutboxEvent],
    ) -> Result<PathBuf, StorageError> {
        validate_event_log_name(name)?;
        for event in outbox_events {
            event.validate()?;
        }
        let mut connection = open(&self.path)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        write_event_log_in_transaction(&transaction, name, log)?;
        for event in outbox_events {
            append_outbox_event(&transaction, event)?;
        }
        transaction.commit().map_err(map_sqlite)?;
        Ok(self.path.clone())
    }

    /// 增量批量追加（方案 §5.2 DD-2 / §5.4 P1-1 / §7 M2）：单事务写入 `log` 相对已落库状态
    /// **多出来的尾部**，并把 `outbox_events` 放进**同一个事务**（G2：禁止"先写事实、后丢出站事件"）。
    ///
    /// 与 [`Self::write_with_outbox`] 的差别只在**代价**：后者走
    /// [`write_event_log_in_transaction`]，每次都把已落库的整条日志读回来逐行比对；这里走
    /// [`append_event_log_in_transaction`]，写侧只读常量级的 manifest，前缀核对改在内存里做
    /// （[`EventLog::digest_of_prefix`]）。语义（append-only / 单事务 / Outbox 同事务）完全一致，
    /// 所以它是同一件事的增量实现，不是另一套语义。剩下的 O(N) 只有纯内存的摘要与校验
    /// （不碰 I/O、不反序列化历史）。
    pub fn append_batch(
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
        let mut connection = open(&self.path)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        append_event_log_in_transaction(&transaction, name, log)?;
        for event in outbox_events {
            append_outbox_event(&transaction, event)?;
        }
        transaction.commit().map_err(map_sqlite)?;
        Ok(self.path.clone())
    }

    /// 只读 `after_seq` 之后追加的事实（方案 §5.4 P1-2：`LiveEventPipeline` 的游标增量 refresh）。
    ///
    /// 与 [`Self::read`] / [`Self::read_if_exists`] 的差别：不整份读回、不重算摘要、不做日志级
    /// 校验——只按 position 升序取尾部若干行。因此**完整性判定留在调用方**：`expected_prefix`
    /// 给出"本地日志的最后一条 + 本地条数"时，这里先读回同一 position 上已落库的那一行逐字
    /// 比对，对不上就返回 `Ok(None)`（本地这份不是 store 的前缀），调用方应退回整份重建。
    /// manifest 不存在（日志被删/从未写过）同样返回 `Ok(None)`，由重建路径给出正确错误。
    pub fn read_since(
        &self,
        name: &str,
        after_seq: Option<u64>,
        expected_prefix: Option<(&Event, usize)>,
    ) -> Result<Option<Vec<Event>>, StorageError> {
        validate_event_log_name(name)?;
        let connection = open(&self.path)?;
        let Some((count, _, _)) = read_event_log_state(&connection, name)? else {
            return Ok(None);
        };
        if let Some((expected_tail, expected_len)) = expected_prefix {
            let Some(position) = expected_len.checked_sub(1) else {
                return Ok(None);
            };
            if count < expected_len as u64 {
                return Ok(None);
            }
            let stored: Option<String> = connection
                .query_row(
                    "SELECT event_json FROM qx_event_log_entries
                     WHERE name = ?1 AND position = ?2",
                    params![name, event_row_index(position)?],
                    |row| row.get(0),
                )
                .optional()
                .map_err(map_sqlite)?;
            let expected = encode_event_json(expected_tail)?;
            if stored.as_deref() != Some(expected.as_str()) {
                return Ok(None);
            }
        }
        let sql = match after_seq {
            Some(_) => {
                "SELECT event_json FROM qx_event_log_entries
                 WHERE name = ?1 AND seq > ?2 ORDER BY position ASC"
            }
            None => {
                "SELECT event_json FROM qx_event_log_entries
                 WHERE name = ?1 ORDER BY position ASC"
            }
        };
        let decode = |row: &rusqlite::Row<'_>| row.get::<_, String>(0);
        let mut statement = connection.prepare(sql).map_err(map_sqlite)?;
        let rows = match after_seq {
            Some(seq) => statement
                .query_map(params![name, event_seq_column(seq)?], decode)
                .map_err(map_sqlite)?,
            None => statement
                .query_map(params![name], decode)
                .map_err(map_sqlite)?,
        };
        let mut events = Vec::new();
        for row in rows {
            events.push(decode_event_json(&row.map_err(map_sqlite)?)?);
        }
        Ok(Some(events))
    }

    pub fn read(&self, name: &str) -> Result<EventLog, StorageError> {
        self.read_if_exists(name)?
            .ok_or_else(|| StorageError::NotFound(format!("SQLite event log {name} 不存在")))
    }

    /// 首次启动时日志不存在不是错误；已存在但摘要不一致必须失败。
    pub fn read_if_exists(&self, name: &str) -> Result<Option<EventLog>, StorageError> {
        validate_event_log_name(name)?;
        let connection = open(&self.path)?;
        load_event_log(&connection, name)
    }

    /// 单条事实的幂等追加：返回 `false` 表示该事实已按同一 dedup_key 落库。
    pub fn append(&self, name: &str, event: &Event) -> Result<bool, StorageError> {
        self.append_many(name, std::slice::from_ref(event))
            .map(|appended| appended == 1)
    }

    /// 批量追加，返回真正写入的行数；重复事实与已存在 dedup_key 的相同事件
    /// 会被跳过，同一 dedup_key 承载不同事实则按冲突失败。
    pub fn append_many(&self, name: &str, events: &[Event]) -> Result<usize, StorageError> {
        validate_event_log_name(name)?;
        validate_event_log_dedup_keys(events)?;
        let mut connection = open(&self.path)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let mut log = match load_event_log(&transaction, name)? {
            Some(log) => log,
            None => EventLog::new(),
        };
        let appended = append_events_in_transaction(&transaction, name, events, &mut log)?;
        transaction.commit().map_err(map_sqlite)?;
        Ok(appended)
    }

    /// 最后一条已落库事件的 seq；`None` 表示日志为空或尚不存在。
    pub fn last_seq(&self, name: &str) -> Result<Option<u64>, StorageError> {
        validate_event_log_name(name)?;
        let connection = open(&self.path)?;
        let last: Option<i64> = connection
            .query_row(
                "SELECT seq FROM qx_event_log_entries
                 WHERE name = ?1 ORDER BY position DESC LIMIT 1",
                params![name],
                |row| row.get(0),
            )
            .optional()
            .map_err(map_sqlite)?;
        last.map(event_row_count).transpose()
    }

    pub fn event_count(&self, name: &str) -> Result<u64, StorageError> {
        validate_event_log_name(name)?;
        let connection = open(&self.path)?;
        Ok(read_event_log_state(&connection, name)?.map_or(0, |(count, _, _)| count))
    }

    pub fn next_seq(&self, name: &str) -> Result<Option<u64>, StorageError> {
        validate_event_log_name(name)?;
        let connection = open(&self.path)?;
        Ok(read_event_log_state(&connection, name)?.map(|(_, next_seq, _)| next_seq))
    }

    /// 返回稳定的 EventLog 摘要；旧 manifest 可直接读取，新格式会校验日志后计算。
    pub fn digest(&self, name: &str) -> Result<Option<u64>, StorageError> {
        validate_event_log_name(name)?;
        let connection = open(&self.path)?;
        let Some((_, _, digest)) = read_event_log_state(&connection, name)? else {
            return Ok(None);
        };
        match digest {
            EventLogManifestDigest::Legacy(digest) => Ok(Some(digest)),
            EventLogManifestDigest::RollingV2(_) => {
                Ok(load_event_log(&connection, name)?.map(|log| log.digest()))
            }
        }
    }

    /// 全量顺序读 + 因果排序校验 + manifest 摘要比对；日志不存在时报错。
    pub fn validate(&self, name: &str) -> Result<(), StorageError> {
        self.read(name).map(|_| ())
    }

    /// 已存在的日志名，等价于文件后端的 `list`。
    pub fn list(&self) -> Result<Vec<String>, StorageError> {
        let connection = open(&self.path)?;
        let mut statement = connection
            .prepare("SELECT name FROM qx_event_log_state ORDER BY name ASC")
            .map_err(map_sqlite)?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(map_sqlite)?;
        rows.collect::<Result<Vec<String>, rusqlite::Error>>()
            .map_err(map_sqlite)
    }
}

impl EventLogStore for SqliteEventLogStore {
    fn save(&self, name: &str, log: &EventLog) -> QxResult<()> {
        self.validate_save_request(name, log)?;
        self.write(name, log).map(|_| ()).map_err(Into::into)
    }

    fn load(&self, name: &str) -> QxResult<EventLog> {
        self.validate_load_request(name)?;
        self.read(name).map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use qx_control::{CommandKind, CommandStatus, Permission};
    use qx_core::{EventKind, Priority};
    use qx_protocol::AccountSnapshot;
    use qx_scheduler::{JobStatus, JobWindow, RetryPolicy, Trigger};
    use std::collections::BTreeMap;

    fn temp_db(label: &str) -> PathBuf {
        crate::test_temp_dir().join(format!(
            "qianxing-{label}-{}-{}.sqlite",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    fn migration_db(label: &str) -> PathBuf {
        let path = std::env::current_dir()
            .unwrap()
            .join("target")
            .join(format!(
                "qx-storage-{label}-{}-{}.sqlite",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let _ = std::fs::remove_file(&path);
        path
    }

    #[test]
    fn sqlite_event_log_reads_and_rewrites_q68_rolling_manifest() {
        let path = temp_db("event-log-q68");
        let store = SqliteEventLogStore::new(&path).unwrap();
        let mut log = EventLog::new();
        let seq = log.alloc_seq();
        log.append(Event::new(
            seq,
            1,
            Priority::APPLY,
            EventKind::AccountPositionSnapshot {
                account_id: "main".into(),
                venue_id: "OKX".into(),
                positions: vec![qx_core::event::AccountPositionSnapshot {
                    instrument: qx_core::InstrumentId::parse("BTC/USDT:USDT.OKX").unwrap(),
                    settlement_currency: None,
                    quantity: qx_core::Quantity::from_i64(1),
                    average_price: None,
                    mark_price: None,
                    liquidation_price: None,
                    unrealized_pnl: None,
                    initial_margin: None,
                    maintenance_margin: None,
                    leverage: None,
                    margin_mode: None,
                    position_side: None,
                    exact_amounts: None,
                }],
            },
        ));
        store.write("run", &log).unwrap();

        let connection = Connection::open(&path).unwrap();
        connection
            .execute(
                "UPDATE qx_event_log_state SET digest = ?1 WHERE name = ?2",
                params![format!("v2:{}", log.legacy_q68_event_digest()), "run"],
            )
            .unwrap();
        drop(connection);

        assert_eq!(store.read("run").unwrap().events(), log.events());
        let seq = log.alloc_seq();
        log.append(Event::new(seq, 2, Priority::POST, EventKind::Settle));
        store.append_batch("run", &log, &[]).unwrap();
        assert_eq!(store.read("run").unwrap().events(), log.events());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn v1_schema_is_upgraded_transactionally_to_v2() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(format!(
            "../../target/qx-storage-schema-migration-{}-{}.sqlite",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let _ = std::fs::remove_file(&path);

        drop(open(&path).expect("fresh database applies v1 and v2"));
        let connection = Connection::open(&path).unwrap();
        let versions = connection
            .prepare("SELECT version FROM qx_schema_migrations ORDER BY version")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(versions, ["1", "2", "3", "4", "5"]);
        connection
            .execute(
                "DELETE FROM qx_schema_migrations WHERE version IN ('2', '3', '4', '5')",
                [],
            )
            .unwrap();
        connection
            .execute_batch(
                "DROP INDEX qx_jobs_pending_idx;
                 DROP INDEX qx_control_commands_pending_idx;
                 DROP INDEX qx_outbox_pending_idx;",
            )
            .unwrap();
        drop(connection);

        drop(open(&path).expect("v1 database reapplies migrations v2-v4"));
        let connection = Connection::open(&path).unwrap();
        let version: String = connection
            .query_row(
                "SELECT version FROM qx_schema_migrations WHERE version = '2'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(version, "2");
        for index in [
            "qx_jobs_pending_idx",
            "qx_control_commands_pending_idx",
            "qx_outbox_pending_idx",
        ] {
            let exists: bool = connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = ?1)",
                    [index],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(exists, "migration did not create {index}");
        }
        drop(connection);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn explicit_legacy_schema_adoption_recognizes_v1_and_v2_without_losing_data() {
        let v2_path = migration_db("legacy-adopt-v2");
        let connection = Connection::open(&v2_path).unwrap();
        connection
            .execute_batch(super::super::schema_migrations::SQLITE_V1_SCHEMA)
            .unwrap();
        connection
            .execute_batch(super::super::schema_migrations::SQLITE_V2_SCHEMA)
            .unwrap();
        connection
            .execute(
                "INSERT INTO qx_control_state(state_id, content) VALUES (1, 'legacy-state')",
                [],
            )
            .unwrap();
        drop(connection);

        assert_eq!(adopt_legacy_sqlite_schema(&v2_path).unwrap(), 2);
        drop(open(&v2_path).unwrap());
        let connection = Connection::open(&v2_path).unwrap();
        let state: String = connection
            .query_row(
                "SELECT content FROM qx_control_state WHERE state_id=1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state, "legacy-state");
        let versions = connection
            .prepare("SELECT version FROM qx_schema_migrations ORDER BY version")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(versions, ["1", "2", "3", "4", "5"]);
        drop(connection);
        let _ = std::fs::remove_file(v2_path);

        let v1_path = migration_db("legacy-adopt-v1");
        Connection::open(&v1_path)
            .unwrap()
            .execute_batch(super::super::schema_migrations::SQLITE_V1_SCHEMA)
            .unwrap();
        assert_eq!(adopt_legacy_sqlite_schema(&v1_path).unwrap(), 1);
        drop(open(&v1_path).expect("the regular migrator upgrades adopted v1 to v2"));
        let connection = Connection::open(&v1_path).unwrap();
        let versions = connection
            .prepare("SELECT version FROM qx_schema_migrations ORDER BY version")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(versions, ["1", "2", "3", "4", "5"]);
        drop(connection);
        let _ = std::fs::remove_file(v1_path);
    }

    #[test]
    fn explicit_legacy_schema_adoption_rejects_drift_without_ledger() {
        let path = migration_db("legacy-adopt-drift");
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch(super::super::schema_migrations::SQLITE_V1_SCHEMA)
            .unwrap();
        connection
            .execute_batch(
                "DROP TABLE qx_control_state;
                 CREATE TABLE qx_control_state(state_id INTEGER PRIMARY KEY, payload TEXT NOT NULL);",
            )
            .unwrap();
        drop(connection);

        assert!(matches!(
            adopt_legacy_sqlite_schema(&path),
            Err(StorageError::Conflict(message)) if message.contains("不完全一致")
        ));
        let connection = Connection::open(&path).unwrap();
        let ledger_exists: bool = connection
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type='table' AND name='qx_schema_migrations')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!ledger_exists);
        drop(connection);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn explicit_legacy_schema_adoption_does_not_create_a_missing_database() {
        let path = migration_db("legacy-adopt-missing");
        assert!(matches!(
            adopt_legacy_sqlite_schema(&path),
            Err(StorageError::Conflict(message)) if message.contains("不会创建新数据库")
        ));
        assert!(!path.exists());
    }

    fn queued_job() -> (JobSpec, JobRun) {
        let job = JobSpec {
            job_id: "sqlite-job".into(),
            job_version: "v1".into(),
            owner: "research".into(),
            enabled: true,
            trigger: Trigger::Manual,
            window: JobWindow::Any,
            depends_on: Vec::new(),
            input_refs: vec!["input".into()],
            output_refs: vec!["output".into()],
            timeout_seconds: 60,
            retry_policy: RetryPolicy::default(),
            concurrency_key: "sqlite-job".into(),
            idempotency_key: "sqlite-job-daily".into(),
            permission_scope: "research".into(),
            audit_reason: "sqlite test".into(),
            dry_run: true,
        };
        let run = JobRun {
            run_id: job.stable_key("20260910"),
            job_id: job.job_id.clone(),
            trading_day: "20260910".into(),
            attempt: 1,
            status: JobStatus::Running,
            manifest_digest: Some(7),
            error_code: None,
            next_retry_ts: None,
            started_ts: 10,
            deadline_ts: 70,
        };
        (job, run)
    }

    fn queued_command(command_id: u64) -> ControlCommand {
        ControlCommand {
            command_id,
            request_id: format!("sqlite-command-{command_id}"),
            operator_id: "ops".into(),
            reason: "sqlite command queue test".into(),
            kind: CommandKind::SubmitOrder,
            target: command_id.to_string(),
            payload: BTreeMap::new(),
            permission: Permission::Trading,
            dry_run: true,
        }
    }

    #[test]
    fn sqlite_audit_is_idempotent_and_tamper_evident() {
        let path = temp_db("audit");
        let store = SqliteAuditStore::new(&path).unwrap();
        let record = AuditRecord {
            command_id: 1,
            request_id: "sqlite-audit".into(),
            operator_id: "ops".into(),
            command_digest: 7,
            status: CommandStatus::Accepted,
            result_code: "ACCEPTED".into(),
            ts: 10,
        };
        store.append(record.clone()).unwrap();
        store.append(record).unwrap();
        assert_eq!(store.read().unwrap().len(), 1);
        let connection = Connection::open(&path).unwrap();
        connection
            .execute(
                "UPDATE qx_audit_entries SET entry_hash = '1' WHERE sequence = 0",
                [],
            )
            .unwrap();
        assert!(matches!(
            store.read(),
            Err(StorageError::Conflict(message)) if message.contains("摘要不一致")
        ));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn sqlite_job_queue_preserves_fencing_and_expiry_semantics() {
        let path = temp_db("jobs");
        let queue = SqliteJobQueue::new(&path).unwrap();
        let (job, run) = queued_job();
        let run_id = run.run_id;
        queue.enqueue(job.clone(), run.clone(), 10).unwrap();
        queue.enqueue(job, run, 10).unwrap();
        assert_eq!(queue.available(10).unwrap().len(), 1);
        let first = queue.claim(run_id, "worker-a", 10, 10).unwrap();
        assert_eq!(first.fencing_token, 1);
        assert!(matches!(
            queue.ack_at(run_id, "worker-a", first.fencing_token, 20),
            Err(StorageError::LeaseExpired { .. })
        ));
        assert_eq!(queue.recover_expired(20).unwrap(), vec![run_id]);
        let takeover = queue.claim(run_id, "worker-b", 21, 10).unwrap();
        assert_eq!(takeover.fencing_token, 2);
        assert!(matches!(
            queue.ack_at(run_id, "worker-a", first.fencing_token, 21),
            Err(StorageError::Unauthorized(_))
        ));
        queue
            .ack_at(run_id, "worker-b", takeover.fencing_token, 21)
            .unwrap();
        assert!(queue.available(22).unwrap().is_empty());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn sqlite_token_bucket_is_transactional_and_persistent() {
        let path = temp_db("bucket");
        let first = SqliteTokenBucket::new(&path, "api", 2, 0).unwrap();
        assert!(first.try_acquire(10, 1).unwrap());
        let second = SqliteTokenBucket::new(&path, "api", 2, 0).unwrap();
        assert!(second.try_acquire(10, 1).unwrap());
        assert!(!first.try_acquire(10, 1).unwrap());
        assert!(matches!(
            first.try_acquire(10, 3),
            Err(StorageError::Conflict(_))
        ));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn sqlite_control_state_and_command_queue_are_transactional_and_fenced() {
        let path = temp_db("control");
        let store = SqliteControlStore::new(&path).unwrap();
        let command = queued_command(91);
        let (_, accepted) = store
            .transact_control(|plane| plane.submit(command.clone(), 10))
            .unwrap();
        assert_eq!(accepted.unwrap().status, CommandStatus::Accepted);
        let (_, duplicate) = store
            .transact_control(|plane| plane.submit(command.clone(), 11))
            .unwrap();
        assert!(duplicate.is_err());
        assert_eq!(store.load_if_exists().unwrap().unwrap().audit().len(), 1);

        let queue = SqliteControlCommandQueue::new(&path).unwrap();
        queue.enqueue(command.clone(), 10).unwrap();
        queue.enqueue(command, 10).unwrap();
        assert_eq!(queue.available(10).unwrap().len(), 1);
        let lease = queue.claim(91, "execution-a", 10, 10).unwrap();
        assert!(matches!(
            queue.claim(91, "execution-b", 11, 10),
            Err(StorageError::LeaseHeld { .. })
        ));
        let takeover = queue.claim(91, "execution-b", 20, 10).unwrap();
        assert_eq!(takeover.fencing_token, lease.fencing_token + 1);
        assert!(matches!(
            queue.ack_at(91, "execution-a", lease.fencing_token, 21),
            Err(StorageError::Unauthorized(_))
        ));
        queue
            .ack_at(91, "execution-b", takeover.fencing_token, 21)
            .unwrap();
        assert!(queue.available(22).unwrap().is_empty());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn sqlite_snapshot_store_seals_and_revalidates_account_state() {
        let path = temp_db("snapshot");
        let store = SqliteSnapshotStore::new(&path).unwrap();
        let mut snapshot = AccountSnapshot::new(1, "main", "default", "BINANCE", "20260911", 10);
        snapshot.cash_raw.insert("USDT".into(), 1000);
        snapshot.seal();
        store.save(&snapshot).unwrap();
        store.save(&snapshot).unwrap();
        let json = store
            .load_json(snapshot.header.snapshot_id, snapshot.state_hash())
            .unwrap();
        assert_eq!(AccountSnapshot::from_json(&json).unwrap(), snapshot);
        let connection = Connection::open(&path).unwrap();
        connection
            .execute(
                "UPDATE qx_snapshots SET content = '{\"tampered\":true}'",
                [],
            )
            .unwrap();
        assert!(store
            .load_json(snapshot.header.snapshot_id, snapshot.state_hash())
            .is_err());
        let _ = std::fs::remove_file(path);
    }
}
