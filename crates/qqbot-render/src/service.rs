use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use moka::sync::Cache;
use tokio::sync::{mpsc, oneshot, Semaphore};

use crate::card::Card;
use crate::error::RenderError;
use crate::svg::{RenderedImage, SvgRenderer};
use crate::template::TemplateEngine;

/// 渲染服务配置。
#[derive(Debug, Clone)]
pub struct RenderConfig {
    /// 并发渲染数。resvg 是纯 CPU 工作，取 CPU 核数即可。
    pub workers: usize,
    /// 单次渲染的总预算，包含入队、等待并发许可和渲染。
    pub timeout: Duration,
    /// 结果缓存条数。
    pub cache_capacity: u64,
    /// 默认输出倍率（2.0 = 高清）。
    pub default_scale: f32,
    /// 队列容量。满时 `send` 会等待，形成背压。
    pub queue_capacity: usize,
}

impl Default for RenderConfig {
    fn default() -> Self {
        Self {
            workers: std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4),
            timeout: Duration::from_secs(3),
            cache_capacity: 512,
            default_scale: 2.0,
            queue_capacity: 256,
        }
    }
}

/// 渲染来源。
#[derive(Debug, Clone)]
pub enum RenderSource {
    /// 使用内置/已注册模板。
    Template { name: String, data: serde_json::Value },
    /// 直接给出 SVG 源码（例如词云这类由算法生成的布局）。
    Svg(String),
}

impl RenderSource {
    fn label(&self) -> &str {
        match self {
            RenderSource::Template { name, .. } => name,
            RenderSource::Svg(_) => "<inline-svg>",
        }
    }

    fn feed(&self, feed: &mut impl FnMut(&[u8])) {
        match self {
            RenderSource::Template { name, data } => {
                feed(name.as_bytes());
                feed(data.to_string().as_bytes());
            }
            RenderSource::Svg(svg) => feed(svg.as_bytes()),
        }
    }
}

/// 一次渲染请求。
#[derive(Debug, Clone)]
pub struct RenderRequest {
    pub source: RenderSource,
    /// 输出倍率；`<= 0` 表示用服务默认值。
    pub scale: f32,
    pub cache: bool,
}

impl RenderRequest {
    pub fn new(template: impl Into<String>, data: serde_json::Value) -> Self {
        Self {
            source: RenderSource::Template { name: template.into(), data },
            scale: 0.0,
            cache: true,
        }
    }

    /// 直接渲染一段 SVG 源码。
    pub fn from_svg(svg: impl Into<String>) -> Self {
        Self { source: RenderSource::Svg(svg.into()), scale: 0.0, cache: true }
    }

    pub fn template_name(&self) -> &str {
        self.source.label()
    }

    pub fn with_scale(mut self, scale: f32) -> Self {
        self.scale = scale;
        self
    }

    pub fn without_cache(mut self) -> Self {
        self.cache = false;
        self
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RenderStats {
    pub hits: u64,
    pub misses: u64,
    pub rendered: u64,
    pub failed: u64,
    pub timed_out: u64,
}

#[derive(Default)]
struct Metrics {
    hits: AtomicU64,
    misses: AtomicU64,
    rendered: AtomicU64,
    failed: AtomicU64,
    timed_out: AtomicU64,
}

struct Job {
    request: RenderRequest,
    key: u64,
    deadline: tokio::time::Instant,
    ack: oneshot::Sender<Result<RenderedImage, RenderError>>,
}

impl Job {
    /// 调用方可能已取消，也可能尚未被唤醒去处理超时。后一种情况要明确回报超时，
    /// 直接丢弃发送端会让等待中的调用方误判成任务被取消。
    fn into_pending(self) -> Option<Self> {
        if self.ack.is_closed() {
            return None;
        }
        if tokio::time::Instant::now() >= self.deadline {
            let _ = self.ack.send(Err(RenderError::Timeout));
            return None;
        }
        Some(self)
    }
}

/// 渲染服务。
///
/// 结构上等价于「渲染 actor 池」：
/// - 有界 `mpsc` 队列 → 调用方背压
/// - `Semaphore` 限制并发渲染数
/// - CPU 密集的 resvg 调用跑在 `spawn_blocking`，不阻塞异步执行器
/// - 调用方 `timeout` 即可降级，不会拖垮上游
#[derive(Clone)]
pub struct RenderService {
    tx: mpsc::Sender<Job>,
    cache: Cache<u64, Arc<RenderedImage>>,
    timeout: Duration,
    default_scale: f32,
    metrics: Arc<Metrics>,
}

impl RenderService {
    pub fn new(cfg: RenderConfig) -> Self {
        let cache = Cache::builder().max_capacity(cfg.cache_capacity).build();
        let (tx, rx) = mpsc::channel(cfg.queue_capacity);

        let engine = Arc::new(TemplateEngine::new());
        let renderer = Arc::new(SvgRenderer::new());
        let metrics = Arc::new(Metrics::default());

        tracing::info!(
            workers = cfg.workers,
            fonts = renderer.font_count(),
            templates = ?engine.template_names(),
            "渲染服务已启动"
        );

        tokio::spawn(dispatcher(
            rx,
            engine,
            renderer,
            cache.clone(),
            Arc::new(Semaphore::new(cfg.workers.max(1))),
            metrics.clone(),
        ));

        Self {
            tx,
            cache,
            timeout: cfg.timeout,
            default_scale: cfg.default_scale,
            metrics,
        }
    }

    pub fn stats(&self) -> RenderStats {
        RenderStats {
            hits: self.metrics.hits.load(Ordering::Relaxed),
            misses: self.metrics.misses.load(Ordering::Relaxed),
            rendered: self.metrics.rendered.load(Ordering::Relaxed),
            failed: self.metrics.failed.load(Ordering::Relaxed),
            timed_out: self.metrics.timed_out.load(Ordering::Relaxed),
        }
    }

    /// 便捷入口：按模板名渲染。
    ///
    /// 通用的按名渲染留在这一层（self-test 与未来模板要用），
    /// **不进插件面** —— 插件用 `Self::render_card`。
    pub async fn render_template(
        &self,
        template: &str,
        data: serde_json::Value,
    ) -> Result<RenderedImage, RenderError> {
        self.render(RenderRequest::new(template, data)).await
    }

    /// 便捷入口：渲染一张 `Card`。
    ///
    /// 模板名与几何都由 `Card` 决定，所以调用方拿不到「选错模板」或
    /// 「高度算错」的机会 —— 这正是这个类型存在的理由。
    ///
    /// 倍率**不**直接用服务默认值：`MAX_DIMENSION` 限的是输出像素，
    /// 长文卡（早报那种 30 行）在 2.0 下会超过它，渲染器会直接报 `BadSize`，
    /// 整条消息变错误。所以让卡片自己挑放得下的档位（见 `Card::fit_scale`）。
    pub async fn render_card(&self, card: &Card) -> Result<RenderedImage, RenderError> {
        let scale = card.fit_scale(self.default_scale);
        self.render(RenderRequest::new(card.template(), card.to_data()).with_scale(scale))
            .await
    }

    /// 便捷入口：直接渲染 SVG 源码。
    pub async fn render_svg(&self, svg: impl Into<String>) -> Result<RenderedImage, RenderError> {
        self.render(RenderRequest::from_svg(svg)).await
    }

    pub async fn render(&self, req: RenderRequest) -> Result<RenderedImage, RenderError> {
        let scale = if req.scale > 0.0 { req.scale } else { self.default_scale };
        let key = cache_key(&req.source, scale);
        let use_cache = req.cache;

        if use_cache && let Some(hit) = self.cache.get(&key) {
            self.metrics.hits.fetch_add(1, Ordering::Relaxed);
            metrics::counter!("qqbot_render_cache_total", "result" => "hit").increment(1);
            return Ok((*hit).clone());
        }

        // 入队和等结果共用一个计时器。队列满时 send 本身就会等，不能只给回执限时。
        let budget = tokio::time::sleep(self.timeout);
        let (ack_tx, ack_rx) = oneshot::channel();
        let job = Job {
            request: RenderRequest { scale, ..req },
            key,
            deadline: budget.deadline(),
            ack: ack_tx,
        };

        let result = tokio::select! {
            biased;
            _ = budget => Err(RenderError::Timeout),
            result = async {
                self.tx.send(job).await.map_err(|_| RenderError::Closed)?;
                ack_rx.await.unwrap_or(Err(RenderError::Canceled))
            } => result,
        };
        if matches!(result, Err(RenderError::Timeout)) {
            self.metrics.timed_out.fetch_add(1, Ordering::Relaxed);
            metrics::counter!("qqbot_render_timeout_total").increment(1);
        }
        result
    }
}

async fn dispatcher(
    mut rx: mpsc::Receiver<Job>,
    engine: Arc<TemplateEngine>,
    renderer: Arc<SvgRenderer>,
    cache: Cache<u64, Arc<RenderedImage>>,
    sem: Arc<Semaphore>,
    metrics: Arc<Metrics>,
) {
    while let Some(job) = rx.recv().await {
        let Some(mut job) = job.into_pending() else { continue };
        if job.request.cache && let Some(hit) = cache.get(&job.key) {
            metrics.hits.fetch_add(1, Ordering::Relaxed);
            let _ = job.ack.send(Ok((*hit).clone()));
            continue;
        }
        metrics.misses.fetch_add(1, Ordering::Relaxed);
        metrics::counter!("qqbot_render_cache_total", "result" => "miss").increment(1);

        // 并发已满时在此等待 → recv 暂停 → 队列填满 → 调用方背压。
        let permit = tokio::select! {
            _ = job.ack.closed() => continue,
            permit = sem.clone().acquire_owned() => match permit {
                Ok(permit) => permit,
                Err(_) => break,
            },
        };
        let Some(job) = job.into_pending() else { continue };

        let engine = engine.clone();
        let renderer = renderer.clone();
        let cache = cache.clone();
        let metrics = metrics.clone();

        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            // blocking 线程池也可能排队。真正开工前再检查一次，已开工的渲染允许完成。
            let Some(job) = job.into_pending() else { return };
            let result = render_one(&engine, &renderer, &job.request);
            match &result {
                Ok(img) => {
                    metrics.rendered.fetch_add(1, Ordering::Relaxed);
                    metrics::counter!("qqbot_render_total", "result" => "ok").increment(1);
                    metrics::histogram!("qqbot_render_bytes").record(img.png.len() as f64);
                    if job.request.cache {
                        cache.insert(job.key, Arc::new(img.clone()));
                    }
                }
                Err(err) => {
                    metrics.failed.fetch_add(1, Ordering::Relaxed);
                    metrics::counter!("qqbot_render_total", "result" => "err").increment(1);
                    tracing::warn!(error = %err, source = %job.request.template_name(), "渲染失败");
                }
            }
            let _ = job.ack.send(result);
        });
    }
}

fn render_one(
    engine: &TemplateEngine,
    renderer: &SvgRenderer,
    req: &RenderRequest,
) -> Result<RenderedImage, RenderError> {
    // 两个分支只是所有权不同：模板渲染必然产出 String，内联 SVG 只是借用。
    // 用 Cow 避免为了统一类型而整体克隆一份 SVG（词云有 10–20KB）。
    let svg: std::borrow::Cow<'_, str> = match &req.source {
        RenderSource::Template { name, data } => std::borrow::Cow::Owned(engine.render(name, data)?),
        RenderSource::Svg(svg) => std::borrow::Cow::Borrowed(svg.as_str()),
    };
    renderer.render_png(&svg, req.scale)
}

/// 稳定哈希（FNV-1a），用作缓存 key。
fn cache_key(source: &RenderSource, scale: f32) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    {
        let mut feed = |bytes: &[u8]| {
            for b in bytes {
                h ^= *b as u64;
                h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
        };
        feed(&scale.to_bits().to_le_bytes());
        source.feed(&mut feed);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::card::CARD_DEFAULT_WIDTH;
    use serde_json::json;

    fn svc() -> RenderService {
        RenderService::new(RenderConfig {
            workers: 2,
            timeout: Duration::from_secs(5),
            cache_capacity: 16,
            default_scale: 2.0,
            queue_capacity: 8,
        })
    }

    #[tokio::test]
    async fn full_queue_uses_the_same_timeout_as_rendering() {
        let mut s = svc();
        s.timeout = Duration::from_millis(30);
        // 只占队列槽位，不发送任务。即使调度器空闲，调用也只能在入队阶段超时。
        let _full = s.tx.reserve_many(s.tx.max_capacity()).await.unwrap();
        let result = tokio::time::timeout(Duration::from_secs(2), s.render_svg("unused"))
            .await.expect("入队等待未受渲染预算约束");
        assert!(matches!(result, Err(RenderError::Timeout)));
        assert_eq!(s.stats().timed_out, 1);
    }

    #[test]
    fn abandoned_jobs_do_not_render_when_workers_are_released() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time().max_blocking_threads(1).build().unwrap();
        rt.block_on(async {
            let mut s = RenderService::new(RenderConfig {
                workers: 1,
                queue_capacity: 1,
                timeout: Duration::from_secs(120),
                ..RenderConfig::default()
            });
            // 占住唯一的 blocking 线程：第一个任务拿到许可但还未开工，第二个等许可。
            let (started, ready) = oneshot::channel();
            let (release, blocked) = oneshot::channel();
            tokio::task::spawn_blocking(move || {
                started.send(()).unwrap();
                let _ = blocked.blocking_recv();
            });
            ready.await.unwrap();
            let first = s.clone();
            let task = tokio::spawn(async move { first.render_svg("已取消").await });
            tokio::time::timeout(Duration::from_secs(2), async {
                while s.stats().misses == 0 {
                    tokio::task::yield_now().await;
                }
            }).await.unwrap();
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
            s.timeout = Duration::from_millis(30);
            assert!(matches!(s.render_svg("已过期").await, Err(RenderError::Timeout)));

            // 用下一次成功的渲染作屏障。前两个请求都是非法 SVG，执行过任一个就会计入失败。
            release.send(()).unwrap();
            s.timeout = Duration::from_secs(120);
            s.render_svg(r#"<svg xmlns="http://www.w3.org/2000/svg" width="2" height="2"/>"#)
                .await.unwrap();
            let stats = s.stats();
            assert_eq!(stats.timed_out, 1);
            assert_eq!(stats.failed, 0);
            assert_eq!(stats.rendered, 1);
        });
    }

    #[tokio::test]
    async fn renders_card_and_caches() {
        let s = svc();
        let data = json!({
            "title": "签到成功",
            "rows": [{"label": "小明", "value": "+1 天"}],
            "width": 720,
            "height": 240
        });

        let first = s.render_template("card.svg", data.clone()).await.unwrap();
        assert_eq!((first.width, first.height), (1440, 480));

        let second = s.render_template("card.svg", data).await.unwrap();
        assert_eq!(first.png, second.png);

        let st = s.stats();
        assert!(st.hits >= 1, "第二次应命中缓存: {st:?}");

        // 内联 SVG 走同一条队列，倍率同样取服务默认值。
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="60" height="40"><rect width="60" height="40" fill="#00ff00"/></svg>"##;
        let img = s.render_svg(svg).await.unwrap();
        assert_eq!((img.width, img.height), (120, 80));
    }

    /// 几何断言：渲染出来的像素尺寸必须正好是 `card.width() × card.height()`
    /// 再乘输出倍率，且长文卡必须自己把倍率降到放得下的档位。
    ///
    /// 这一条是本次重构**新得到**的能力：以前高度是各插件自己算的，
    /// 算错只会让页脚压住最后一行 —— 渲染照样成功，没有任何东西会失败。
    /// 现在几何由 `Card` 一处负责，这条测试把它钉住。
    ///
    /// 长文卡那一半钉的是「渲染直接失败」：`MAX_DIMENSION` 限的是输出像素，
    /// 30 行约 2000 用户坐标，2.0 会变成 4000+ 刚好越界 —— 那种失败在群里
    /// 表现为「日报发不出来」，日志里只有一句 `BadSize`。
    ///
    /// 超时按仓库既有约定放宽到 120 秒：debug 下渲染慢 25~31 倍，
    /// 几十个测试并行时 5 秒会偶发超时（见 AGENTS.md §1）。
    #[tokio::test]
    async fn render_card_pixels_match_the_card_geometry() {
        use crate::svg::MAX_DIMENSION;

        let s = RenderService::new(RenderConfig {
            workers: 2,
            timeout: Duration::from_secs(120),
            cache_capacity: 16,
            default_scale: 2.0,
            queue_capacity: 8,
        });
        let card = Card::new("几何自检")
            .row("甲", "1")
            .section("段")
            .row("乙", "2")
            .width(1000);
        assert_eq!(card.height(), 340, "156 + 3*48 + 40");
        assert_eq!(card.width, CARD_DEFAULT_WIDTH);

        let img = s.render_card(&card).await.unwrap();
        // 默认倍率 2.0：像素尺寸是用户坐标的两倍。
        assert_eq!(
            (img.width, img.height),
            (card.width * 2, card.height() * 2),
            "渲染尺寸必须与 Card 算出来的几何一致"
        );

        let longform = Card::new("每日60秒读懂世界")
            .subtitle("星期二")
            .stamp("2026-11-17")
            .paragraph("字".repeat(33 * 30))
            .note("【微语】有人记得你的喜好");
        assert_eq!(longform.template(), "lines.svg");
        assert!(longform.height() * 2 > MAX_DIMENSION, "这张卡本来就该放不下 2.0");

        let scale = longform.fit_scale(2.0);
        assert_eq!(scale, 1.5);

        let img = s.render_card(&longform).await.unwrap();
        assert_eq!(
            (img.width, img.height),
            (
                (longform.width as f32 * scale).round() as u32,
                (longform.height() as f32 * scale).round() as u32
            ),
            "像素尺寸必须正好是几何 × 降下来的倍率"
        );
        assert!(img.width <= MAX_DIMENSION && img.height <= MAX_DIMENSION);
    }

    #[tokio::test]
    async fn missing_template_surfaces_error() {
        let s = svc();
        let err = s.render_template("nope.svg", json!({})).await.unwrap_err();
        assert!(matches!(err, RenderError::Template(_)));
    }

    #[tokio::test]
    async fn cache_key_is_stable_and_sensitive() {
        let src = |v: i32| RenderSource::Template { name: "card.svg".into(), data: json!({"x": v}) };
        let a = cache_key(&src(1), 2.0);
        let b = cache_key(&src(1), 2.0);
        let c = cache_key(&src(2), 2.0);
        let d = cache_key(&src(1), 1.0);
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_ne!(a, d);
    }
}
