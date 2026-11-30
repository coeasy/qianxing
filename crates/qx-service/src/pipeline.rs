//! Runtime EventLog backend selection and pipeline opening shared by service hosts.

use qx_core::QxError;
use qx_runtime::{LiveEventPipeline, OutboxRecovery, RuntimeConfig, StorageBackend};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const DEFAULT_EVENT_LOG_WARNING_BYTES: u64 = 1024 * 1024 * 1024;

/// Measure a file-backed EventLog without following symlinks.
///
/// For segmented logs this includes the manifest and every matching JSONL segment. Missing
/// files count as zero so a newly configured account can still be observed before its first
/// event is written.
pub fn event_log_file_bytes(root: &Path, log_name: &str, segmented: bool) -> Result<u64, String> {
    let sizes = event_log_files_bytes(root, &[log_name.to_string()], segmented)?;
    Ok(sizes.get(log_name).copied().unwrap_or_default())
}

/// Measure a set of file-backed EventLogs, scanning the shared segment directory once.
pub fn event_log_files_bytes(
    root: &Path,
    log_names: &[String],
    segmented: bool,
) -> Result<BTreeMap<String, u64>, String> {
    let mut totals = log_names
        .iter()
        .cloned()
        .map(|name| (name, 0_u64))
        .collect::<BTreeMap<_, _>>();
    let add_file = |totals: &mut BTreeMap<String, u64>, path: &Path| -> Result<(), String> {
        let metadata = match std::fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_file() => metadata,
            Ok(_) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(format!("读取 {} 大小失败: {error}", path.display())),
        };
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| format!("EventLog 文件名不是有效 UTF-8: {}", path.display()))?;
        let log_name = if segmented {
            name.strip_suffix(".manifest.json").or_else(|| {
                name.strip_suffix(".jsonl")
                    .and_then(|file| file.rsplit_once('-').map(|(prefix, _)| prefix))
            })
        } else {
            name.strip_suffix(".json")
        }
        .ok_or_else(|| format!("无法从 EventLog 文件名识别日志: {name}"))?;
        let Some(total) = totals.get_mut(log_name) else {
            return Ok(());
        };
        *total = total
            .checked_add(metadata.len())
            .ok_or_else(|| "EventLog 文件大小合计溢出".to_string())?;
        Ok(())
    };
    let names = totals.keys().cloned().collect::<Vec<_>>();
    if segmented {
        for log_name in &names {
            add_file(&mut totals, &root.join(format!("{log_name}.manifest.json")))?;
        }
        let segments_root = root.join("segments");
        let entries = match std::fs::read_dir(&segments_root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(totals),
            Err(error) => {
                return Err(format!(
                    "读取 {} 目录失败: {error}",
                    segments_root.display()
                ));
            }
        };
        let prefixes = totals
            .keys()
            .map(|log_name| (format!("{log_name}-"), log_name.clone()))
            .collect::<BTreeMap<_, _>>();
        for entry in entries {
            let entry = entry.map_err(|error| format!("读取 EventLog 分段目录项失败: {error}"))?;
            let path = entry.path();
            let file_name = entry.file_name();
            let Some(file_name) = file_name.to_str() else {
                continue;
            };
            if path.extension().and_then(|extension| extension.to_str()) != Some("jsonl") {
                continue;
            }
            if let Some((prefix, _)) = prefixes.range(..=file_name.to_string()).next_back() {
                if file_name.starts_with(prefix) {
                    add_file(&mut totals, &path)?;
                }
            }
        }
    } else {
        for log_name in &names {
            add_file(&mut totals, &root.join(format!("{log_name}.json")))?;
        }
    }
    Ok(totals)
}

/// Return the shared file EventLog warning threshold used by reports and metrics.
pub fn event_log_warning_threshold_bytes() -> u64 {
    std::env::var("QIANXING_EVENT_LOG_WARN_BYTES")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_EVENT_LOG_WARNING_BYTES)
}

#[derive(Clone, Debug)]
pub struct PipelineStorage {
    /// Root used by the file backend and by the database-backend switch guard.
    pub root: PathBuf,
    segment_events: Option<usize>,
    postgres_dsn: Option<String>,
    sqlite_db: Option<PathBuf>,
    #[cfg(feature = "postgres")]
    postgres_pool_size: usize,
}

impl PipelineStorage {
    pub fn from_config(config: &RuntimeConfig) -> Result<Self, String> {
        Ok(Self {
            root: Path::new(&config.storage.data_dir).to_path_buf(),
            segment_events: config.storage.event_log_segment_events,
            postgres_dsn: configured_postgres_dsn(config)?,
            sqlite_db: configured_sqlite_event_log(config)?,
            #[cfg(feature = "postgres")]
            postgres_pool_size: config.storage.postgres_pool_size,
        })
    }

    pub fn open(
        &self,
        log_name: impl Into<String>,
        currency: impl Into<String>,
    ) -> Result<LiveEventPipeline, String> {
        self.open_with(log_name, currency, OutboxRecovery::ReprojectOnOpen)
    }

    /// Opens the configured backend without replaying facts into the write-side Outbox.
    pub fn open_read_only(
        &self,
        log_name: impl Into<String>,
        currency: impl Into<String>,
    ) -> Result<LiveEventPipeline, String> {
        self.open_with(log_name, currency, OutboxRecovery::ReadOnly)
    }

    pub fn open_with(
        &self,
        log_name: impl Into<String>,
        currency: impl Into<String>,
        recovery: OutboxRecovery,
    ) -> Result<LiveEventPipeline, String> {
        let log_name = log_name.into();
        if self.postgres_dsn.is_some() || self.sqlite_db.is_some() {
            LiveEventPipeline::assert_no_abandoned_file_log(self.root.clone(), log_name.clone())
                .map_err(|error| qx_context("EventLog 后端切换被拒绝", &error))?;
        }
        if let Some(dsn) = self.postgres_dsn.as_deref() {
            #[cfg(not(feature = "postgres"))]
            {
                let _ = dsn;
                return Err(
                    "当前服务宿主未启用 postgres feature，无法打开 PostgreSQL EventLog".into(),
                );
            }
            #[cfg(feature = "postgres")]
            {
                let opened = match recovery {
                    OutboxRecovery::ReprojectOnOpen => {
                        LiveEventPipeline::open_postgres_with_pool_size(
                            dsn,
                            self.postgres_pool_size,
                            log_name,
                            currency,
                        )
                    }
                    OutboxRecovery::ReadOnly => LiveEventPipeline::open_postgres_read_only(
                        dsn,
                        self.postgres_pool_size,
                        log_name,
                        currency,
                    ),
                };
                return opened.map_err(|error| qx_context("打开 PostgreSQL EventLog 失败", &error));
            }
        }
        if let Some(db) = self.sqlite_db.as_deref() {
            #[cfg(not(feature = "sqlite"))]
            {
                let _ = db;
                return Err("当前服务宿主未启用 sqlite feature，无法打开 SQLite EventLog".into());
            }
            #[cfg(feature = "sqlite")]
            {
                let opened = match recovery {
                    OutboxRecovery::ReprojectOnOpen => {
                        LiveEventPipeline::open_sqlite(db, log_name, currency)
                    }
                    OutboxRecovery::ReadOnly => {
                        LiveEventPipeline::open_sqlite_read_only(db, log_name, currency)
                    }
                };
                return opened.map_err(|error| qx_context("打开 SQLite EventLog 失败", &error));
            }
        }
        let opened = match recovery {
            OutboxRecovery::ReprojectOnOpen => LiveEventPipeline::open_configured(
                self.root.clone(),
                log_name,
                currency,
                self.segment_events,
            ),
            OutboxRecovery::ReadOnly => LiveEventPipeline::open_read_only(
                self.root.clone(),
                log_name,
                currency,
                self.segment_events,
            ),
        };
        opened.map_err(|error| qx_context("打开运行时 EventLog 失败", &error))
    }
}

/// Open a runtime pipeline from the requested data root and explicit currency.
pub fn open_runtime_pipeline(
    config: &RuntimeConfig,
    root: &Path,
    log_name: impl Into<String>,
    currency: impl Into<String>,
    recovery: OutboxRecovery,
) -> Result<LiveEventPipeline, String> {
    let mut storage = PipelineStorage::from_config(config)?;
    storage.root = root.to_path_buf();
    storage.open_with(log_name, currency, recovery)
}

/// Open an account-scoped pipeline using the canonical configured settlement currency.
pub fn open_account_pipeline(
    config: &RuntimeConfig,
    root: &Path,
    log_name: &str,
    recovery: OutboxRecovery,
) -> Result<LiveEventPipeline, String> {
    let currency = qx_runtime::settlement_currency_for_log(config, log_name)?;
    open_runtime_pipeline(config, root, log_name, currency, recovery)
}

/// Check whether one EventLog exists in the configured backend without opening a writable pipe.
pub fn event_log_exists(
    config: &RuntimeConfig,
    root: &Path,
    log_name: &str,
) -> Result<bool, String> {
    if config.storage.backend == StorageBackend::Postgres {
        #[cfg(not(feature = "postgres"))]
        return Err("当前服务宿主未启用 postgres feature；无法查询 PostgreSQL EventLog".into());
        #[cfg(feature = "postgres")]
        {
            let dsn = postgres_dsn(config)?;
            let store = qx_storage::PostgresEventLogStore::connect_with_pool_size(
                &dsn,
                config.storage.postgres_pool_size,
            )
            .map_err(|error| format!("连接 PostgreSQL EventLog 失败: {error:?}"))?;
            return store
                .read_if_exists(log_name)
                .map(|value| value.is_some())
                .map_err(|error| format!("查询 PostgreSQL EventLog 失败: {error:?}"));
        }
    }
    if config.storage.backend == StorageBackend::Sqlite {
        #[cfg(not(feature = "sqlite"))]
        return Err("当前服务宿主未启用 sqlite feature；无法查询 SQLite EventLog".into());
        #[cfg(feature = "sqlite")]
        {
            let path = config
                .storage
                .sqlite_path
                .as_deref()
                .ok_or_else(|| "SQLite backend 缺少 sqlite_path".to_string())?;
            let store = qx_storage::SqliteEventLogStore::new(path)
                .map_err(|error| format!("连接 SQLite EventLog 失败: {error:?}"))?;
            return store
                .read_if_exists(log_name)
                .map(|value| value.is_some())
                .map_err(|error| format!("查询 SQLite EventLog 失败: {error:?}"));
        }
    }
    Ok(root.join(format!("{log_name}.json")).exists()
        || (config.storage.event_log_segment_events.is_some()
            && root.join(format!("{log_name}.manifest.json")).exists()))
}

fn configured_sqlite_event_log(config: &RuntimeConfig) -> Result<Option<PathBuf>, String> {
    if config.storage.backend != StorageBackend::Sqlite {
        return Ok(None);
    }
    let Some(path) = config.storage.sqlite_path.as_deref() else {
        return Err("SQLite backend 缺少 sqlite_path".to_string());
    };
    Ok(Some(PathBuf::from(path)))
}

fn configured_postgres_dsn(config: &RuntimeConfig) -> Result<Option<String>, String> {
    if config.storage.backend != StorageBackend::Postgres {
        return Ok(None);
    }
    #[cfg(not(feature = "postgres"))]
    {
        let _ = config;
        Err("当前服务宿主未启用 postgres feature，无法初始化 PostgreSQL EventLog".into())
    }
    #[cfg(feature = "postgres")]
    {
        postgres_dsn(config).map(Some)
    }
}

#[cfg(feature = "postgres")]
fn postgres_dsn(config: &RuntimeConfig) -> Result<String, String> {
    let env_name = config
        .storage
        .postgres_dsn_env
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| "PostgreSQL backend 缺少 postgres_dsn_env".to_string())?;
    std::env::var(env_name).map_err(|error| {
        format!(
            "PostgreSQL DSN 环境变量 {} 不可用；凭证不能写入运行时配置: {}",
            env_name, error
        )
    })
}

pub fn qx_context(context: &str, error: &QxError) -> String {
    let contract = error.contract();
    let hint = if contract.reconcile_required {
        "（结果未知，需先对账）"
    } else if contract.retryability.allows_retry() {
        "（可重试）"
    } else if contract.retryability.may_retry_eventually() {
        "（需退避后重试）"
    } else {
        ""
    };
    format!(
        "[{}] {context}: {}{hint}",
        contract.code, contract.user_message
    )
}

#[cfg(test)]
mod tests {
    use super::{event_log_exists, open_account_pipeline, PipelineStorage};
    use qx_core::{InstrumentId, Price, Quantity, VenueId};
    use qx_guanxing::QuoteTick;
    use qx_runtime::{OutboxRecovery, RuntimeConfig, RuntimeEventEnvelope};
    use std::path::{Path, PathBuf};

    const FILES_CONFIG: &str =
        include_str!("../../../deploy/qianxing.runtime.strategy-backtest.example.json");

    fn temp_root(label: &str) -> PathBuf {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("workspace root")
            .join("target")
            .join(format!(
                "qx-service-pipeline-{label}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .expect("clock after epoch")
                    .as_nanos()
            ));
        std::fs::create_dir_all(&root).expect("create pipeline fixture root");
        root
    }

    fn config(root: &Path) -> RuntimeConfig {
        let mut config = RuntimeConfig::from_json(FILES_CONFIG).expect("valid file backend config");
        config.storage.data_dir = root.to_string_lossy().into_owned();
        config
    }

    fn append_quote(pipeline: &mut qx_runtime::LiveEventPipeline) {
        pipeline
            .ingest(RuntimeEventEnvelope::market_quote(
                InstrumentId::new("BTCUSDT", VenueId::new("BINANCE"))
                    .expect("valid instrument fixture"),
                QuoteTick::new(
                    10,
                    Price::from_i64(99),
                    Quantity::from_i64(2),
                    Price::from_i64(100),
                    Quantity::from_i64(3),
                    1,
                ),
                11,
                1,
                "service-pipeline-test",
            ))
            .expect("append quote fixture");
    }

    #[test]
    fn configured_file_pipeline_can_be_reopened_as_a_read_only_projection() {
        let root = temp_root("files");
        let config = config(&root);
        let storage = PipelineStorage::from_config(&config).unwrap();
        let mut writer = storage.open("service-pipeline", "USDT").unwrap();
        append_quote(&mut writer);
        drop(writer);
        assert!(event_log_exists(&config, &root, "service-pipeline").unwrap());
        assert!(!event_log_exists(&config, &root, "missing-service-pipeline").unwrap());

        let reader = storage
            .open_read_only("service-pipeline", "USDT")
            .expect("read model uses the configured file backend");
        assert_eq!(reader.log().events().len(), 1);
        drop(reader);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn event_log_size_observation_counts_flat_and_segmented_layouts() {
        let root = temp_root("event-log-size");
        std::fs::write(root.join("flat.json"), b"flat-log").unwrap();
        assert_eq!(
            super::event_log_file_bytes(&root, "flat", false).unwrap(),
            8
        );

        std::fs::create_dir_all(root.join("segments")).unwrap();
        std::fs::write(root.join("segmented.manifest.json"), b"manifest").unwrap();
        std::fs::write(
            root.join("segments/segmented-0000000000000000.jsonl"),
            b"segment-one",
        )
        .unwrap();
        std::fs::write(
            root.join("segments/segmented-0000000000000001.jsonl"),
            b"segment-two",
        )
        .unwrap();
        std::fs::write(
            root.join("segments/unrelated-0000000000000000.jsonl"),
            b"unrelated",
        )
        .unwrap();
        std::fs::write(root.join("segmented-extra.manifest.json"), b"m2").unwrap();
        std::fs::write(
            root.join("segments/segmented-extra-0000000000000000.jsonl"),
            b"extra",
        )
        .unwrap();
        assert_eq!(
            super::event_log_file_bytes(&root, "segmented", true).unwrap(),
            8 + 11 + 11
        );
        let sizes = super::event_log_files_bytes(
            &root,
            &["segmented".into(), "segmented-extra".into()],
            true,
        )
        .unwrap();
        assert_eq!(sizes.get("segmented"), Some(&30));
        assert_eq!(sizes.get("segmented-extra"), Some(&7));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn account_pipeline_uses_the_account_registry_settlement_currency() {
        let root = temp_root("account-currency");
        let mut config = config(&root);
        config.accounts.push(qx_runtime::AccountRuntimeConfig {
            id: "main".into(),
            settlement_currency: Some("USDT".into()),
            initial_cash_raw: None,
            portfolio_id: None,
        });
        let log_name = qx_runtime::account_event_log_name("main", "paper").unwrap();
        let pipeline = open_account_pipeline(&config, &root, &log_name, OutboxRecovery::ReadOnly)
            .expect("account pipeline resolves registry currency and read-only recovery");
        assert_eq!(pipeline.settlement_currency(), "USDT");
        drop(pipeline);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(feature = "sqlite")]
    #[test]
    fn configured_sqlite_pipeline_uses_the_service_feature_forwarding() {
        let root = temp_root("sqlite");
        let mut config = config(&root);
        config.storage.backend = qx_runtime::StorageBackend::Sqlite;
        config.storage.sqlite_path =
            Some(root.join("runtime.sqlite3").to_string_lossy().into_owned());
        let storage = PipelineStorage::from_config(&config).unwrap();
        let mut writer = storage.open("service-sqlite", "USDT").unwrap();
        append_quote(&mut writer);
        drop(writer);
        assert!(event_log_exists(&config, &root, "service-sqlite").unwrap());
        assert!(!event_log_exists(&config, &root, "missing-service-sqlite").unwrap());
        let reader = storage
            .open_read_only("service-sqlite", "USDT")
            .expect("read model uses the configured SQLite backend");
        assert_eq!(reader.log().events().len(), 1);
        drop(reader);
        std::fs::remove_dir_all(root).unwrap();
    }
}
