//! 消息持久化与保留期清理。
//!
//! # 在系统中的位置
//!
//! ```text
//!   GatewayActor ──► Dispatcher ──► MessageStore::record  (try_send，非阻塞)
//!                        │                    │
//!                        │                    ▼
//!                        │            ┌──────────────────┐
//!                        │            │ 有界队列 4096    │ 满则丢弃并计数
//!                        │            └────────┬─────────┘
//!                        │                     ▼
//!                        │            [写线程] 批量事务 ──► SQLite (WAL)
//!                        │                                    ▲
//!                        └──► 词云插件 ──► recent_texts ──► [读线程]（独立连接）
//!
//!   [清理任务] tokio interval ──► purge_before(now - 365d)
//! ```
//!
//! 三条设计红线：
//!
//! 1. **写入不阻塞热路径**：`record` 只做一次 `try_send`，SQLite 事务在独立 OS 线程上批量提交。
//! 2. **读写分连接**：WAL 下读不阻塞写，慢查询（词云扫上万行）不会卡住写入。
//! 3. **消息 id 即主键**：重复推送天然幂等，不依赖内存 dedup 缓存。

mod model;
mod reader;
mod resource;
mod schema;
mod writer;

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};

pub use model::{fmt_unix, now_unix, NewMessage, Scope, MAX_CONTENT_CHARS};
pub use resource::{
    Ammo, REFRESH_SETTING_KEY, TarkovCounts, TarkovItem, TarkovObjective, TarkovPrereq, TarkovReward, TarkovSuccessor, TarkovTask,
    TarkovTaskDetail, TarkovTaskFail, TarkovTaskKey,
    KeywordEntry, Resource, ResourceScope, ResourceSpec, ResourceStore, DEFAULT_SYSTEM_CONTROLLER,
    SYSTEM_OWNER,
};

use reader::ReadHandle;
use writer::WriteHandle;

/// 一天的秒数。
pub const DAY_SECS: u64 = 24 * 3600;

/// 打开资源库。
///
/// 与消息库**共用同一个数据库文件**，但用独立连接 —— 资源操作由管理命令触发，
/// 频率是人手级别，没必要挤进消息的批量写线程。
///
/// 异步入口：`Connection::open` 与 `PRAGMA journal_mode = WAL` 都是同步阻塞 IO，
/// 不该直接跑在 runtime 的 worker 线程上。
pub async fn open_resource_store(path: std::path::PathBuf) -> Result<ResourceStore> {
    tokio::task::spawn_blocking(move || {
        let conn = schema::open(&path)?;
        // 自己保证表存在，**不能**依赖「消息库先打开」这个调用顺序 ——
        // 顺序一变就会变成只有运行时才暴露的 `no such table: resources`。
        // `migrate` 本身是幂等的（有测试守着）。
        schema::migrate(&conn)?;
        Ok(ResourceStore::new(conn))
    })
    .await
    .context("资源库初始化任务 panic")?
}

#[derive(Debug, Clone)]
pub struct StoreConfig {
    pub path: PathBuf,
    /// 保留期：早于 `now - retention` 的消息会被定时清理。
    pub retention: Duration,
    /// 写入队列容量。满了就丢弃并计数 —— 绝不阻塞消息热路径。
    pub write_queue: usize,
    /// 批量提交间隔：低峰期消息不会在内存里久留。
    pub flush_interval: Duration,
    /// 攒够这么多行立刻提交，不必等间隔。
    pub flush_batch: usize,
    /// 清理任务的执行间隔。
    pub sweep_interval: Duration,
}

impl Default for StoreConfig {
    fn default() -> Self {
        Self {
            path: PathBuf::from("data/qqbot.db"),
            retention: Duration::from_secs(365 * DAY_SECS),
            write_queue: 4096,
            flush_interval: Duration::from_millis(250),
            flush_batch: 512,
            sweep_interval: Duration::from_secs(6 * 3600),
        }
    }
}

impl StoreConfig {
    pub fn retention_days(&self) -> u64 {
        self.retention.as_secs() / DAY_SECS
    }
}

#[derive(Debug, Clone)]
pub struct StoreStats {
    pub rows: u64,
    /// 已入队的记录数。
    pub enqueued: u64,
    /// 已提交入库的记录数。
    pub written: u64,
    /// **从未入队**的记录数（队列满 / 写线程已退出）。
    pub dropped: u64,
    /// 已入队、却因 SQL 失败随整批丢掉的行数。
    ///
    /// 与 `dropped` 分开：`written + failed_rows == enqueued` 才是那条能一眼看出
    /// 「写入有没有落库」的不变量。混在一起会让 SQL 失败伪装成队列压力。
    pub failed_rows: u64,
    pub batches: u64,
    pub retention_days: u64,
}

pub struct MessageStore {
    writer: WriteHandle,
    reader: ReadHandle,
    cfg: StoreConfig,
}

impl MessageStore {
    /// 打开数据库、建表，并启动读写线程。
    pub fn open(cfg: StoreConfig) -> Result<Arc<Self>> {
        let write_conn = schema::open(&cfg.path)?;
        schema::migrate(&write_conn)?;
        // 读线程用**独立连接**：WAL 下读不阻塞写。
        let read_conn = schema::open(&cfg.path)?;

        let writer = WriteHandle::spawn(
            write_conn,
            cfg.write_queue,
            cfg.flush_interval,
            cfg.flush_batch,
        )?;
        let reader = ReadHandle::spawn(read_conn)?;

        tracing::info!(
            path = %cfg.path.display(),
            retention_days = cfg.retention_days(),
            write_queue = cfg.write_queue,
            "消息存储已打开"
        );
        Ok(Arc::new(Self { writer, reader, cfg }))
    }

    /// 异步入口：把建库 / PRAGMA / 建线程这些**同步阻塞**工作挪到阻塞线程池。
    ///
    /// `open` 内部有 `create_dir_all`、`Connection::open`，以及
    /// `PRAGMA journal_mode = WAL`（涉及文件创建与 fsync）——都是同步阻塞 IO，
    /// 不该直接跑在 runtime 的 worker 线程上。
    pub async fn open_async(cfg: StoreConfig) -> Result<Arc<Self>> {
        tokio::task::spawn_blocking(move || Self::open(cfg))
            .await
            .context("存储初始化任务 panic")?
    }

    /// 投递一条消息入库。**非阻塞**：队列满时丢弃并计数。
    pub fn record(&self, msg: NewMessage) {
        self.writer.record(msg);
    }

    /// 提交屏障之前已入队的写入，报告自上次确认以来的 SQL 失败（含自动提交）。
    ///
    /// 成功表示该区间无丢批。失败按调用开始时的已确认行数计算，并发屏障可能报告
    /// 同一故障。超时或取消的调用不会确认故障，后续屏障仍能观察到它。
    ///
    /// 给测试与运维工具用（在这之前只能 sleep 猜 `flush_interval`）。
    /// 消息热路径不用它 —— `record` 仍然是非阻塞的。
    pub async fn flush(&self) -> Result<()> {
        self.writer.flush().await
    }

    /// 某会话在时间窗口内的正文（按时间倒序）。
    /// `sender_id` 为 `None` 表示不限发送者；`Some` 只看这个人（「我的词云」）。
    pub async fn recent_texts(
        &self,
        scope: Scope,
        target_id: &str,
        sender_id: Option<&str>,
        since: i64,
    ) -> Result<Vec<String>> {
        self.recent_texts_excluding(scope, target_id, sender_id, since, None).await
    }

    /// 同 [`MessageStore::recent_texts`]，但按消息 id 跳过一条（当前触发查询的消息）。
    ///
    /// 只能按主键排除：同正文、同时间戳的历史消息仍属于语料，不能用正文或时间戳去重。
    pub async fn recent_texts_excluding(
        &self,
        scope: Scope,
        target_id: &str,
        sender_id: Option<&str>,
        since: i64,
        exclude_id: Option<&str>,
    ) -> Result<Vec<String>> {
        self.reader
            .recent_texts(scope.as_str(), target_id, sender_id, since, exclude_id)
            .await
    }

    /// 删除早于 `cutoff`（Unix 秒）的消息，返回删除行数。
    pub async fn purge_before(&self, cutoff: i64) -> Result<usize> {
        self.reader.purge_before(cutoff).await
    }

    /// 当前总行数。
    pub async fn count(&self) -> Result<u64> {
        self.reader.count().await
    }

    pub fn retention(&self) -> Duration {
        self.cfg.retention
    }

    pub fn config(&self) -> &StoreConfig {
        &self.cfg
    }

    /// 无需查询数据库的写入计数，依次为已入队、已提交、未入队丢弃、SQL 失败行数。
    /// 各字段独立瞬时采样，并发写入时不保证四者来自同一时刻。
    pub fn write_counts(&self) -> (u64, u64, u64, u64) {
        let s = &self.writer.stats;
        (
            s.enqueued.load(Ordering::Relaxed),
            s.written.load(Ordering::Relaxed),
            s.dropped.load(Ordering::Relaxed),
            s.failed_rows.load(Ordering::Relaxed),
        )
    }

    pub async fn stats(&self) -> Result<StoreStats> {
        let rows = self.count().await?;
        let (enqueued, written, dropped, failed_rows) = self.write_counts();
        Ok(StoreStats {
            rows,
            enqueued,
            written,
            dropped,
            failed_rows,
            batches: self.writer.stats.batches.load(Ordering::Relaxed),
            retention_days: self.cfg.retention_days(),
        })
    }

    /// 启动保留期清理定时任务。
    ///
    /// `tokio::time::interval` 的第一次 tick 立即触发，因此进程启动时就会清理一次，
    /// 不必等到第一个间隔过去。
    pub fn spawn_sweeper(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let store = Arc::clone(self);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(store.cfg.sweep_interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                // 收窄转换 + 饱和减法：裸 `now - x` 在 release 下会静默回绕成
                // 一个巨大正数，让下面的 DELETE 清空全表。
                let retention_secs =
                    i64::try_from(store.cfg.retention.as_secs()).unwrap_or(i64::MAX);
                let cutoff = now_unix().saturating_sub(retention_secs);
                match store.purge_before(cutoff).await {
                    Ok(0) => tracing::debug!(cutoff, "保留期清理：无需删除"),
                    Ok(deleted) => {
                        metrics::counter!("qqbot_store_purged_total").increment(deleted as u64);
                        tracing::info!(
                            deleted,
                            cutoff,
                            cutoff_at = %fmt_unix(cutoff),
                            "保留期清理完成"
                        );
                    }
                    Err(err) => tracing::warn!(error = %err, "保留期清理失败"),
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 保留期默认一年；不足一天的部分按整天向下取整。
    #[test]
    fn retention_days_truncates_partial_days() {
        assert_eq!(StoreConfig::default().retention_days(), 365, "默认保留一年");

        let cfg = StoreConfig {
            retention: Duration::from_secs(365 * DAY_SECS + 3600),
            ..StoreConfig::default()
        };
        assert_eq!(cfg.retention_days(), 365, "多出来的 1 小时不算一天");
    }
}
