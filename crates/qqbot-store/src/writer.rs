//! 写线程：批量事务提交。
//!
//! **核心约束：写入绝不能阻塞消息热路径。**
//! 因此 `record` 只做一次 `try_send`，队列满就丢弃并计数，
//! 真正的 SQLite 事务提交全部发生在独立的 OS 线程上。
//!
//! 需要「确定的时刻」时用 `flush()`：它是走**同一条队列**的屏障，
//! 报告上次确认以来的所有提交失败，包括先于屏障的自动提交。热路径不用它。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rusqlite::Connection;
use tokio::sync::oneshot;

use crate::model::NewMessage;

/// 消息 id 是主键 → 重复推送天然被忽略，与内存 dedup 形成双保险。
const INSERT_SQL: &str = "INSERT OR IGNORE INTO messages
    (id, scope, target_id, sender_id, sender_name, event_name, content, raw, created_at)
    VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)";

/// flush 屏障的总超时。
///
/// 写线程正常情况下毫秒级就能确认；超过它说明写线程卡死了（例如 SQLite 被
/// 别的连接长时间锁住），此时**报错**比让调用方无限挂住好。
const FLUSH_TIMEOUT: Duration = Duration::from_secs(5);

/// 写线程的输入。
///
/// 屏障必须和记录走**同一条**通道：分成两条通道的话，
/// 「先 record 再 flush」的两次投递可能被写线程反序看到，
/// 而 flush 承诺的是「**此前**已入队的写入都已提交」。
enum WriteMsg {
    Record(NewMessage),
    /// 写线程先提交缓冲区，再返回截至该屏障的最后一次失败快照。
    Flush(oneshot::Sender<Option<WriteFailure>>),
}

/// 只保存累计行数和最近一次原因，长期没有屏障也不会积压错误列表。
#[derive(Clone)]
struct WriteFailure {
    total_rows: u64,
    cause: Arc<str>,
}

/// 写入侧计数器，用于观测丢弃率。
#[derive(Debug, Default)]
pub struct WriteStats {
    pub enqueued: AtomicU64,
    pub written: AtomicU64,
    /// **从未入队**的记录数（队列满 / 写线程已退出）。与 `failed_rows` 是两回事。
    pub dropped: AtomicU64,
    /// 已入队、却因 SQL 失败随整批丢掉的**行数**。
    ///
    /// 单独计数而不是并进 `dropped`：并进去的话，同一个批次既算进 `enqueued`
    /// 又算进 `dropped`，`enqueued + dropped == 总条数` 这条不变量在真出 SQL 错误时
    /// 就会以「计数不准」的面目失败，把「写入根本没落库」这个真因盖掉。
    pub failed_rows: AtomicU64,
    pub batches: AtomicU64,
}

pub struct WriteHandle {
    tx: SyncSender<WriteMsg>,
    reported_failures: AtomicU64,
    pub stats: Arc<WriteStats>,
}

impl WriteHandle {
    pub fn spawn(
        conn: Connection,
        queue: usize,
        flush_interval: Duration,
        flush_batch: usize,
    ) -> Result<Self> {
        let (tx, rx) = std::sync::mpsc::sync_channel(queue.max(1));
        let stats = Arc::new(WriteStats::default());
        let thread_stats = Arc::clone(&stats);
        std::thread::Builder::new()
            .name("qqbot-store-writer".into())
            .spawn(move || writer_loop(conn, rx, flush_interval, flush_batch, thread_stats))
            // 线程创建失败是**环境/资源**问题（EAGAIN、线程数上限），不是代码 bug。
            // 上报给调用方走降级路径，而不是 panic 掉整个机器人。
            .context("启动存储写线程失败")?;
        Ok(Self { tx, stats, reported_failures: AtomicU64::new(0) })
    }

    /// 非阻塞投递。队列满时**丢弃并计数**，绝不阻塞调用方。
    pub fn record(&self, msg: NewMessage) {
        match self.tx.try_send(WriteMsg::Record(msg)) {
            Ok(()) => {
                self.stats.enqueued.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Full(_)) => {
                self.stats.dropped.fetch_add(1, Ordering::Relaxed);
                metrics::counter!("qqbot_store_write_dropped_total", "reason" => "queue_full")
                    .increment(1);
            }
            Err(TrySendError::Disconnected(_)) => {
                self.stats.dropped.fetch_add(1, Ordering::Relaxed);
                metrics::counter!("qqbot_store_write_dropped_total", "reason" => "writer_gone")
                    .increment(1);
            }
        }
    }

    /// 报告调用开始时尚未确认、且位于本屏障之前的提交失败。
    ///
    /// 存在的理由是测试与运维工具都需要一个确定的时刻 —— 在此之前，
    /// 「写入什么时候落盘」只能靠 sleep 猜 `flush_interval`（猜短了假失败、
    /// 猜长了白等）。消息热路径（`record`）不用它，仍然是纯 `try_send`。
    ///
    /// 这里刻意不阻塞：本函数是 `async`，可能跑在 runtime 的 worker 线程上，
    /// 而 `SyncSender::send` 是同步阻塞调用 —— 写线程正忙时它会把 worker
    /// 整个卡住。所以队列满时用 `try_send` 重试，每次让出 1ms：
    /// 只要写线程还在消费，队列迟早会腾出位置。
    ///
    /// 让出 1ms 而不是 `yield_now()`：写线程是**独立 OS 线程**，`yield_now` 只是把
    /// 当前任务放回 runtime 队列，队列持续满载时它会变成跑满整个超时的忙等。
    pub async fn flush(&self) -> Result<()> {
        let reported = self.reported_failures.load(Ordering::Relaxed);
        let (ack, rx) = oneshot::channel();
        let mut pending = WriteMsg::Flush(ack);
        let deadline = Instant::now() + FLUSH_TIMEOUT;

        loop {
            match self.tx.try_send(pending) {
                Ok(()) => break,
                Err(TrySendError::Full(msg)) => {
                    pending = msg;
                    if Instant::now() >= deadline {
                        anyhow::bail!("存储写队列持续满载，flush 未能在 {FLUSH_TIMEOUT:?} 内入队");
                    }
                    // 真的睡一小会儿：写线程是独立 OS 线程，空转让不出任何东西给它。
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                Err(TrySendError::Disconnected(_)) => {
                    anyhow::bail!("存储写线程已退出，无法 flush");
                }
            }
        }

        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, rx).await {
            Ok(Ok(Some(failure))) if failure.total_rows > reported => {
                // oneshot 发送成功后接收方仍可能被取消。只在实际收到结果后确认，
                // 且并发屏障乱序返回时，较旧的快照不能让已确认行数倒退。
                self.reported_failures.fetch_max(failure.total_rows, Ordering::Relaxed);
                let rows = failure.total_rows - reported;
                anyhow::bail!("存储写入失败：{rows} 行，最近一次错误：{}", failure.cause)
            }
            Ok(Ok(_)) => Ok(()),
            // oneshot 发送端被丢弃：写线程在提交之前退出了。
            Ok(Err(_)) => anyhow::bail!("存储写线程在确认 flush 之前退出"),
            Err(_) => anyhow::bail!("等待存储写线程 flush 超时（{FLUSH_TIMEOUT:?}）"),
        }
    }
}

fn writer_loop(
    mut conn: Connection,
    rx: Receiver<WriteMsg>,
    flush_interval: Duration,
    flush_batch: usize,
    stats: Arc<WriteStats>,
) {
    let flush_batch = flush_batch.max(1);
    // 0 间隔会让下面的循环变成忙等。
    let flush_interval = flush_interval.max(Duration::from_millis(1));
    let mut buf: Vec<NewMessage> = Vec::with_capacity(flush_batch);

    // ⚠️ 截止时间必须锚定在**本批第一条消息**上，不能每条消息都重新计时。
    // 否则只要消息到达间隔小于 flush_interval，recv_timeout 就永远返回 Ok、
    // 超时分支永不触发，缓冲区会一直攒到 flush_batch 才落盘 ——
    // 崩溃丢失窗口从「一个间隔」被放大到「一整批」（5 msg/s 下约 100 秒）。
    let mut started = Instant::now();
    let mut last_failure = None;

    loop {
        let next = if buf.is_empty() {
            // 无待提交记录时没有截止时间。继续用过期的 deadline 会空转占满一核。
            rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
        } else {
            let wait = flush_interval.saturating_sub(started.elapsed());
            if wait.is_zero() {
                // 队列持续非空时 recv_timeout(0) 仍能取到记录，必须优先处理到期批次。
                Err(RecvTimeoutError::Timeout)
            } else {
                rx.recv_timeout(wait)
            }
        };
        match next {
            Ok(WriteMsg::Record(msg)) => {
                // 新批次从第一条消息开始计时。
                if buf.is_empty() {
                    started = Instant::now();
                }
                buf.push(msg);
                if buf.len() >= flush_batch {
                    flush(&mut conn, &mut buf, &stats, &mut last_failure);
                }
            }
            Ok(WriteMsg::Flush(ack)) => {
                flush(&mut conn, &mut buf, &stats, &mut last_failure);
                let _ = ack.send(last_failure.clone());
            }
            Err(RecvTimeoutError::Timeout) => flush(&mut conn, &mut buf, &stats, &mut last_failure),
            Err(RecvTimeoutError::Disconnected) => {
                flush(&mut conn, &mut buf, &stats, &mut last_failure);
                tracing::info!("消息存储写线程退出");
                return;
            }
        }
    }
}

/// 所有提交路径都更新同一份失败快照，后续成功的批次不能覆盖它。
fn flush(
    conn: &mut Connection,
    buf: &mut Vec<NewMessage>,
    stats: &WriteStats,
    last_failure: &mut Option<WriteFailure>,
) {
    if buf.is_empty() {
        return;
    }
    let started = Instant::now();
    let rows = buf.len();

    let result = (|| -> rusqlite::Result<()> {
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(INSERT_SQL)?;
            for m in buf.iter() {
                stmt.execute(rusqlite::params![
                    m.id,
                    m.scope.as_str(),
                    m.target_id,
                    m.sender_id,
                    m.sender_name,
                    m.event_name,
                    m.truncated_content().as_ref(),
                    m.raw,
                    m.created_at,
                ])?;
            }
        }
        tx.commit()
    })();

    match result {
        Ok(()) => {
            stats.written.fetch_add(rows as u64, Ordering::Relaxed);
            stats.batches.fetch_add(1, Ordering::Relaxed);
            metrics::counter!("qqbot_store_written_total").increment(rows as u64);
            metrics::histogram!("qqbot_store_flush_seconds")
                .record(started.elapsed().as_secs_f64());
            tracing::debug!(rows, elapsed_ms = started.elapsed().as_millis() as u64, "消息已入库");
        }
        Err(err) => {
            // 写失败不 panic：丢一批总比整个机器人挂掉好。但**要报出去** ——
            // 热路径的 record 没有回调可报，屏障有。
            stats.failed_rows.fetch_add(rows as u64, Ordering::Relaxed);
            metrics::counter!("qqbot_store_write_failed_total", "reason" => "sql_error")
                .increment(rows as u64);
            tracing::warn!(rows, error = %err, "消息批量入库失败，本批丢弃");
            *last_failure = Some(WriteFailure {
                total_rows: stats.failed_rows.load(Ordering::Relaxed),
                cause: err.to_string().into(),
            });
        }
    }
    buf.clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn unconsumed_barrier_response_does_not_clear_failure() {
        // 空库故意不建表，满批提交必然失败。
        let writer = WriteHandle::spawn(Connection::open_in_memory().unwrap(), 8, Duration::ZERO, 1).unwrap();
        writer.record(NewMessage {
            id: "M".into(), scope: crate::Scope::Group, target_id: "G".into(),
            sender_id: None, sender_name: None, event_name: "test".into(),
            content: "测试".into(), raw: None, created_at: 0,
        });
        let (cancelled, abandoned) = oneshot::channel();
        drop(abandoned);
        writer.tx.try_send(WriteMsg::Flush(cancelled)).unwrap();
        let (ack, unread) = oneshot::channel();
        writer.tx.try_send(WriteMsg::Flush(ack)).unwrap();
        // 下一条 FIFO 应答抵达，证明前一条应答已经发出，但调用方尚未读取。
        let (ack, next) = oneshot::channel();
        writer.tx.try_send(WriteMsg::Flush(ack)).unwrap();
        assert_eq!(next.await.unwrap().unwrap().total_rows, 1);
        drop(unread);
        assert!(writer.flush().await.unwrap_err().to_string().contains("1 行"));
        writer.flush().await.unwrap();
    }
}
