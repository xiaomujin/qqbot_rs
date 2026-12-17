//! 事件任务准入、诊断与退出。网关分片只负责非阻塞投递，慢插件不能独占主循环。

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use qqbot::App;
use qqbot_api::Event;
use qqbot_gateway::GatewayHandle;
use tokio::task::JoinSet;

/// 分开限制普通消息与互动，防止大量慢命令挤掉只有 3 秒的回执。
struct Lane {
    jobs: JoinSet<()>,
    limit: usize,
    dropped: u64,
}

impl Lane {
    fn new(limit: usize) -> Self {
        Self { jobs: JoinSet::new(), limit: limit.max(1), dropped: 0 }
    }

    fn submit(&mut self, job: impl Future<Output = ()> + Send + 'static) {
        while let Some(result) = self.jobs.try_join_next() {
            report(result);
        }
        if self.jobs.len() >= self.limit {
            self.dropped += 1;
            if self.dropped.is_power_of_two() {
                tracing::warn!(limit = self.limit, dropped = self.dropped, "在途任务已满，丢弃新事件");
            }
            return;
        }
        self.jobs.spawn(job);
    }

    async fn drain(&mut self) {
        while let Some(result) = self.jobs.join_next().await {
            report(result);
        }
    }
}

fn report(result: Result<(), tokio::task::JoinError>) {
    if let Err(error) = result {
        tracing::error!(%error, "事件任务异常退出");
    }
}

/// 在入口统一持有所有派发任务的句柄，不能在接收分支直接等待插件链。
pub async fn serve(app: App, gateway: GatewayHandle, concurrency: usize, buffer: usize) -> Result<()> {
    serve_until(app, gateway, concurrency, buffer, tokio::signal::ctrl_c()).await
}

async fn serve_until(
    mut app: App,
    mut gateway: GatewayHandle,
    concurrency: usize,
    buffer: usize,
    signal: impl Future<Output = std::io::Result<()>>,
) -> Result<()> {
    let mut normal = Lane::new(concurrency.saturating_add(buffer));
    let mut urgent = Lane::new(concurrency.clamp(4, 64));
    let mut stats = tokio::time::interval(Duration::from_secs(60));
    stats.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    stats.tick().await;
    let mut max_wait = Duration::ZERO;
    tokio::pin!(signal);
    loop {
        tokio::select! {
            result = &mut signal => {
                if let Err(error) = result { tracing::error!(%error, "退出信号监听失败"); }
                break;
            }
            event = gateway.recv_timed() => {
                let Some((received, event)) = event else {
                    tracing::warn!("事件通道已关闭");
                    break;
                };
                max_wait = max_wait.max(received.elapsed());
                let lane = match event.as_ref() {
                    Event::Interaction(_) | Event::Ready(_) | Event::Resumed => &mut urgent,
                    _ => &mut normal,
                };
                let dispatcher = app.dispatcher.clone();
                lane.submit(async move { dispatcher.handle_received(received, event).await });
            }
            Some(result) = normal.jobs.join_next(), if !normal.jobs.is_empty() => report(result),
            Some(result) = urgent.jobs.join_next(), if !urgent.jobs.is_empty() => report(result),
            _ = stats.tick() => {
                let render = app.services.render_stats();
                let (permit_wait_max_ms, plugin_max_ms) = app.dispatcher.take_latency_peaks();
                let (enqueued, written, dropped, failed) = app.store.as_ref()
                    .map(|s| s.write_counts()).unwrap_or_default();
                tracing::info!(inflight = normal.jobs.len(), urgent = urgent.jobs.len(),
                    dropped_events = normal.dropped, dropped_urgent = urgent.dropped,
                    gateway_wait_max_ms = max_wait.as_millis(), permit_wait_max_ms, plugin_max_ms,
                    render_timeouts = render.timed_out,
                    render_failed = render.failed, store_enabled = app.store.is_some(),
                    store_pending = enqueued.saturating_sub(written.saturating_add(failed)),
                    store_dropped = dropped, store_failed = failed, "运行统计");
                max_wait = Duration::ZERO;
            }
        }
    }

    let started = Instant::now();
    // 停止新事件与后台刷新，同时给已受理的事件留出收尾时间。
    let finish = async {
        tokio::join!(gateway.shutdown(), app.background.stop(), normal.drain(), urgent.drain());
    };
    if tokio::time::timeout(Duration::from_secs(10), finish).await.is_err() {
        tracing::warn!(inflight = normal.jobs.len(), urgent = urgent.jobs.len(), "退出等待超时，取消剩余任务");
        tokio::join!(normal.jobs.shutdown(), urgent.jobs.shutdown());
    }
    if let Some(store) = app.store.as_ref() {
        store.flush().await.context("退出时消息库未完整提交")?;
    }
    tracing::info!(elapsed_ms = started.elapsed().as_millis(), "已退出");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn shutdown_commits_the_last_batch_before_returning() {
        use qqbot_store::{MessageStore, NewMessage, Scope, StoreConfig};

        let dir = std::env::temp_dir().join(format!("qqbot-stop-{}-{:?}",
            std::process::id(), std::thread::current().id()));
        let db = StoreConfig {
            path: dir.join("stop.db"),
            flush_interval: Duration::from_secs(600),
            ..StoreConfig::default()
        };
        let cfg = qqbot::Config {
            api_base: "http://127.0.0.1:1".into(),
            session_shards: 1,
            tarkov_refresh_hours: 0,
            store: Some(db.clone()),
            resources_basepath: dir.join("resources"),
            ..qqbot::Config::default()
        };
        let app = qqbot::assemble(&cfg).await.unwrap();
        // 保留写端，避免写线程因通道断开自行提交而掩盖关停流程遗漏的屏障。
        let kept = app.store.clone().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw = qqbot_gateway::GatewayConfig::default().with_url(format!("ws://{}", listener.local_addr().unwrap()));
        let gateway = qqbot_gateway::spawn_gateway(app.api.clone(), gw).await.unwrap();
        kept.record(NewMessage {
            id: "tail".into(), scope: Scope::Group, target_id: "G".into(), sender_id: None,
            sender_name: None, event_name: "test".into(), content: "尾批".into(),
            raw: None, created_at: qqbot_store::now_unix(),
        });
        serve_until(app, gateway, 1, 1, std::future::ready(Ok(()))).await.unwrap();
        assert_eq!(kept.write_counts(), (1, 1, 0, 0));
        let reopened = MessageStore::open_async(db).await.unwrap();
        assert_eq!(reopened.recent_texts(Scope::Group, "G", None, 0).await.unwrap(), ["尾批"]);
        drop((kept, reopened));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn slow_messages_do_not_consume_interaction_capacity() {
        let mut normal = Lane::new(2);
        let mut urgent = Lane::new(1);
        for _ in 0..100 {
            normal.submit(std::future::pending());
        }
        assert_eq!((normal.jobs.len(), normal.dropped), (2, 98));
        let (tx, rx) = tokio::sync::oneshot::channel();
        urgent.submit(async move { tx.send(()).unwrap() });
        urgent.drain().await;
        rx.await.unwrap();
        normal.jobs.shutdown().await;
        assert!(normal.jobs.is_empty());
    }
}
