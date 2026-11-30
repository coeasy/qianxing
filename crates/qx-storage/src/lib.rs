//! Kernel 之外的可恢复文件存储。
//!
//! 文件名由调用方提供，但内容必须先经过 EventLog 的序号、时间和 JSON 校验；写入
//! 使用临时文件+rename，避免进程中断留下半个事实日志。

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use qx_control::{AuditRecord, ControlCommand, ControlPlane};
use qx_core::retry;
use qx_core::{Event, EventLog, FileLock, Fnv1a, LockError, QxError, QxResult};
use qx_scheduler::{JobRun, JobSpec, JobStatus, Scheduler};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;

mod audit_sync;
mod consumer_cursor;
mod consumer_state_store;
mod control_queue;
mod event_log_rules;
mod job_queue;
mod lease_rules;
mod outbox_page;
#[cfg(any(feature = "sqlite", feature = "postgres"))]
mod schema_migrations;
mod segmented_event_log;
mod state_envelope;
use audit_sync::audit_sync_prefix_len;
use consumer_cursor::validate_consumer_cursor_advance;
pub use consumer_state_store::{
    ConsumerStateStore, TransactionalConsumerStateStore, MAX_DEAD_LETTER_READ_LIMIT,
};
pub use control_queue::ControlCommandQueueBackend;
use event_log_rules::validate_event_log_name as validate_segment_name;
use event_log_rules::{validate_event_log, validate_event_log_name};
pub use job_queue::JobQueueBackend;

/// Default hard cap for durable, unacknowledged jobs in a queue.
pub const DEFAULT_MAX_PENDING_JOBS: usize = 4_096;
/// Maximum serialized size accepted for one durable job envelope.
pub const MAX_QUEUED_JOB_BYTES: usize = 16 * 1024;
/// Default hard cap for durable, unacknowledged control commands in a queue.
pub const DEFAULT_MAX_PENDING_CONTROL_COMMANDS: usize = 4_096;
/// Maximum serialized size accepted for one durable control command.
pub const MAX_CONTROL_COMMAND_BYTES: usize = 16 * 1024;
pub use segmented_event_log::SegmentedEventLogStore;
pub(crate) use state_envelope::JsonStateEnvelope;
use state_envelope::{
    acquire_storage_lock, encode_state_json, read_json_file, read_state_json,
    read_state_json_or_default, read_state_text, read_state_text_required, transact_state_json,
    write_atomic_path, write_json_file, write_state_json, write_state_text, Commit,
};

// 四个文件后端存储的唯一定义点在 `file` 目录模块；crate 根只负责再导出，
// 保持 `qx_storage::{FileConsumerStateStore, FileOutboxStore, FileJobQueue, JsonStateStore}`
// 公开路径逐字不变（其它 crate 依赖该路径）。
mod file;
pub use file::{FileConsumerStateStore, FileJobQueue, FileOutboxStore, JsonStateStore};
#[cfg(feature = "sqlite")]
mod sqlite;
#[cfg(feature = "sqlite")]
pub use sqlite::{
    adopt_legacy_sqlite_schema, SqliteAuditStore, SqliteConsumerStateStore,
    SqliteControlCommandQueue, SqliteControlStore, SqliteEventLogStore, SqliteJobQueue,
    SqliteOutboxStore, SqliteSnapshotStore, SqliteTokenBucket,
};

#[cfg(feature = "postgres")]
mod postgres;
#[cfg(feature = "postgres")]
pub use postgres::{
    adopt_legacy_postgres_schema, PostgresAuditStore, PostgresBlobStore,
    PostgresConsumerStateStore, PostgresControlCommandQueue, PostgresControlStore,
    PostgresEventLogStore, PostgresJobQueue, PostgresJsonStateStore, PostgresOutboxStore,
    PostgresSnapshotStore, PostgresStorage,
};

mod wait_budget;
pub use wait_budget::NatsWaitBudget;

#[cfg(feature = "nats")]
mod nats;
#[cfg(feature = "nats")]
pub use nats::{NatsConsumerBatchReport, NatsJetStreamConsumer, NatsJetStreamPublisher};

static TEMP_FILE_SEQUENCE: AtomicU64 = AtomicU64::new(0);
const FILE_EVENT_OUTBOX_JOURNAL: &str = ".event-outbox.transaction.json";
const FILE_EVENT_OUTBOX_LOCK: &str = ".event-outbox.transaction.lock";

#[derive(Clone, Debug)]
pub struct EventLogFileStore {
    root: PathBuf,
}

#[derive(Debug)]
pub enum StorageError {
    Io(String),
    /// A durable file transaction journal exists and still needs replay before reads can proceed.
    CommittedButRecoveryPending(String),
    InvalidName(String),
    NonAppendOnly(String),
    Conflict(String),
    NotFound(String),
    LeaseHeld {
        run_id: u64,
        owner: String,
    },
    LeaseExpired {
        run_id: u64,
    },
    Unauthorized(String),
    Core(QxError),
}

impl From<StorageError> for QxError {
    fn from(error: StorageError) -> Self {
        QxError::Permanent(format!("存储失败: {error:?}"))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct FileEventOutboxJournal {
    schema_version: u32,
    log_name: String,
    prefix_event_count: usize,
    prefix_digest: u64,
    tail: Vec<Event>,
    max_events_per_segment: Option<usize>,
    outbox_events: Vec<OutboxEvent>,
}

fn acquire_file_event_outbox_lock(root: &Path) -> Result<FileLock, StorageError> {
    std::fs::create_dir_all(root).map_err(|error| StorageError::Io(error.to_string()))?;
    acquire_storage_lock(root.join(FILE_EVENT_OUTBOX_LOCK))
        .map_err(|error| StorageError::Io(format!("获取 EventLog/Outbox 事务锁失败: {error:?}")))
}

fn recover_file_event_outbox_journal(root: &Path) -> Result<(), StorageError> {
    let journal_path = root.join(FILE_EVENT_OUTBOX_JOURNAL);
    if !journal_path.exists() {
        return Ok(());
    }
    let journal: FileEventOutboxJournal = read_state_json(&journal_path)?;
    let mut log = match journal.max_events_per_segment {
        Some(events_per_segment) => SegmentedEventLogStore::new(root, events_per_segment)?
            .read_if_exists_unlocked(&journal.log_name)?,
        None => EventLogFileStore::new(root).read_if_exists_unlocked(&journal.log_name)?,
    }
    .unwrap_or_default();

    if journal.prefix_event_count > log.len()
        || log.digest_of_prefix(journal.prefix_event_count) != Some(journal.prefix_digest)
    {
        return Err(StorageError::Conflict(
            "EventLog/Outbox 事务 journal 的 EventLog 前缀不匹配".into(),
        ));
    }
    let committed_len = journal
        .prefix_event_count
        .checked_add(journal.tail.len())
        .ok_or_else(|| StorageError::Conflict("EventLog/Outbox journal 长度溢出".into()))?;
    if log.len() == journal.prefix_event_count {
        log.append_batch(&journal.tail)
            .map_err(StorageError::Core)?;
    } else if log.len() != committed_len
        || log.events()[journal.prefix_event_count..] != journal.tail
    {
        return Err(StorageError::Conflict(
            "EventLog/Outbox 事务 journal 与已落盘 EventLog 尾部不匹配".into(),
        ));
    }

    match journal.max_events_per_segment {
        Some(events_per_segment) => SegmentedEventLogStore::new(root, events_per_segment)?
            .write_unlocked(&journal.log_name, &log)?,
        None => EventLogFileStore::new(root).write_unlocked(&journal.log_name, &log)?,
    };
    let outbox = FileOutboxStore::new(root);
    for event in journal.outbox_events {
        outbox.append_unlocked(event)?;
    }
    std::fs::remove_file(&journal_path).map_err(|error| {
        StorageError::Io(format!(
            "清理已完成的 EventLog/Outbox 事务 journal 失败: {error}"
        ))
    })?;
    Ok(())
}

/// Commit a file-backed EventLog and its Outbox projection as one recoverable transaction.
/// Readers and writers share one cross-process lock, and a durable redo journal closes the
/// process-crash window between replacing the log and publishing all Outbox records.
pub fn write_file_event_log_with_outbox(
    root: impl AsRef<Path>,
    name: &str,
    log: &EventLog,
    projection_cursor: u64,
    max_events_per_segment: Option<usize>,
) -> Result<PathBuf, StorageError> {
    let root = root.as_ref();
    let _lock = acquire_file_event_outbox_lock(root)?;
    recover_file_event_outbox_journal(root)?;
    validate_event_log_name(name)?;
    validate_event_log(log)?;
    if max_events_per_segment == Some(0) {
        return Err(StorageError::Conflict(
            "事件日志 segment 大小必须为正".into(),
        ));
    }
    let existing = match max_events_per_segment {
        Some(events_per_segment) => {
            SegmentedEventLogStore::new(root, events_per_segment)?.read_if_exists_unlocked(name)?
        }
        None => EventLogFileStore::new(root).read_if_exists_unlocked(name)?,
    };
    let prefix_event_count = existing.as_ref().map_or(0, EventLog::len);
    if prefix_event_count > log.len()
        || existing.as_ref().is_some_and(|existing| {
            existing
                .events()
                .iter()
                .zip(log.events())
                .any(|(old, new)| old != new)
        })
    {
        return Err(StorageError::NonAppendOnly(name.into()));
    }
    let prefix_digest = existing
        .as_ref()
        .map_or_else(|| EventLog::new().digest(), EventLog::digest);
    let tail = log.events()[prefix_event_count..].to_vec();
    let outbox_events = project_event_log_to_outbox(name, log, projection_cursor)?;
    let journal = FileEventOutboxJournal {
        schema_version: 1,
        log_name: name.into(),
        prefix_event_count,
        prefix_digest,
        tail,
        max_events_per_segment,
        outbox_events,
    };
    write_state_json(root, &root.join(FILE_EVENT_OUTBOX_JOURNAL), &journal)?;
    if let Err(error) = recover_file_event_outbox_journal(root) {
        return Err(StorageError::CommittedButRecoveryPending(format!(
            "EventLog {name} 的 EventLog/Outbox 事务 journal 已提交，恢复仍待完成: {error:?}"
        )));
    }
    match max_events_per_segment {
        Some(events_per_segment) => {
            SegmentedEventLogStore::new(root, events_per_segment)?.manifest_path(name)
        }
        None => EventLogFileStore::new(root).path(name),
    }
}

impl EventLogFileStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn write(&self, name: &str, log: &EventLog) -> Result<PathBuf, StorageError> {
        let _lock = acquire_file_event_outbox_lock(&self.root)?;
        recover_file_event_outbox_journal(&self.root)?;
        self.write_unlocked(name, log)
    }

    pub(crate) fn write_unlocked(
        &self,
        name: &str,
        log: &EventLog,
    ) -> Result<PathBuf, StorageError> {
        let path = self.path(name)?;
        std::fs::create_dir_all(&self.root).map_err(|error| {
            StorageError::Io(format!(
                "创建 EventLog 目录 {} 失败: {error}",
                self.root.display()
            ))
        })?;
        let lock_path = self.root.join(format!(".{name}.write.lock"));
        let _lock = acquire_storage_lock(lock_path.clone()).map_err(|error| {
            StorageError::Io(format!(
                "获取 EventLog 写锁 {} 失败: {error:?}",
                lock_path.display()
            ))
        })?;
        if path.exists() {
            let existing = self.read_unlocked(name).map_err(|error| {
                StorageError::Io(format!(
                    "读取现有 EventLog {} 失败: {error:?}",
                    path.display()
                ))
            })?;
            if existing.len() > log.len()
                || existing
                    .events()
                    .iter()
                    .zip(log.events())
                    .any(|(old, new)| old != new)
            {
                return Err(StorageError::NonAppendOnly(name.into()));
            }
        }
        let content = log.to_json().map_err(StorageError::Core)?;
        // 崩溃安全的临时文件+rename 一律复用 crate 内唯一的原子替换 helper。
        write_atomic_path(&path, &self.root, &content)?;
        Ok(path)
    }

    pub fn read(&self, name: &str) -> Result<EventLog, StorageError> {
        let _lock = acquire_file_event_outbox_lock(&self.root)?;
        recover_file_event_outbox_journal(&self.root)?;
        self.read_unlocked(name)
    }

    fn read_unlocked(&self, name: &str) -> Result<EventLog, StorageError> {
        let path = self.path(name)?;
        let content = std::fs::read_to_string(&path).map_err(|error| {
            StorageError::Io(format!("读取 EventLog {} 失败: {error}", path.display()))
        })?;
        EventLog::from_json(&content).map_err(StorageError::Core)
    }

    /// 读取一个可选的事件日志；首次启动时不存在文件不视为错误。
    ///
    /// 运行时编排器需要区分“首次启动”和“已有日志损坏”。因此不能用
    /// `read(...).unwrap_or_default()` 把 JSON/校验错误吞掉。
    pub fn read_if_exists(&self, name: &str) -> Result<Option<EventLog>, StorageError> {
        let _lock = acquire_file_event_outbox_lock(&self.root)?;
        recover_file_event_outbox_journal(&self.root)?;
        self.read_if_exists_unlocked(name)
    }

    pub(crate) fn read_if_exists_unlocked(
        &self,
        name: &str,
    ) -> Result<Option<EventLog>, StorageError> {
        let path = self.path(name)?;
        match std::fs::read_to_string(path) {
            Ok(content) => EventLog::from_json(&content)
                .map(Some)
                .map_err(StorageError::Core),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(StorageError::Io(error.to_string())),
        }
    }

    pub fn list(&self) -> Result<Vec<PathBuf>, StorageError> {
        let mut paths = Vec::new();
        let entries = match std::fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(paths),
            Err(error) => return Err(StorageError::Io(error.to_string())),
        };
        for entry in entries {
            let path = entry
                .map_err(|error| StorageError::Io(error.to_string()))?
                .path();
            if path.extension().and_then(|ext| ext.to_str()) == Some("json") {
                paths.push(path);
            }
        }
        paths.sort();
        Ok(paths)
    }

    fn path(&self, name: &str) -> Result<PathBuf, StorageError> {
        if name.is_empty()
            || name.contains('/')
            || name.contains('\\')
            || name.contains("..")
            || !name
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
        {
            return Err(StorageError::InvalidName(name.into()));
        }
        Ok(self.root.join(format!("{name}.json")))
    }
}

impl EventLogStore for SegmentedEventLogStore {
    fn save(&self, name: &str, log: &EventLog) -> QxResult<()> {
        self.validate_save_request(name, log)?;
        self.write(name, log).map(|_| ()).map_err(Into::into)
    }

    fn load(&self, name: &str) -> QxResult<EventLog> {
        self.validate_load_request(name)?;
        self.read(name).map_err(Into::into)
    }
}

/// 给恢复编排器用的轻量接口，隐藏具体文件目录。
pub trait EventLogStore {
    fn validate_save_request(&self, name: &str, log: &EventLog) -> QxResult<()> {
        validate_event_log_name(name)?;
        validate_event_log(log)?;
        Ok(())
    }

    fn validate_load_request(&self, name: &str) -> QxResult<()> {
        validate_event_log_name(name)?;
        Ok(())
    }

    fn save(&self, name: &str, log: &EventLog) -> QxResult<()>;
    fn load(&self, name: &str) -> QxResult<EventLog>;
}

impl EventLogStore for EventLogFileStore {
    fn save(&self, name: &str, log: &EventLog) -> QxResult<()> {
        self.validate_save_request(name, log)?;
        self.write(name, log).map(|_| ()).map_err(Into::into)
    }

    fn load(&self, name: &str) -> QxResult<EventLog> {
        self.validate_load_request(name)?;
        self.read(name).map_err(Into::into)
    }
}

/// 已经提交的交易事实等待投递到消息系统的出站事件。
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct OutboxEvent {
    pub event_id: String,
    pub topic: String,
    pub partition_key: String,
    pub sequence: u64,
    #[serde(default = "default_outbox_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub trace_id: String,
    pub payload: String,
    pub created_ts: u64,
    #[serde(default)]
    pub attempts: u32,
}

impl OutboxEvent {
    /// 当前唯一在写的 Outbox schema 版本。更高的版本意味着“未来的写入者”，
    /// 三个后端（文件 / SQLite / PostgreSQL）必须在同一处拒绝，故校验放在这里，
    /// 文件信封与数据库后端都复用本函数（P1c §4.9）。
    pub const LATEST_SCHEMA_VERSION: u32 = 1;

    pub fn validate(&self) -> Result<(), StorageError> {
        if self.event_id.trim().is_empty()
            || self.topic.trim().is_empty()
            || self.partition_key.trim().is_empty()
            || self.payload.is_empty()
            || self.schema_version == 0
        {
            return Err(StorageError::Conflict(
                "Outbox event_id、topic、partition_key、schema_version 和 payload 不能为空".into(),
            ));
        }
        if self.schema_version > Self::LATEST_SCHEMA_VERSION {
            return Err(StorageError::Conflict(format!(
                "Outbox schema_version 过新: {} > {}",
                self.schema_version,
                Self::LATEST_SCHEMA_VERSION
            )));
        }
        validate_outbox_name(&self.event_id, "event_id")?;
        validate_outbox_name(&self.topic, "topic")
    }

    /// 比较事件事实本身；`attempts` 是 relay 的可变投递元数据，不参与幂等判断。
    pub fn same_fact(&self, other: &Self) -> bool {
        self.event_id == other.event_id
            && self.topic == other.topic
            && self.partition_key == other.partition_key
            && self.sequence == other.sequence
            && self.schema_version == other.schema_version
            && self.trace_id == other.trace_id
            && self.payload == other.payload
            && self.created_ts == other.created_ts
    }
}

/// 把 EventLog 的 `[projection_cursor, +∞)` 区间投影成 Outbox 事件。
/// `partition_key` 是稳定的来源日志名，`sequence` 携带 EventLog 事件序号；
/// correlation id 只作为 trace id，不参与消息分区。EventLog 当前按时间/优先级/序号排序，
/// 尚未承诺 append 顺序上的序号严格单调。已持久化的旧 Outbox 仍可按旧分区消费，
/// consumer 的全局 `event_id` 集合在过渡期间继续保护跨分区重复。
/// 游标前先在序号上过滤再序列化：先全量序列化后按游标丢弃会让每笔追加都为已投递的事实
/// 付一遍 serde 与 `validate`，代价随日志长度线性增长。
pub fn project_event_log_to_outbox(
    log_name: &str,
    log: &EventLog,
    projection_cursor: u64,
) -> Result<Vec<OutboxEvent>, StorageError> {
    validate_segment_name(log_name)?;
    log.validate().map_err(StorageError::Core)?;
    log.events()
        .iter()
        .filter(|event| event.seq >= projection_cursor)
        .map(|event| {
            let outbox = OutboxEvent {
                event_id: format!("{log_name}:{}", event.seq),
                topic: "qx.eventlog".into(),
                partition_key: log_name.into(),
                sequence: event.seq,
                schema_version: OutboxEvent::LATEST_SCHEMA_VERSION,
                trace_id: event.correlation_id.clone(),
                payload: serde_json::to_string(event).map_err(|error| {
                    StorageError::Io(format!("EventLog Outbox 序列化失败: {error}"))
                })?,
                created_ts: event.ts,
                attempts: 0,
            };
            outbox.validate()?;
            Ok(outbox)
        })
        .collect()
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct OutboxLease {
    pub event_id: String,
    pub owner: String,
    pub expires_ts: u64,
    #[serde(default = "default_fencing_token")]
    pub fencing_token: u64,
}

/// 一条 Outbox 事件最多被 relay 尝试投递多少次；用尽后它不再被端出，而是留在
/// outbox 里等人工确认（V11 K2）。
///
/// 修前的形状：`retry` 只把 `attempts` 加一、删掉租约，`available` 只看租约定不看
/// `attempts`，于是一条永远发不出去的事件每轮都被重新端出，并按 `created_ts` 排在最前
/// 挤住整条尾巴（`pump_once` 取最旧的 `limit` 条）——头部一个毒事件就让尾部全部事件
/// 无限期停摆，relay 也以固定节拍空转。消费者侧早就有 `max_attempts` + 死信，出站侧缺
/// 同款，这是同族缺陷的另一半。
///
/// 计数口径放在这里而不是三本后端的 SQL 里：判据只有一个出口，文件 / SQLite /
/// PostgreSQL 交回的候选集形状不变，改的是 relay 的取用规则。
pub const OUTBOX_MAX_ATTEMPTS: u32 = 8;

/// 尝试次数是否已经用尽投递预算。用尽的事件不再被 relay 投递，但仍留在 outbox 里可见。
pub const fn outbox_exhausted(attempts: u32) -> bool {
    attempts >= OUTBOX_MAX_ATTEMPTS
}

/// 文件、SQLite、PostgreSQL 和 MQ relay 共用的出站事件语义。
pub trait OutboxStore: Send + Sync {
    /// 追加前的协议无关事实校验；后端在进入各自事务/锁之前调用此默认步骤。
    fn validate_append_request(&self, event: &OutboxEvent) -> Result<(), StorageError> {
        event.validate()
    }

    fn validate_existing_event(
        existing: &OutboxEvent,
        incoming: &OutboxEvent,
    ) -> Result<(), StorageError> {
        if existing.same_fact(incoming) {
            return Ok(());
        }
        Err(StorageError::Conflict(format!(
            "event_id {} 已被不同 Outbox 事件占用",
            incoming.event_id
        )))
    }

    /// Claim 的协议无关参数校验；事件存在性仍由各后端按自身存储执行。
    fn validate_claim_request(
        &self,
        event_id: &str,
        owner: &str,
        lease_seconds: u64,
    ) -> Result<(), StorageError> {
        validate_outbox_name(event_id, "event_id")?;
        if owner.trim().is_empty() || lease_seconds == 0 {
            return Err(StorageError::Conflict(
                "Outbox worker 和租约时长不能为空".into(),
            ));
        }
        Ok(())
    }

    fn validate_finish_request(&self, event_id: &str) -> Result<(), StorageError> {
        validate_outbox_name(event_id, "event_id")
    }

    fn append_outbox(&self, event: OutboxEvent) -> Result<(), StorageError>;
    /// 端出至多 `limit` 条可投递的事件：已持有有效租约的、以及**已用尽投递预算的**都排到最后，
    /// 后者仍留在候选集里等人工 `claim`/`ack`（K2 的出口），只是不再占住页首。
    /// `limit` 传 [`usize::MAX`] 表示读全量（运维列面），relay 传它自己的投递预算。
    fn available_outbox(&self, now: u64, limit: usize) -> Result<Vec<OutboxEvent>, StorageError>;
    /// 停在投递预算外的事件条数。这是状态量而不是本轮观察值：候选集被 `limit` 截断后，
    /// 逐行数出来的条数会随页数漂移，运维面上「有几条发不出去」必须由这条不问页数的读给出。
    fn count_parked_outbox(&self) -> Result<u64, StorageError>;
    fn claim_outbox(
        &self,
        event_id: &str,
        owner: &str,
        now: u64,
        lease_seconds: u64,
    ) -> Result<OutboxLease, StorageError>;
    fn ack_outbox(
        &self,
        event_id: &str,
        owner: &str,
        fencing_token: u64,
        now: u64,
    ) -> Result<(), StorageError>;
    fn retry_outbox(
        &self,
        event_id: &str,
        owner: &str,
        fencing_token: u64,
        now: u64,
    ) -> Result<(), StorageError>;
}

/// MQ/HTTP/Webhook 等真实投递器的最小边界。发布成功后 relay 才确认 Outbox，
/// 因而天然是 at-least-once；消费者必须使用 `event_id` 幂等。
pub trait OutboxPublisher: Send + Sync {
    fn publish(&self, event: &OutboxEvent) -> Result<(), String>;
}

#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub struct OutboxRelayReport {
    pub scanned: u64,
    pub published: u64,
    pub retried: u64,
    pub lease_conflicts: u64,
    pub publish_failures: u64,
    /// 库里当前有几条已用尽投递预算、因而不再被尝试（V11 K2 计数、R7-d 改成不问页数的状态量）。
    pub parked: u64,
    pub last_error: Option<String>,
}

/// 通用 Outbox relay。它不关心 NATS、Redpanda 或 HTTP 的具体 SDK，负责保证
/// claim → publish → ack 的生命周期；发布失败只释放租约并递增 attempts，而 attempts 到达
/// [`OUTBOX_MAX_ATTEMPTS`] 的事件由 relay 跳过、由 [`OutboxStore::count_parked_outbox`] 数出来，
/// 既不再阻断后面的事件，也不占据每一轮的读取页数。
pub struct OutboxRelay<S, P> {
    store: S,
    publisher: P,
    owner: String,
    lease_seconds: u64,
}

impl<S, P> OutboxRelay<S, P>
where
    S: OutboxStore,
    P: OutboxPublisher,
{
    pub fn new(
        store: S,
        publisher: P,
        owner: impl Into<String>,
        lease_seconds: u64,
    ) -> Result<Self, StorageError> {
        let owner = owner.into();
        if owner.trim().is_empty() || lease_seconds == 0 {
            return Err(StorageError::Conflict(
                "Outbox relay owner 和租约时长不能为空".into(),
            ));
        }
        Ok(Self {
            store,
            publisher,
            owner,
            lease_seconds,
        })
    }

    pub fn pump_once(&self, now: u64, limit: usize) -> Result<OutboxRelayReport, StorageError> {
        if limit == 0 {
            return Ok(OutboxRelayReport::default());
        }
        // 停摆条数问的是「库里现在有几条发不出去」而不是这一页数到几条（V11 R7-d）：少报等于毒事件在运维面上消失。
        let parked = self.store.count_parked_outbox()?;
        let empty = OutboxRelayReport::default();
        let mut report = OutboxRelayReport { parked, ..empty };
        // 页数上界只有 store 那一处读：这里再数一遍 `delivered >= limit` 是一份走不到的第二判据
        // ——三本后端的 LIMIT 由跨后端契约用例钉住，relay 只负责「端上来的这一页逐条投递」。
        for event in self.store.available_outbox(now, limit)? {
            if outbox_exhausted(event.attempts) {
                continue;
            }
            report.scanned += 1;
            let lease =
                match self
                    .store
                    .claim_outbox(&event.event_id, &self.owner, now, self.lease_seconds)
                {
                    Ok(lease) => lease,
                    Err(StorageError::LeaseHeld { .. }) => {
                        report.lease_conflicts += 1;
                        continue;
                    }
                    Err(error) => return Err(error),
                };
            match self.publisher.publish(&event) {
                Ok(()) => {
                    self.store.ack_outbox(
                        &event.event_id,
                        &self.owner,
                        lease.fencing_token,
                        now,
                    )?;
                    report.published += 1;
                }
                Err(error) => {
                    self.store.retry_outbox(
                        &event.event_id,
                        &self.owner,
                        lease.fencing_token,
                        now,
                    )?;
                    report.publish_failures += 1;
                    report.last_error = Some(error);
                    report.retried += 1;
                }
            }
        }
        Ok(report)
    }
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct ConsumerCheckpoint {
    pub group_id: String,
    pub topic: String,
    pub partition_key: String,
    pub offset: u64,
    pub event_id: String,
    pub updated_ts: u64,
}

impl ConsumerCheckpoint {
    pub fn validate(&self) -> Result<(), StorageError> {
        for (value, field) in [
            (&self.group_id, "group_id"),
            (&self.topic, "topic"),
            (&self.partition_key, "partition_key"),
            (&self.event_id, "event_id"),
        ] {
            validate_outbox_name(value, field)?;
        }
        Ok(())
    }
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct DeadLetterRecord {
    pub group_id: String,
    pub topic: String,
    pub partition_key: String,
    pub event_id: String,
    pub offset: u64,
    pub attempts: u32,
    pub error: String,
    pub failed_ts: u64,
    pub event: OutboxEvent,
}

impl DeadLetterRecord {
    pub fn validate(&self) -> Result<(), StorageError> {
        ConsumerCheckpoint {
            group_id: self.group_id.clone(),
            topic: self.topic.clone(),
            partition_key: self.partition_key.clone(),
            offset: self.offset,
            event_id: self.event_id.clone(),
            updated_ts: self.failed_ts,
        }
        .validate()?;
        self.event.validate()
    }

    pub fn validate_for(&self, checkpoint: &ConsumerCheckpoint) -> Result<(), StorageError> {
        self.validate()?;
        if self.group_id != checkpoint.group_id
            || self.topic != checkpoint.topic
            || self.partition_key != checkpoint.partition_key
            || self.event_id != checkpoint.event_id
            || self.offset != checkpoint.offset
        {
            return Err(StorageError::Conflict(
                "dead-letter record 与 consumer checkpoint 不一致".into(),
            ));
        }
        Ok(())
    }
}

/// A deterministic projection produced by an in-process consumer reducer.
///
/// The projection is deliberately a durable JSON value rather than an
/// arbitrary callback into a database. Concrete SQLite/PostgreSQL stores write
/// this record and the processed marker/checkpoint in one transaction. This
/// gives reducers a safe reference implementation for the
/// "business projection + consumer offset" atomicity boundary; an external
/// process handler remains at-least-once and must own its own transaction.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct ConsumerProjection {
    pub group_id: String,
    pub projection_key: String,
    pub topic: String,
    pub partition_key: String,
    pub offset: u64,
    pub event_id: String,
    pub payload: String,
    pub updated_ts: u64,
}

impl ConsumerProjection {
    pub fn for_checkpoint(
        checkpoint: &ConsumerCheckpoint,
        projection_key: impl Into<String>,
        payload: impl Into<String>,
    ) -> Self {
        Self {
            group_id: checkpoint.group_id.clone(),
            projection_key: projection_key.into(),
            topic: checkpoint.topic.clone(),
            partition_key: checkpoint.partition_key.clone(),
            offset: checkpoint.offset,
            event_id: checkpoint.event_id.clone(),
            payload: payload.into(),
            updated_ts: checkpoint.updated_ts,
        }
    }

    pub fn validate_for(&self, checkpoint: &ConsumerCheckpoint) -> Result<(), StorageError> {
        checkpoint.validate()?;
        for (value, field) in [
            (&self.group_id, "projection.group_id"),
            (&self.projection_key, "projection_key"),
            (&self.topic, "projection.topic"),
            (&self.partition_key, "projection.partition_key"),
            (&self.event_id, "projection.event_id"),
        ] {
            validate_outbox_name(value, field)?;
        }
        if self.group_id != checkpoint.group_id
            || self.topic != checkpoint.topic
            || self.partition_key != checkpoint.partition_key
            || self.offset != checkpoint.offset
            || self.event_id != checkpoint.event_id
            || self.updated_ts != checkpoint.updated_ts
        {
            return Err(StorageError::Conflict(
                "consumer projection 与 checkpoint 不一致".into(),
            ));
        }
        if self.payload.len() > 16 * 1024 * 1024 {
            return Err(StorageError::Conflict(
                "consumer projection payload 超过 16 MiB".into(),
            ));
        }
        serde_json::from_str::<serde_json::Value>(&self.payload).map_err(|error| {
            StorageError::Conflict(format!("consumer projection JSON 非法: {error}"))
        })?;
        Ok(())
    }
}

/// Storage boundary for reducers that need a durable projection and the
/// consumer checkpoint to commit atomically. The read method is intentionally
/// small: domain reducers can deserialize the projection into their own model
/// without coupling qx-storage to business tables.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum ConsumerOutcome {
    Applied,
    Duplicate,
    Retried { error: String },
    DeadLettered,
}

pub struct ConsumerEngine<S> {
    store: S,
    group_id: String,
    /// P1c（§4.9）：重试判定收敛到 `qx-core` 统一策略（仅计次，无延时）。
    retry_policy: retry::RetryPolicy,
}

impl<S> ConsumerEngine<S>
where
    S: ConsumerStateStore,
{
    pub fn new(
        store: S,
        group_id: impl Into<String>,
        max_attempts: u32,
    ) -> Result<Self, StorageError> {
        let group_id = group_id.into();
        validate_outbox_name(&group_id, "group_id")?;
        if max_attempts == 0 {
            return Err(StorageError::Conflict(
                "consumer max_attempts 必须大于 0".into(),
            ));
        }
        Ok(Self {
            store,
            group_id,
            retry_policy: retry::RetryPolicy::attempts_only(max_attempts),
        })
    }

    pub fn consume<F>(
        &self,
        event: &OutboxEvent,
        offset: u64,
        delivery_attempt: u32,
        now: u64,
        handler: F,
    ) -> Result<ConsumerOutcome, StorageError>
    where
        F: FnOnce(&OutboxEvent) -> Result<(), String>,
    {
        event.validate()?;
        if self.store.is_processed(&self.group_id, &event.event_id)? {
            return Ok(ConsumerOutcome::Duplicate);
        }
        let checkpoint = ConsumerCheckpoint {
            group_id: self.group_id.clone(),
            topic: event.topic.clone(),
            partition_key: event.partition_key.clone(),
            offset,
            event_id: event.event_id.clone(),
            updated_ts: now,
        };
        checkpoint.validate()?;
        if let Some(previous) =
            self.store
                .load_checkpoint(&self.group_id, &event.topic, &event.partition_key)?
        {
            if previous.offset > offset {
                return Err(StorageError::Conflict(format!(
                    "consumer checkpoint 回退: {} > {}",
                    previous.offset, offset
                )));
            }
        }
        if let Err(error) = handler(event) {
            if self.retry_policy.should_retry(delivery_attempt) {
                return Ok(ConsumerOutcome::Retried { error });
            }
            self.store.append_dead_letter(DeadLetterRecord {
                group_id: self.group_id.clone(),
                topic: event.topic.clone(),
                partition_key: event.partition_key.clone(),
                event_id: event.event_id.clone(),
                offset,
                attempts: delivery_attempt,
                error,
                failed_ts: now,
                event: event.clone(),
            })?;
            // Dead-lettering is a terminal source-consumer decision. Persist the
            // processed marker/checkpoint as well, so a broker can acknowledge
            // the source message without redelivering it forever. The complete
            // failed event remains available through `dead_letters`.
            self.store.commit_processed(checkpoint)?;
            return Ok(ConsumerOutcome::DeadLettered);
        }
        self.store.commit_processed(checkpoint)?;
        Ok(ConsumerOutcome::Applied)
    }

    /// Consume through the atomic projection boundary. The reducer computes a
    /// deterministic projection; the storage backend commits that projection,
    /// processed event id and checkpoint in one unit. This is the supported
    /// in-process path when a business read model must not get ahead of (or
    /// fall behind) its consumer offset.
    pub fn consume_with_projection<F>(
        &self,
        event: &OutboxEvent,
        offset: u64,
        delivery_attempt: u32,
        now: u64,
        handler: F,
    ) -> Result<ConsumerOutcome, StorageError>
    where
        S: TransactionalConsumerStateStore,
        F: FnOnce(&OutboxEvent, &ConsumerCheckpoint) -> Result<ConsumerProjection, String>,
    {
        event.validate()?;
        if self.store.is_processed(&self.group_id, &event.event_id)? {
            return Ok(ConsumerOutcome::Duplicate);
        }
        let checkpoint = ConsumerCheckpoint {
            group_id: self.group_id.clone(),
            topic: event.topic.clone(),
            partition_key: event.partition_key.clone(),
            offset,
            event_id: event.event_id.clone(),
            updated_ts: now,
        };
        checkpoint.validate()?;
        if let Some(previous) =
            self.store
                .load_checkpoint(&self.group_id, &event.topic, &event.partition_key)?
        {
            if previous.offset > offset {
                return Err(StorageError::Conflict(format!(
                    "consumer checkpoint 回退: {} > {}",
                    previous.offset, offset
                )));
            }
        }
        let projection = match handler(event, &checkpoint) {
            Ok(projection) => projection,
            Err(error) => {
                if self.retry_policy.should_retry(delivery_attempt) {
                    return Ok(ConsumerOutcome::Retried { error });
                }
                let record = DeadLetterRecord {
                    group_id: self.group_id.clone(),
                    topic: event.topic.clone(),
                    partition_key: event.partition_key.clone(),
                    event_id: event.event_id.clone(),
                    offset,
                    attempts: delivery_attempt,
                    error,
                    failed_ts: now,
                    event: event.clone(),
                };
                self.store
                    .append_dead_letter_and_commit(record, checkpoint)?;
                return Ok(ConsumerOutcome::DeadLettered);
            }
        };
        projection.validate_for(&checkpoint)?;
        self.store
            .commit_processed_with_projection(checkpoint, projection)?;
        Ok(ConsumerOutcome::Applied)
    }
}

fn validate_outbox_name(value: &str, field: &str) -> Result<(), StorageError> {
    if value.is_empty()
        || value.len() > 240
        || value.contains('/')
        || value.contains('\\')
        || value.contains("..")
        || !value
            .chars()
            .all(|item| item.is_ascii_alphanumeric() || matches!(item, '-' | '_' | '.' | ':' | '@'))
    {
        return Err(StorageError::InvalidName(format!("Outbox {field} 非法")));
    }
    Ok(())
}

fn outbox_file_key(value: &str) -> String {
    value
        .as_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn validate_outbox_lease(
    lease: &OutboxLease,
    event_id: &str,
    owner: &str,
    fencing_token: u64,
    now: u64,
) -> Result<(), StorageError> {
    if lease.event_id != event_id || lease.owner != owner || lease.fencing_token != fencing_token {
        return Err(StorageError::Unauthorized(format!(
            "Outbox event_id {event_id} 的 worker 或 fencing token 无效"
        )));
    }
    if lease.expires_ts <= now {
        return Err(StorageError::LeaseExpired { run_id: 0 });
    }
    Ok(())
}

fn default_outbox_schema_version() -> u32 {
    1
}

// --- P1c（§4.9）：crate 根负载类型的信封声明 ------------------------------
//
// 序列化、版本拒绝、损坏拒绝与原子替换的唯一实现都在 `state_envelope`；这里只声明
// 留在 crate 根的载荷类型（OutboxEvent/OutboxLease/QueuedJob/JobLease）的文案主体与
// （如有）内嵌版本字段。`FileConsumerState` 的声明随其存储一并迁入 `file::consumers`。
// 磁盘格式与迁移前逐字节一致：首代没有版本 key 的负载保持
// `embedded_schema_version() == None`，不就地补 key。

impl JsonStateEnvelope for OutboxEvent {
    const LABEL: &'static str = "Outbox 事件";
    const SUPPORTED_SCHEMA_VERSION: u32 = Self::LATEST_SCHEMA_VERSION;

    fn embedded_schema_version(&self) -> Option<u32> {
        Some(self.schema_version)
    }

    fn validate_loaded(&self) -> Result<(), StorageError> {
        self.validate()
    }
}

impl JsonStateEnvelope for FileEventOutboxJournal {
    const LABEL: &'static str = "EventLog/Outbox 事务 journal";

    fn embedded_schema_version(&self) -> Option<u32> {
        Some(self.schema_version)
    }

    fn validate_loaded(&self) -> Result<(), StorageError> {
        validate_event_log_name(&self.log_name)?;
        if self
            .max_events_per_segment
            .is_some_and(|events_per_segment| events_per_segment == 0)
        {
            return Err(StorageError::Conflict(
                "EventLog/Outbox journal 的 segment 大小必须为正".into(),
            ));
        }
        for event in &self.outbox_events {
            event.validate()?;
        }
        Ok(())
    }
}

impl JsonStateEnvelope for OutboxLease {
    const LABEL: &'static str = "Outbox 租约";
}

impl JsonStateEnvelope for QueuedJob {
    const LABEL: &'static str = "任务";

    fn validate_loaded(&self) -> Result<(), StorageError> {
        self.validate()
    }
}

impl JsonStateEnvelope for JobLease {
    const LABEL: &'static str = "任务租约";
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct QueuedJob {
    pub job: JobSpec,
    pub run: JobRun,
    pub enqueued_ts: u64,
}

impl QueuedJob {
    fn validate(&self) -> Result<(), StorageError> {
        self.job
            .validate()
            .map_err(|error| StorageError::Conflict(format!("队列 JobSpec 非法: {error:?}")))?;
        if self.run.job_id != self.job.job_id
            || self.run.run_id != self.job.stable_key(&self.run.trading_day)
            || !matches!(self.run.status, JobStatus::Running)
        {
            return Err(StorageError::Conflict(
                "队列任务与 JobRun 身份不一致".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct JobLease {
    pub run_id: u64,
    pub owner: String,
    pub expires_ts: u64,
    #[serde(default = "default_fencing_token")]
    pub fencing_token: u64,
}

/// 可恢复的控制命令队列。它只负责命令的排队、租约与确认，
/// 不执行交易副作用；执行结果仍必须回写 `ControlPlane` 和 EventLog。
///
/// 文件后端用于单机/开发部署，生产多进程或多节点可替换为 SQLite/MQ，
/// 但必须保留 command_id 幂等、租约过期接管和 fencing token 语义。
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct QueuedControlCommand {
    pub command: ControlCommand,
    pub enqueued_ts: u64,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct ControlCommandLease {
    pub command_id: u64,
    pub owner: String,
    pub expires_ts: u64,
    #[serde(default = "default_fencing_token")]
    pub fencing_token: u64,
}

#[derive(Clone, Debug)]
pub struct ControlCommandQueue {
    root: PathBuf,
}

impl ControlCommandQueue {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn enqueue(
        &self,
        command: ControlCommand,
        enqueued_ts: u64,
    ) -> Result<PathBuf, StorageError> {
        self.validate_enqueue_request(&command)?;
        let queued = QueuedControlCommand {
            command,
            enqueued_ts,
        };
        let path = self.command_path(queued.command.command_id)?;
        self.ensure_dirs()?;
        let _capacity_lock = acquire_storage_lock(self.root.join(".enqueue.lock"))?;
        let _enqueue_lock = acquire_storage_lock(
            self.root
                .join("commands")
                .join(format!("{}.enqueue.lock", queued.command.command_id)),
        )?;
        if path.exists() {
            let existing = self.read_json::<QueuedControlCommand>(&path)?;
            self.validate_existing_command(&existing.command, &queued.command)?;
            return Ok(path);
        }
        let pending_count = self.pending_count()?;
        if pending_count >= DEFAULT_MAX_PENDING_CONTROL_COMMANDS {
            return Err(StorageError::Conflict(format!(
                "ControlCommandQueue pending capacity reached: {pending_count}/{}",
                DEFAULT_MAX_PENDING_CONTROL_COMMANDS
            )));
        }
        write_atomic_path(
            &path,
            &self.root,
            &serde_json::to_string(&queued)
                .map_err(|error| StorageError::Io(format!("控制命令序列化失败: {error}")))?,
        )?;
        Ok(path)
    }

    pub fn pending(&self) -> Result<Vec<QueuedControlCommand>, StorageError> {
        let dir = self.root.join("commands");
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(StorageError::Io(error.to_string())),
        };
        let mut commands = Vec::new();
        for entry in entries {
            let path = entry
                .map_err(|error| StorageError::Io(error.to_string()))?
                .path();
            if path.extension().and_then(|ext| ext.to_str()) == Some("json")
                && !path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.ends_with(".lease.json"))
            {
                let queued: QueuedControlCommand = self.read_json(&path)?;
                queued.command.validate().map_err(|error| {
                    StorageError::Conflict(format!("队列控制命令非法: {error:?}"))
                })?;
                commands.push(queued);
            }
        }
        commands.sort_by(crate::control_queue::compare_control_command_order);
        Ok(commands)
    }

    fn pending_count(&self) -> Result<usize, StorageError> {
        let dir = self.root.join("commands");
        let mut entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(StorageError::Io(error.to_string())),
        };
        entries.try_fold(0usize, |count, entry| {
            let path = entry
                .map_err(|error| StorageError::Io(error.to_string()))?
                .path();
            let is_pending_command = path.extension().and_then(|ext| ext.to_str()) == Some("json")
                && !path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.ends_with(".lease.json"));
            Ok(count + usize::from(is_pending_command))
        })
    }

    pub fn available(&self, now: u64) -> Result<Vec<QueuedControlCommand>, StorageError> {
        let mut available = Vec::new();
        for command in self.pending()? {
            let lease_path = self.lease_path(command.command.command_id)?;
            let is_available = if !lease_path.exists() {
                true
            } else {
                self.read_json::<ControlCommandLease>(&lease_path)?
                    .expires_ts
                    <= now
            };
            if is_available {
                available.push(command);
            }
        }
        Ok(available)
    }

    pub fn claim(
        &self,
        command_id: u64,
        owner: &str,
        now: u64,
        lease_seconds: u64,
    ) -> Result<ControlCommandLease, StorageError> {
        self.validate_claim_request(command_id, owner, lease_seconds)?;
        self.ensure_dirs()?;
        let _claim_lock = self.acquire_claim_lock(command_id)?;
        let command_path = self.command_path(command_id)?;
        if !command_path.exists() {
            return Err(StorageError::NotFound(format!("command_id {command_id}")));
        }
        let lease_path = self.lease_path(command_id)?;
        let current = if lease_path.exists() {
            let current: ControlCommandLease = self.read_json(&lease_path)?;
            if current.expires_ts <= now {
                std::fs::remove_file(&lease_path)
                    .map_err(|error| StorageError::Io(error.to_string()))?;
            }
            Some(crate::lease_rules::LeaseSnapshot {
                owner: current.owner,
                expires_ts: current.expires_ts,
                fencing_token: current.fencing_token,
            })
        } else {
            None
        };
        let fencing_token =
            crate::lease_rules::claim_fencing_token(current.as_ref(), owner, now, command_id)?;
        let lease = ControlCommandLease {
            command_id,
            owner: owner.into(),
            expires_ts: now.saturating_add(lease_seconds),
            fencing_token,
        };
        if current.as_ref().is_some_and(|lease| lease.expires_ts > now) {
            write_atomic_path(
                &lease_path,
                &self.root,
                &serde_json::to_string(&lease)
                    .map_err(|error| StorageError::Io(error.to_string()))?,
            )?;
            return Ok(lease);
        }
        let mut file = std::fs::OpenOptions::new();
        file.write(true).create_new(true);
        let mut handle = file.open(&lease_path).map_err(|error| match error.kind() {
            std::io::ErrorKind::AlreadyExists => StorageError::LeaseHeld {
                run_id: command_id,
                owner: "concurrent-worker".into(),
            },
            _ => StorageError::Io(error.to_string()),
        })?;
        let content =
            serde_json::to_string(&lease).map_err(|error| StorageError::Io(error.to_string()))?;
        handle
            .write_all(content.as_bytes())
            .map_err(|error| StorageError::Io(error.to_string()))?;
        handle
            .sync_all()
            .map_err(|error| StorageError::Io(error.to_string()))?;
        Ok(lease)
    }

    pub fn ack_at(
        &self,
        command_id: u64,
        owner: &str,
        fencing_token: u64,
        now: u64,
    ) -> Result<PathBuf, StorageError> {
        let _claim_lock = self.acquire_claim_lock(command_id)?;
        let lease_path = self.lease_path(command_id)?;
        let lease: ControlCommandLease = self.read_json(&lease_path)?;
        if lease.owner != owner || lease.fencing_token != fencing_token {
            return Err(StorageError::Unauthorized(format!(
                "command_id {command_id} 的租约不属于 worker {owner}"
            )));
        }
        if lease.expires_ts <= now {
            return Err(StorageError::LeaseExpired { run_id: command_id });
        }
        let command_path = self.command_path(command_id)?;
        std::fs::remove_file(&command_path).map_err(|error| StorageError::Io(error.to_string()))?;
        std::fs::remove_file(&lease_path).map_err(|error| StorageError::Io(error.to_string()))?;
        Ok(command_path)
    }

    fn ensure_dirs(&self) -> Result<(), StorageError> {
        std::fs::create_dir_all(self.root.join("commands"))
            .map_err(|error| StorageError::Io(error.to_string()))
    }

    fn command_path(&self, command_id: u64) -> Result<PathBuf, StorageError> {
        if command_id == 0 {
            return Err(StorageError::InvalidName("command_id 不能为 0".into()));
        }
        Ok(self
            .root
            .join("commands")
            .join(format!("{command_id}.json")))
    }

    fn lease_path(&self, command_id: u64) -> Result<PathBuf, StorageError> {
        Ok(self
            .root
            .join("commands")
            .join(format!("{command_id}.lease.json")))
    }

    fn acquire_claim_lock(&self, command_id: u64) -> Result<FileLock, StorageError> {
        std::fs::create_dir_all(self.root.join("commands"))
            .map_err(|error| StorageError::Io(error.to_string()))?;
        acquire_storage_lock(
            self.root
                .join("commands")
                .join(format!("{command_id}.claim.lock")),
        )
    }

    fn read_json<T: for<'de> Deserialize<'de>>(&self, path: &Path) -> Result<T, StorageError> {
        let content =
            std::fs::read_to_string(path).map_err(|error| StorageError::Io(error.to_string()))?;
        serde_json::from_str(&content).map_err(|error| StorageError::Io(error.to_string()))
    }
}

impl ControlCommandQueueBackend for ControlCommandQueue {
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

fn default_fencing_token() -> u64 {
    1
}

/// 追加式持久化审计记录。
///
/// 每条记录都携带前一条记录摘要和自身摘要；恢复、查询和追加都会先验证整条链，
/// 因此文件被截断、重排或篡改时会显式失败，而不会返回看似完整的审计结果。
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct AuditEntry {
    pub sequence: u64,
    pub record: AuditRecord,
    pub previous_hash: u64,
    pub entry_hash: u64,
}

/// Return the durable prefix shared by a backend audit chain and the control-plane snapshot.
/// A longer durable chain is valid when the complete common prefix still matches: another
/// process may have committed first, so length alone is never evidence of a fork.
#[derive(Clone, Debug)]
pub struct AuditFileStore {
    root: PathBuf,
}

impl AuditFileStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// 追加一条审计记录；重复写入完全相同的末尾记录是幂等的。
    pub fn append(&self, record: AuditRecord) -> Result<PathBuf, StorageError> {
        std::fs::create_dir_all(&self.root).map_err(|error| StorageError::Io(error.to_string()))?;
        let _lock = acquire_storage_lock(self.root.join("audit.append.lock"))?;
        self.append_unlocked(record)
    }

    fn append_unlocked(&self, record: AuditRecord) -> Result<PathBuf, StorageError> {
        let mut entries = self.read()?;
        if entries.last().is_some_and(|entry| entry.record == record) {
            return Ok(self.path());
        }
        let previous_hash = entries.last().map_or(0, |entry| entry.entry_hash);
        let entry = AuditEntry {
            sequence: entries.len() as u64,
            previous_hash,
            entry_hash: audit_entry_hash(entries.len() as u64, previous_hash, &record),
            record,
        };
        entries.push(entry);
        let content = serde_json::to_string(&entries)
            .map_err(|error| StorageError::Io(format!("审计序列化失败: {error}")))?;
        write_atomic_path(&self.path(), &self.root, &content)?;
        Ok(self.path())
    }

    /// 将控制面当前审计尾部同步到持久化链；已存在的前缀必须逐条一致。
    pub fn sync_control(&self, plane: &ControlPlane) -> Result<usize, StorageError> {
        std::fs::create_dir_all(&self.root).map_err(|error| StorageError::Io(error.to_string()))?;
        let _lock = acquire_storage_lock(self.root.join("audit.append.lock"))?;
        let existing = self.read()?;
        let records = plane.audit();
        let common = audit_sync_prefix_len(&existing, records, "控制面审计与持久化审计前缀不一致")?;
        let mut appended = 0;
        for record in records.iter().skip(common) {
            self.append_unlocked(record.clone())?;
            appended += 1;
        }
        Ok(appended)
    }

    pub fn read(&self) -> Result<Vec<AuditEntry>, StorageError> {
        let path = self.path();
        let content = match std::fs::read_to_string(&path) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(StorageError::Io(error.to_string())),
        };
        let entries: Vec<AuditEntry> = serde_json::from_str(&content)
            .map_err(|error| StorageError::Io(format!("审计 JSON 非法: {error}")))?;
        validate_audit_chain(&entries)?;
        Ok(entries)
    }

    fn path(&self) -> PathBuf {
        self.root.join("audit.json")
    }
}

fn audit_entry_hash(sequence: u64, previous_hash: u64, record: &AuditRecord) -> u64 {
    let mut hash = Fnv1a::new();
    hash.write_u64(sequence);
    hash.write_u64(previous_hash);
    hash.write_u64(record.command_id);
    hash.write_text(&record.request_id);
    hash.write_text(&record.operator_id);
    hash.write_u64(record.command_digest);
    hash.write_text(&format!("{:?}", record.status));
    hash.write_text(&record.result_code);
    hash.write_u64(record.ts);
    hash.finish()
}

fn validate_audit_chain(entries: &[AuditEntry]) -> Result<(), StorageError> {
    let mut previous_hash = 0;
    for (index, entry) in entries.iter().enumerate() {
        let sequence = index as u64;
        if entry.sequence != sequence || entry.previous_hash != previous_hash {
            return Err(StorageError::Conflict(format!(
                "审计链序号或前置摘要非法: expected {}",
                sequence
            )));
        }
        let expected = audit_entry_hash(sequence, previous_hash, &entry.record);
        if entry.entry_hash != expected {
            return Err(StorageError::Conflict(format!(
                "审计记录 {} 摘要不一致",
                sequence
            )));
        }
        previous_hash = entry.entry_hash;
    }
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct TokenBucketState {
    tokens: u64,
    last_ts: u64,
}

/// 共享文件系统上的持久化令牌桶。
///
/// 这是 API/worker 在没有外部缓存时的跨进程限流后端；它使用同一套原子锁和
/// 临时文件替换语义。高可用集群仍应接入具备事务/租约能力的外部存储。`now` 的时钟域由调用方
/// 决定，`refill_per_second` 的"每秒"就是那个域里的一格（V13 R2 第十六遍）。
#[derive(Clone, Debug)]
pub struct FileTokenBucket {
    root: PathBuf,
    name: String,
    capacity: u64,
    refill_per_second: u64,
}

impl FileTokenBucket {
    pub fn new(
        root: impl Into<PathBuf>,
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
        Ok(Self {
            root: root.into(),
            name,
            capacity,
            refill_per_second,
        })
    }

    pub fn try_acquire(&self, now: u64, weight: u64) -> Result<bool, StorageError> {
        if weight == 0 || weight > self.capacity {
            return Err(StorageError::Conflict(
                "令牌桶请求权重必须在 1..=capacity 内".into(),
            ));
        }
        std::fs::create_dir_all(&self.root).map_err(|error| StorageError::Io(error.to_string()))?;
        let lock = self.root.join(format!("{}.lock", self.name));
        let _guard = acquire_storage_lock(lock)?;
        let path = self.root.join(format!("{}.json", self.name));
        let mut state = match std::fs::read_to_string(&path) {
            Ok(content) => serde_json::from_str::<TokenBucketState>(&content)
                .map_err(|error| StorageError::Io(format!("令牌桶状态非法: {error}")))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => TokenBucketState {
                tokens: self.capacity,
                last_ts: now,
            },
            Err(error) => return Err(StorageError::Io(error.to_string())),
        };
        if state.tokens > self.capacity {
            return Err(StorageError::Conflict("令牌桶余额超过容量".into()));
        }
        let elapsed = now.saturating_sub(state.last_ts);
        state.tokens = state
            .tokens
            .saturating_add(elapsed.saturating_mul(self.refill_per_second))
            .min(self.capacity);
        state.last_ts = now;
        let granted = state.tokens >= weight;
        if granted {
            state.tokens -= weight;
        }
        let content = serde_json::to_string(&state)
            .map_err(|error| StorageError::Io(format!("令牌桶序列化失败: {error}")))?;
        write_atomic_path(&path, &self.root, &content)?;
        Ok(granted)
    }
}

#[cfg(test)]
pub(crate) fn test_temp_dir() -> PathBuf {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/test-temp");
    std::fs::create_dir_all(&path).expect("create isolated qx-storage test directory");
    path
}

#[cfg(test)]
mod tests {
    use super::*;
    use qx_control::{CommandKind, ControlCommand, Permission};
    use qx_core::{Event, EventKind, Priority};
    use qx_scheduler::{JobSpec, JobWindow, RetryPolicy, Trigger};
    use std::collections::BTreeMap;

    #[test]
    fn file_store_round_trips_and_rejects_path_escape() {
        let root = crate::test_temp_dir().join(format!("qianxing-storage-{}", std::process::id()));
        let store = EventLogFileStore::new(&root);
        let mut log = EventLog::new();
        let seq = log.alloc_seq();
        log.append(Event::new(seq, 1, Priority::POST, EventKind::Settle));
        store.write("run-1", &log).unwrap();
        let restored = store.read("run-1").unwrap();
        assert_eq!(restored.digest(), log.digest());
        let mut extended = log.clone();
        let seq = extended.alloc_seq();
        extended.append(Event::new(seq, 2, Priority::POST, EventKind::Settle));
        store.write("run-1", &extended).unwrap();
        assert!(matches!(
            store.write("run-1", &log),
            Err(StorageError::NonAppendOnly(_))
        ));
        assert!(matches!(
            store.read("../escape"),
            Err(StorageError::InvalidName(_))
        ));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn segmented_event_store_is_append_only_and_manifest_verified() {
        let root = crate::test_temp_dir().join(format!(
            "qianxing-segmented-storage-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = SegmentedEventLogStore::new(&root, 2).unwrap();
        let mut log = EventLog::new();
        for ts in 1..=3 {
            let seq = log.alloc_seq();
            log.append(Event::new(seq, ts, Priority::POST, EventKind::Settle));
        }
        store.write("run", &log).unwrap();
        assert_eq!(store.read("run").unwrap().digest(), log.digest());

        let mut extended = log.clone();
        let seq = extended.alloc_seq();
        extended.append(Event::new(seq, 4, Priority::POST, EventKind::Settle));
        store.write("run", &extended).unwrap();
        assert_eq!(store.read("run").unwrap().len(), 4);
        assert!(matches!(
            store.write("run", &log),
            Err(StorageError::NonAppendOnly(_))
        ));

        std::fs::write(
            root.join("segments").join("run-0000000000000000.jsonl"),
            "{}\n",
        )
        .unwrap();
        let corrupted = store.read("run");
        assert!(corrupted.is_err());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn segmented_event_store_accepts_exact_q68_manifest_digest() {
        let root = crate::test_temp_dir().join(format!(
            "qianxing-segmented-q68-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = SegmentedEventLogStore::new(&root, 8).unwrap();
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

        let manifest_path = root.join("run.manifest.json");
        let mut manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
        manifest["digest"] = serde_json::json!(log.legacy_q68_event_digest());
        std::fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();

        assert_eq!(store.read("run").unwrap().events(), log.events());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn segmented_event_store_reads_and_verifies_only_a_trusted_suffix() {
        let root = crate::test_temp_dir().join(format!(
            "qianxing-segmented-tail-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let writer = SegmentedEventLogStore::new(&root, 2).unwrap();
        let reader = SegmentedEventLogStore::new(&root, 2).unwrap();
        let mut prefix = EventLog::new();
        for ts in 1..=3 {
            let seq = prefix.alloc_seq();
            prefix.append(Event::new(seq, ts, Priority::POST, EventKind::Settle));
        }
        writer.write("run", &prefix).unwrap();
        assert_eq!(reader.read("run").unwrap().digest(), prefix.digest());

        let mut latest = prefix.clone();
        for ts in 4..=5 {
            let seq = latest.alloc_seq();
            latest.append(Event::new(seq, ts, Priority::POST, EventKind::Settle));
        }
        writer.write("run", &latest).unwrap();
        let tail = reader
            .read_since(
                "run",
                prefix.events().last().map(|event| (event, prefix.len())),
                prefix.event_digest(),
                prefix.next_seq(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(tail, latest.events()[prefix.len()..]);
        assert_eq!(
            EventLog::extend_event_digest(prefix.event_digest(), &tail),
            latest.event_digest()
        );

        let no_tail = reader
            .read_since(
                "run",
                latest.events().last().map(|event| (event, latest.len())),
                latest.event_digest(),
                latest.next_seq(),
            )
            .unwrap()
            .unwrap();
        assert!(no_tail.is_empty());
        assert!(reader
            .read_since(
                "run",
                latest.events().last().map(|event| (event, latest.len())),
                latest.event_digest() ^ 1,
                latest.next_seq(),
            )
            .unwrap()
            .is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn event_log_store_does_not_silently_overwrite_concurrent_extensions() {
        let root = crate::test_temp_dir().join(format!(
            "qianxing-event-concurrent-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = EventLogFileStore::new(&root);
        let mut base = EventLog::new();
        let seq = base.alloc_seq();
        base.append(Event::new(seq, 1, Priority::POST, EventKind::Settle));
        store.write("run", &base).unwrap();

        let mut left = base.clone();
        let left_seq = left.alloc_seq();
        left.append(Event::new(left_seq, 2, Priority::POST, EventKind::Settle));
        let mut right = base;
        let right_seq = right.alloc_seq();
        right.append(Event::new(right_seq, 3, Priority::POST, EventKind::Settle));
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let first_store = store.clone();
        let first_barrier = barrier.clone();
        let first = std::thread::spawn(move || {
            first_barrier.wait();
            first_store.write("run", &left)
        });
        let second_store = store.clone();
        let second_barrier = barrier.clone();
        let second = std::thread::spawn(move || {
            second_barrier.wait();
            second_store.write("run", &right)
        });
        let outcomes = [first.join().unwrap(), second.join().unwrap()];
        assert_eq!(outcomes.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(
            outcomes
                .iter()
                .filter(|result| matches!(result, Err(StorageError::NonAppendOnly(_))))
                .count(),
            1
        );
        assert_eq!(store.read("run").unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn control_state_round_trips_after_restart() {
        let root = crate::test_temp_dir().join(format!("qianxing-state-{}", std::process::id()));
        let store = JsonStateStore::new(&root);
        store
            .transact_control(|plane| plane.submit(queued_control(1), 1))
            .unwrap()
            .1
            .unwrap();
        let restored = store.load_control_if_exists().unwrap().unwrap();
        assert_eq!(restored.command(1).unwrap().request_id, "queue-1");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn json_state_store_round_trips_nested_report_atomically() {
        let root = crate::test_temp_dir().join(format!(
            "qianxing-json-state-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = JsonStateStore::new(&root);
        let value = serde_json::json!({"status":"degraded","issues":[{"asset":"USDT"}]});
        store.save_json_at("reconcile/main.json", &value).unwrap();
        let restored: serde_json::Value = store.load_json_at("reconcile/main.json").unwrap();
        assert_eq!(restored, value);
        assert!(matches!(
            store.load_json_at::<serde_json::Value>("../escape.json"),
            Err(StorageError::InvalidName(_))
        ));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn scheduler_state_round_trips_after_restart() {
        let root =
            crate::test_temp_dir().join(format!("qianxing-scheduler-state-{}", std::process::id()));
        let store = JsonStateStore::new(&root);
        let mut scheduler = Scheduler::default();
        scheduler
            .register(JobSpec {
                job_id: "bars".into(),
                job_version: "v1".into(),
                owner: "research".into(),
                enabled: true,
                trigger: Trigger::Cron("0 9 * * 1-5".into()),
                window: JobWindow::Session,
                depends_on: Vec::new(),
                input_refs: vec!["raw-bars".into()],
                output_refs: vec!["bars-v1".into()],
                timeout_seconds: 60,
                retry_policy: RetryPolicy::default(),
                concurrency_key: "bars".into(),
                idempotency_key: "bars-daily".into(),
                permission_scope: "research".into(),
                audit_reason: "scheduler persistence test".into(),
                dry_run: true,
            })
            .unwrap();
        store
            .save_scheduler_at("scheduler.json", &scheduler)
            .unwrap();
        let restored = store.load_scheduler_at("scheduler.json").unwrap();
        assert_eq!(restored.job("bars").unwrap().job_version, "v1");
        let _ = std::fs::remove_dir_all(root);
    }

    fn queued_job() -> (JobSpec, JobRun) {
        let job = JobSpec {
            job_id: "queue-job".into(),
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
            concurrency_key: "queue-job".into(),
            idempotency_key: "queue-job-daily".into(),
            permission_scope: "research".into(),
            audit_reason: "queue test".into(),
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

    #[test]
    fn file_job_queue_is_idempotent_and_recoverable() {
        let root = crate::test_temp_dir().join(format!(
            "qianxing-job-queue-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let queue = FileJobQueue::new(&root);
        let (job, run) = queued_job();
        let run_id = run.run_id;
        let first = queue.enqueue(job.clone(), run.clone(), 10).unwrap();
        assert_eq!(queue.enqueue(job.clone(), run.clone(), 10).unwrap(), first);
        assert_eq!(queue.pending().unwrap().len(), 1);
        assert_eq!(queue.enqueue(job, run.clone(), 11).unwrap(), first);

        let mut regenerated_run = run.clone();
        regenerated_run.started_ts = 11;
        regenerated_run.deadline_ts = 71;
        assert_eq!(
            queue
                .enqueue(queue.pending().unwrap()[0].job.clone(), regenerated_run, 11,)
                .unwrap(),
            first,
            "re-enqueueing the same stable run must tolerate regenerated timestamps"
        );
        assert_eq!(
            queue.pending().unwrap()[0].run,
            run,
            "the queue must preserve the existing run record and its durable state"
        );

        let lease = queue.claim(run_id, "worker-a", 10, 10).unwrap();
        assert_eq!(lease.expires_ts, 20);
        assert_eq!(lease.fencing_token, 1);
        assert!(queue.available(11).unwrap().is_empty());
        assert!(matches!(
            queue.ack_at(run_id, "worker-a", lease.fencing_token, 20),
            Err(StorageError::LeaseExpired { .. })
        ));
        assert!(matches!(
            queue.claim(run_id, "worker-b", 11, 10),
            Err(StorageError::LeaseHeld { .. })
        ));
        assert!(queue.recover_expired(19).unwrap().is_empty());
        assert_eq!(queue.recover_expired(20).unwrap(), vec![run_id]);
        assert_eq!(queue.available(20).unwrap().len(), 1);
        let takeover = queue.claim(run_id, "worker-b", 21, 10).unwrap();
        assert_eq!(takeover.fencing_token, 2);
        assert!(matches!(
            queue.ack(run_id, "worker-a"),
            Err(StorageError::Unauthorized(_))
        ));
        assert!(matches!(
            queue.ack_at(run_id, "worker-a", lease.fencing_token, 22),
            Err(StorageError::Unauthorized(_))
        ));
        let done = queue
            .ack_at(run_id, "worker-b", takeover.fencing_token, 21)
            .unwrap();
        assert!(done.exists());
        assert!(queue.pending().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    fn queued_control(command_id: u64) -> ControlCommand {
        ControlCommand {
            command_id,
            request_id: format!("queue-{command_id}"),
            operator_id: "ops".into(),
            reason: "queue integration test".into(),
            kind: CommandKind::SubmitOrder,
            target: format!("{command_id}"),
            payload: std::collections::BTreeMap::new(),
            permission: Permission::Trading,
            dry_run: true,
        }
    }

    #[test]
    fn control_command_queue_is_idempotent_and_fenced() {
        let root = crate::test_temp_dir().join(format!(
            "qianxing-control-queue-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let queue = ControlCommandQueue::new(&root);
        let command = queued_control(501);
        let path = queue.enqueue(command.clone(), 10).unwrap();
        assert_eq!(queue.enqueue(command, 10).unwrap(), path);
        assert_eq!(queue.pending().unwrap().len(), 1);
        let lease = queue.claim(501, "execution-a", 10, 10).unwrap();
        assert!(queue.available(11).unwrap().is_empty());
        assert!(matches!(
            queue.claim(501, "execution-b", 11, 10),
            Err(StorageError::LeaseHeld { .. })
        ));
        assert!(matches!(
            queue.ack_at(501, "execution-b", lease.fencing_token, 11),
            Err(StorageError::Unauthorized(_))
        ));
        assert_eq!(queue.available(20).unwrap().len(), 1);
        let takeover = queue.claim(501, "execution-b", 20, 10).unwrap();
        assert_eq!(takeover.fencing_token, 2);
        queue
            .ack_at(501, "execution-b", takeover.fencing_token, 21)
            .unwrap();
        assert!(queue.pending().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn control_state_update_is_atomic_and_restores() {
        let root = crate::test_temp_dir().join(format!(
            "qianxing-control-state-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = JsonStateStore::new(&root);
        let (_, accepted) = store
            .transact_control(|plane| {
                plane
                    .submit(queued_control(601), 10)
                    .map_err(|error| format!("{error:?}"))
            })
            .unwrap();
        assert_eq!(
            accepted.unwrap().status,
            qx_control::CommandStatus::Accepted
        );
        let (_, executed) = store
            .transact_control(|plane| {
                plane
                    .execute(601, 11, |_| Ok("DRY_RUN_VALIDATED".into()))
                    .map_err(|error| format!("{error:?}"))
            })
            .unwrap();
        assert_eq!(
            executed.unwrap().status,
            qx_control::CommandStatus::Executed
        );
        let restored = store.load_control_if_exists().unwrap().unwrap();
        assert_eq!(restored.audit().len(), 2);
        assert!(restored.pending().next().is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn audit_file_store_is_append_only_queryable_and_tamper_evident() {
        let root = crate::test_temp_dir().join(format!(
            "qianxing-audit-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = AuditFileStore::new(&root);
        let mut plane = ControlPlane::default();
        let accepted = plane
            .submit(
                ControlCommand {
                    command_id: 77,
                    request_id: "audit-77".into(),
                    operator_id: "ops".into(),
                    reason: "audit persistence".into(),
                    kind: CommandKind::PauseStrategy,
                    target: "strategy".into(),
                    payload: BTreeMap::new(),
                    permission: Permission::Trading,
                    dry_run: true,
                },
                10,
            )
            .unwrap();
        store.append(accepted.clone()).unwrap();
        store.append(accepted).unwrap();
        plane.execute(77, 11, |_| Ok("DONE".into())).unwrap();
        assert_eq!(store.sync_control(&plane).unwrap(), 1);
        assert_eq!(store.read().unwrap().len(), 2);
        assert_eq!(
            store
                .read()
                .unwrap()
                .iter()
                .filter(|entry| entry.record.command_id == 77)
                .count(),
            2
        );
        assert_eq!(
            store
                .read()
                .unwrap()
                .iter()
                .filter(|entry| entry.sequence > 0)
                .count(),
            1
        );
        assert_eq!(AuditFileStore::new(&root).read().unwrap().len(), 2);

        let path = root.join("audit.json");
        let mut tampered = store.read().unwrap();
        tampered[0].entry_hash ^= 1;
        std::fs::write(&path, serde_json::to_string(&tampered).unwrap()).unwrap();
        assert!(matches!(
            store.read(),
            Err(StorageError::Conflict(message)) if message.contains("摘要不一致")
        ));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn audit_sync_control_treats_a_longer_chain_as_idempotent_not_conflict() {
        let root = crate::test_temp_dir().join(format!(
            "qianxing-audit-sync-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = AuditFileStore::new(&root);
        let make = |command_id: u64| ControlCommand {
            command_id,
            request_id: format!("audit-{command_id}"),
            operator_id: "ops".into(),
            reason: "audit sync".into(),
            kind: CommandKind::PauseStrategy,
            target: "strategy".into(),
            payload: BTreeMap::new(),
            permission: Permission::Trading,
            dry_run: true,
        };

        // 并发实况：进程 B 的控制面事务包含 A 的变更并已提交、也已同步审计，
        // A 随后才带着只到 [77] 的本地 plane 调 sync_control。
        let mut ahead = ControlPlane::default();
        ahead.submit(make(77), 10).unwrap();
        ahead.execute(77, 11, |_| Ok("DONE".into())).unwrap();
        assert_eq!(store.sync_control(&ahead).unwrap(), 2);
        assert_eq!(store.read().unwrap().len(), 2);

        // 链比请求更长、公共前缀一致：这是幂等空操作，不是 Conflict。
        // 旧写法把这种情况报 Conflict，等于"控制面状态已提交成功、transact_control 却返回 Err"。
        let mut stale = ControlPlane::default();
        stale.submit(make(77), 10).unwrap();
        stale.execute(77, 11, |_| Ok("DONE".into())).unwrap();
        assert_eq!(store.sync_control(&stale).unwrap(), 0);
        assert_eq!(store.read().unwrap().len(), 2);

        // 公共前缀真的对不上仍然要拦：链分叉不能一并放行。
        let mut forked = ControlPlane::default();
        forked.submit(make(99), 10).unwrap();
        forked.execute(99, 11, |_| Ok("DONE".into())).unwrap();
        assert!(matches!(
            store.sync_control(&forked),
            Err(StorageError::Conflict(message)) if message.contains("前缀不一致")
        ));

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn audit_file_store_serializes_concurrent_appends_without_losing_tail() {
        let root = crate::test_temp_dir().join(format!(
            "qianxing-audit-concurrent-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = AuditFileStore::new(&root);
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let first_store = store.clone();
        let first_barrier = barrier.clone();
        let first = std::thread::spawn(move || {
            first_barrier.wait();
            first_store.append(AuditRecord {
                command_id: 1,
                request_id: "concurrent-1".into(),
                operator_id: "ops".into(),
                command_digest: 1,
                status: qx_control::CommandStatus::Accepted,
                result_code: "ACCEPTED".into(),
                ts: 1,
            })
        });
        let second_store = store.clone();
        let second_barrier = barrier.clone();
        let second = std::thread::spawn(move || {
            second_barrier.wait();
            second_store.append(AuditRecord {
                command_id: 2,
                request_id: "concurrent-2".into(),
                operator_id: "ops".into(),
                command_digest: 2,
                status: qx_control::CommandStatus::Accepted,
                result_code: "ACCEPTED".into(),
                ts: 2,
            })
        });
        // 失败要带得上底层错误：整树并发跑时这条追加曾在 Windows 上偶发失败，
        // 而 `is_ok()` 只留下一句"断言失败"，本机无法从日志判断是哪一步、哪个 os error。
        let first_result = first.join().unwrap();
        let second_result = second.join().unwrap();
        assert!(
            first_result.is_ok() && second_result.is_ok(),
            "并发追加必须两边都成功: first={first_result:?} second={second_result:?}"
        );
        let entries = store.read().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].previous_hash, 0);
        assert_eq!(entries[1].previous_hash, entries[0].entry_hash);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn file_job_queue_revalidates_forged_payload_before_claim() {
        let root = crate::test_temp_dir().join(format!(
            "qianxing-job-forge-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let queue = FileJobQueue::new(&root);
        let (job, mut run) = queued_job();
        let run_id = run.run_id;
        queue.enqueue(job.clone(), run.clone(), 10).unwrap();
        run.status = JobStatus::Succeeded;
        std::fs::write(
            queue.queue_path(run_id),
            serde_json::to_string(&QueuedJob {
                job,
                run,
                enqueued_ts: 10,
            })
            .unwrap(),
        )
        .unwrap();
        assert!(matches!(
            queue.claim(run_id, "worker", 10, 10),
            Err(StorageError::Conflict(_))
        ));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn file_job_queue_serializes_concurrent_claims_on_shared_filesystem() {
        let root = crate::test_temp_dir().join(format!(
            "qianxing-job-concurrent-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let queue = FileJobQueue::new(&root);
        let (job, run) = queued_job();
        let run_id = run.run_id;
        queue.enqueue(job, run, 10).unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let first_queue = queue.clone();
        let first_barrier = barrier.clone();
        let first = std::thread::spawn(move || {
            first_barrier.wait();
            first_queue.claim(run_id, "worker-a", 10, 10)
        });
        let second_queue = queue.clone();
        let second_barrier = barrier;
        let second = std::thread::spawn(move || {
            second_barrier.wait();
            second_queue.claim(run_id, "worker-b", 10, 10)
        });
        let outcomes = [first.join().unwrap(), second.join().unwrap()];
        assert_eq!(outcomes.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(
            outcomes
                .iter()
                .filter(|result| matches!(result, Err(StorageError::LeaseHeld { .. })))
                .count(),
            1
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn file_outbox_is_idempotent_fenced_and_retryable() {
        let root = crate::test_temp_dir().join(format!(
            "qianxing-outbox-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = FileOutboxStore::new(&root);
        let event = OutboxEvent {
            event_id: "order-1".into(),
            topic: "order.events".into(),
            partition_key: "account-1".into(),
            sequence: 1,
            schema_version: 1,
            trace_id: "trace-1".into(),
            payload: "{\"status\":\"filled\"}".into(),
            created_ts: 10,
            attempts: 0,
        };
        store.append(event.clone()).unwrap();
        store.append(event).unwrap();
        let first = store.claim("order-1", "relay-a", 10, 5).unwrap();
        assert!(matches!(
            store.claim("order-1", "relay-b", 11, 5),
            Err(StorageError::LeaseHeld { .. })
        ));
        assert!(matches!(
            store.ack("order-1", "relay-a", first.fencing_token, 16),
            Err(StorageError::LeaseExpired { .. })
        ));
        let second = store.claim("order-1", "relay-b", 16, 5).unwrap();
        assert_eq!(second.fencing_token, first.fencing_token + 1);
        store
            .retry("order-1", "relay-b", second.fencing_token, 17)
            .unwrap();
        assert_eq!(store.available(17, usize::MAX).unwrap()[0].attempts, 1);
        let third = store.claim("order-1", "relay-a", 17, 5).unwrap();
        store
            .ack("order-1", "relay-a", third.fencing_token, 18)
            .unwrap();
        assert!(store.available(18, usize::MAX).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn outbox_relay_publishes_then_acknowledges_and_retries_failures() {
        struct Publisher {
            fail: bool,
            published: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        }

        impl OutboxPublisher for Publisher {
            fn publish(&self, event: &OutboxEvent) -> Result<(), String> {
                if self.fail {
                    return Err("test publisher unavailable".into());
                }
                self.published.lock().unwrap().push(event.event_id.clone());
                Ok(())
            }
        }

        let root = crate::test_temp_dir().join(format!(
            "qianxing-outbox-relay-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = FileOutboxStore::new(&root);
        store
            .append(OutboxEvent {
                event_id: "relay-event".into(),
                topic: "qx.events".into(),
                partition_key: "account".into(),
                sequence: 1,
                schema_version: 1,
                trace_id: String::new(),
                payload: "{}".into(),
                created_ts: 1,
                attempts: 0,
            })
            .unwrap();
        let published = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let failing = OutboxRelay::new(
            store.clone(),
            Publisher {
                fail: true,
                published: published.clone(),
            },
            "relay",
            10,
        )
        .unwrap();
        assert_eq!(failing.pump_once(1, 10).unwrap().retried, 1);
        assert_eq!(store.available(1, usize::MAX).unwrap()[0].attempts, 1);
        let working = OutboxRelay::new(
            store.clone(),
            Publisher {
                fail: false,
                published,
            },
            "relay",
            10,
        )
        .unwrap();
        let report = working.pump_once(2, 10).unwrap();
        assert_eq!(report.published, 1);
        assert!(store.available(2, usize::MAX).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn file_consumer_checkpoint_is_idempotent_and_dead_letters_after_retries() {
        let root = crate::test_temp_dir().join(format!(
            "qianxing-consumer-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = FileConsumerStateStore::new(&root);
        let engine = ConsumerEngine::new(store.clone(), "ledger-reducer", 2).unwrap();
        let event = OutboxEvent {
            event_id: "consumer-event-1".into(),
            topic: "qx.eventlog".into(),
            partition_key: "account-1".into(),
            sequence: 1,
            schema_version: 1,
            trace_id: String::new(),
            payload: "{}".into(),
            created_ts: 10,
            attempts: 0,
        };
        assert_eq!(
            engine.consume(&event, 5, 1, 10, |_| Ok(())).unwrap(),
            ConsumerOutcome::Applied
        );
        assert_eq!(
            engine
                .consume(&event, 5, 1, 11, |_| panic!(
                    "duplicate must not invoke handler"
                ))
                .unwrap(),
            ConsumerOutcome::Duplicate
        );
        let failed = OutboxEvent {
            event_id: "consumer-event-2".into(),
            sequence: 2,
            ..event
        };
        assert!(matches!(
            engine
                .consume(&failed, 6, 1, 12, |_| Err("temporary".into()))
                .unwrap(),
            ConsumerOutcome::Retried { .. }
        ));
        assert_eq!(
            engine
                .consume(&failed, 6, 2, 13, |_| Err("permanent".into()))
                .unwrap(),
            ConsumerOutcome::DeadLettered
        );
        assert_eq!(store.dead_letters("ledger-reducer", 10).unwrap().len(), 1);
        assert_eq!(
            store
                .load_checkpoint("ledger-reducer", "qx.eventlog", "account-1")
                .unwrap()
                .unwrap()
                .offset,
            6
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn file_token_bucket_is_persistent_and_serializes_concurrent_consumers() {
        let root = crate::test_temp_dir().join(format!(
            "qianxing-rate-limit-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let bucket = FileTokenBucket::new(&root, "api", 1, 0).unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let first_bucket = bucket.clone();
        let first_barrier = barrier.clone();
        let first = std::thread::spawn(move || {
            first_barrier.wait();
            first_bucket.try_acquire(10, 1).unwrap()
        });
        let second_bucket = bucket.clone();
        let second_barrier = barrier.clone();
        let second = std::thread::spawn(move || {
            second_barrier.wait();
            second_bucket.try_acquire(10, 1).unwrap()
        });
        let granted = [first.join().unwrap(), second.join().unwrap()];
        assert_eq!(granted.iter().filter(|value| **value).count(), 1);
        assert!(!bucket.try_acquire(10, 1).unwrap());
        let replenished = FileTokenBucket::new(&root, "api", 1, 1).unwrap();
        assert!(replenished.try_acquire(11, 1).unwrap());
        let _ = std::fs::remove_dir_all(root);
    }
}
