# EventLog capacity, backup, and recovery

Qianxing EventLogs are append-only replay sources. Segmentation reduces steady-state write cost; it does not limit total growth. Do not truncate the active log, remove sealed segments, or treat a new `log_name` as a continuation of an account.

## Capacity alerts

- The API `/metrics` endpoint reports the total bytes for configured account EventLogs on the file backend as `qx_account_event_log_storage_bytes{backend="files"}`. Its warning limit is `qx_account_event_log_storage_warning_bytes`, controlled by `QIANXING_EVENT_LOG_WARN_BYTES` (default 1 GiB). Prometheus rules alert when the limit is reached or the measurement fails.
- `qx-cli paper-check --json` provides a one-shot Paper account size observation with the same limit. It is useful during setup, but it is not a substitute for scraping `/metrics`.
- SQLite and PostgreSQL byte totals are intentionally not estimated by the API. Install `node_exporter` on every host that stores the runtime data directory or database volume and load `qianxing-alerts.yml`; `QianxingStorageFilesystemSpaceLow` alerts below 15% free space. For managed databases without host metrics, configure the provider's storage-capacity alert at the same 15% remaining threshold.
- Keep the runtime API and the database exporter in Prometheus. A missing exporter target is an observability failure; do not interpret missing capacity series as zero usage.

## Safe backup and restore

1. Schedule backups before the filesystem reaches the warning limit. Prefer a filesystem/database snapshot with the store's normal consistency guarantees.
2. For file storage, capture the complete runtime data directory. For a segmented EventLog, this includes each `{log_name}.manifest.json` and every referenced `segments/{log_name}-*.jsonl` file. Keep segment files together with their manifest; individual sealed segments are not independently removable history.
3. For SQLite, use SQLite's online backup mechanism or stop all writers before copying the database and its WAL state. For PostgreSQL, use the managed backup or `pg_dump`/physical backup process appropriate to the deployment.
4. Record a cryptographic checksum for the backup and keep at least one copy outside the runtime/database volume.
5. Restore to an isolated directory or database first, then run the project's read-only health and EventLog checks before switching the runtime to it. Keep the original store unchanged until replay and account projections match.

## Account identity boundary

`account_event_log_name` derives the EventLog name from `account_id` and `venue_id`. Changing either value creates a different account identity and starts a separate ledger; it does not carry forward balances, orders, deduplication history, or replay position. There is no supported in-place retention rotation or segment deletion workflow yet. Capacity remediation is to add storage, move the complete store while preserving identity, or restore the complete store onto a larger volume. Account-history migration needs an explicit lineage/anchor design before it can be automated.
