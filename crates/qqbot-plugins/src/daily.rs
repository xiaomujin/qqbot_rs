//! 日报（早报）插件。
//!
//! 上游返回的是一张包含当日全部新闻的**长图**，本插件把它下载后转成
//! `file_info` 再发送 —— 官方 API 不接受远程 URL 直发，也不能发本地路径。
//!
//! 缓存是刻意的：早报一天只更新一次，而用户可能在短时间内反复触发，
//! 每一次触发都会消耗一次上游配额（上游同时有 QPS 与**日请求量**限制）。
//!
//! 上游的 429 有两个来源，都得处理，而且它的 429 是**业务码**
//! （HTTP 仍是 200），只有读 body 才看得见：
//!
//! 1. **不带 `Accept-Encoding` 的请求一律 429**。这是 2026-11「日报一直提示
//!    请求次数过多」的真凶：同一个 token、同一个 IP，只要请求头里声明接受压缩
//!    就稳定 200。修复在共享客户端上（见 `http::build_client` 的文档），
//!    本文件不需要为此做任何事 —— 但要知道，否则会误以为是频率问题。
//! 2. **真实的频率限制**：连打两次必 429，隔 1 秒就恢复。见 `RATE_LIMIT_BACKOFF`。
//!
//! 两道保险都撞穿了也还有两层退路：
//!
//! 1. **本地画一张长图**。接口的 JSON 本来就带着当天的全部新闻（`data.news`）
//!    与微语，只是图片在另一台主机上 —— 图下不下来都不影响这些文字。
//!    2026-11-19 实测图床换成了 `zboss.ossdx.authbox.cn`，从本机连它直接被
//!    RST（HTTP 与 TLS 都一样，走代理也一样），于是「接口成功、图失败」成了
//!    常态。这种时候用 [`build_card`] 画一张同样版式的长文卡（`lines.svg`），
//!    比发一句报错或者一张旧图都对。
//!
//!    ⚠️ 这里**不再退文字版**（Markdown `msg_type=2`）。曾经就是那么做的：
//!    图床一挂，群里收到的是几十行纯文本，和上游那张排版考究的海报差得远；
//!    而渲染链路本来就在进程里（`resvg`，release 下几十毫秒），没有理由
//!    让「图挂了」退化成「没有版式」。
//! 2. **退回上一次成功的图**，但有时限（[`STALE_IMAGE_MAX_AGE`]）。原来这里没有
//!    上限，于是图床一连不上，群里每天收到的都是同一张：2026-11-19 那次发的
//!    是 11-17（周二）那张，46 小时前的缓存，用户只能看出「日期不对」。
//!    注意这一层**只作用于上游长图**：本地卡片是按「今天的内容」画的，
//!    拿它去顶昨天，等于把那种事故换个来源再演一遍。

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use qqbot_core::{Ctx, Handled, Handler};
use qqbot_render::Card;
use serde::Deserialize;
use tokio::sync::Mutex;

/// 上游用来表达「限流」的业务码。注意它是响应体里的 `code`，不是 HTTP 状态码。
const RATE_LIMITED_CODE: i64 = 429;

/// 撞上限流后的重试间隔。
///
/// 2026-11 实测：同一个 token 连打两次，第二次必 429，隔 1 秒就恢复；
/// 所以等 1 秒基本必中，3 秒是给「别人也在用同一个 token」留的余量。
/// 总等待 4 秒，远小于群聊被动窗口（5 分钟），用户感知不到。
const RATE_LIMIT_BACKOFF: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(3)];

/// 退回旧图的最长时限。
///
/// 早报一天只更新一次，所以「几小时前抓到的那张」多半就是今天的；但跨过一天
/// 就是**错的日期**了。2026-11-19 那次发出去的是 11-17（周二）的图，缓存
/// 已经 46 小时 —— 群里只看到「怎么是周二的」，日志里其实是「图床连不上，
/// 退回上次成功的图」。超过这个时限宁可直接报错：发一张没人知道是哪天的图，
/// 比明说「拿不到」更糟。
const STALE_IMAGE_MAX_AGE: Duration = Duration::from_secs(12 * 3600);

/// 上游没给 `head_title` 时用的标题。
///
/// 这句是上游海报上固定印着的抬头（2026-11 实测的每一期都是它），
/// 所以当成默认值比自创一句更接近用户预期。头部**不画**上游那句格言
/// （「会休息的人，才更会工作。」）：JSON 里没有它，假造一句等于冒充上游内容。
const DEFAULT_TITLE: &str = "每日60秒读懂世界";

/// 日报插件配置。`token` 为空时该插件**不会被注册**。
#[derive(Debug, Clone)]
pub struct DailyConfig {
    /// 接口地址（不含 token）。
    pub api_url: String,
    /// 接口令牌。
    pub token: String,
    /// 结果缓存时长。
    pub cache: Duration,
}

/// 上游响应。只声明需要的字段 —— 上游随时可能加字段，
/// 用 `deny_unknown_fields` 会让一次无害的上游升级变成机器人故障。
#[derive(Debug, Deserialize)]
struct DailyResponse {
    #[serde(default)]
    code: Option<i64>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    data: Option<DailyData>,
}

#[derive(Debug, Deserialize)]
struct DailyData {
    /// 早报日期，如 `2026-11-19`。卡片拿它算星期与日期戳。
    #[serde(default)]
    date: Option<String>,
    /// 整张早报长图。
    #[serde(default)]
    image: Option<String>,
    /// 头图，作为 `image` 缺失时的退路。
    #[serde(default)]
    head_image: Option<String>,
    /// 海报上的抬头文案（「每日60秒读懂世界」之类），卡片标题用它。
    #[serde(default)]
    head_title: Option<String>,
    /// 当天的新闻条目，上游已经编好了「1、」这样的序号。
    #[serde(default)]
    news: Vec<String>,
    /// 微语。
    #[serde(default)]
    weiyu: Option<String>,
}

/// 上游这次给的「一份早报」。
///
/// 图与文字一起收着：图床挂掉时（见模块文档）这份 JSON 里的 `news` 就是当天
/// 早报的全文，只因为下载失败就把整条命令变成一句报错是最差的选择。
#[derive(Debug, Default, Clone)]
pub struct DailyReport {
    /// 早报日期，上游偶尔缺。
    pub date: Option<String>,
    /// 长图地址（`image`，退回 `head_image`）。
    pub image_url: Option<String>,
    /// 海报抬头文案，卡片标题优先用它。
    pub head_title: Option<String>,
    /// 新闻条目，自带序号。
    pub news: Vec<String>,
    /// 微语。
    pub weiyu: Option<String>,
}

/// 接口调用失败的原因。
///
/// `message` 就是给用户看的那句话（与 `http::FetchError` 同一个契约）；
/// `rate_limited` 决定上层要不要退避重试 —— 只有限流值得等，
/// token 无效 / 没有图片地址这类错误重试多少次都一样。
#[derive(Debug)]
pub struct ApiFailure {
    /// 给用户看的那句话。
    pub message: String,
    /// 是不是上游限流 —— 决定上层要不要退避重试。
    pub rate_limited: bool,
}

/// 缓存下来的那份内容。
///
/// 两种形态都缓存：上游长图（字节）与本地画出来的卡片（还没渲染成 PNG）。
/// 卡片不进缓存的话，图床挂掉期间每次「日报」都要重新调接口 + 重新排版，
/// 而上游是有日请求量限制的。
enum Cached {
    /// 上游长图。
    Image { bytes: Arc<Vec<u8>>, file_name: String, at: Instant },
    /// 本地长文卡（渲染与上传都在发送时才做，且各自有缓存）。
    Card { card: Arc<Card>, at: Instant },
}

impl Cached {
    fn at(&self) -> Instant {
        match self {
            Cached::Image { at, .. } | Cached::Card { at, .. } => *at,
        }
    }

    /// 距离抓到这份内容的时长。
    fn age(&self) -> Duration {
        self.at().elapsed()
    }

    /// 取上游长图；缓存里是卡片时返回 `None`。
    fn image(&self) -> Option<(Arc<Vec<u8>>, String)> {
        match self {
            Cached::Image { bytes, file_name, .. } => {
                Some((Arc::clone(bytes), file_name.clone()))
            }
            Cached::Card { .. } => None,
        }
    }

    /// 命中的缓存直接转成这次要发的「内容」。
    fn to_content(&self) -> Content {
        match self {
            Cached::Image { bytes, file_name, .. } => {
                Content::Image(Arc::clone(bytes), file_name.clone())
            }
            Cached::Card { card, .. } => Content::Card(Arc::clone(card)),
        }
    }
}

/// 这次要发出去的东西。
#[derive(Debug)]
enum Content {
    /// 今天的早报长图（上游给的那张）。
    Image(Arc<Vec<u8>>, String),
    /// 图拿不到时本地画的长文卡。
    Card(Arc<Card>),
}

/// 一次拉取的结果：图，或者退回的卡片。
#[derive(Debug)]
enum Fetched {
    Image { bytes: Vec<u8>, file_name: String },
    Card(Card),
}

/// 日报插件。
pub struct DailyPlugin {
    config: DailyConfig,
    http: reqwest::Client,
    /// 限流重试的等待序列，生产固定为 [`RATE_LIMIT_BACKOFF`]。
    /// 做成字段只为让测试用 0 秒跑完重试路径，不必真的睡 4 秒。
    retry_delays: Vec<Duration>,
    /// 退回旧图的最长时限，生产固定为 [`STALE_IMAGE_MAX_AGE`]。
    /// 同样是字段，只为让测试不必等到真的过期。
    stale_max_age: Duration,
    /// 只缓存一份结果。用 `Mutex` 而不是无锁结构：并发触发时只让一个请求
    /// 打到上游，其余在锁上等待后直接命中缓存。
    cache: Mutex<Option<Cached>>,
}

impl DailyPlugin {
    pub fn new(config: DailyConfig, http: reqwest::Client) -> Self {
        Self {
            config,
            http,
            retry_delays: RATE_LIMIT_BACKOFF.to_vec(),
            stale_max_age: STALE_IMAGE_MAX_AGE,
            cache: Mutex::new(None),
        }
    }

    /// 测试用：换掉限流退避序列（`&[]` 表示不重试）。
    #[cfg(test)]
    fn with_retry_delays(mut self, delays: &[Duration]) -> Self {
        self.retry_delays = delays.to_vec();
        self
    }

    /// 测试用：换掉退回旧图的时限（`Duration::ZERO` 表示不许退回）。
    #[cfg(test)]
    fn with_stale_max_age(mut self, age: Duration) -> Self {
        self.stale_max_age = age;
        self
    }

    /// 取这次要发的内容：命中缓存直接用，否则去拉；拉不到再按规则退回。
    ///
    /// 三条退路的顺序是刻意的 —— **本地卡片优先于旧图**：卡片是当天的真内容，
    /// 旧图是过期内容，而两者都能在这一次请求里拿到时没有理由选旧的。
    /// 旧图只在「连 JSON 都没拿到」这种情形下才有机会出场，并且受
    /// [`STALE_IMAGE_MAX_AGE`] 限制；进程起来后一次都没成功过则如实报错。
    async fn content(&self) -> Result<Content, String> {
        let mut guard = self.cache.lock().await;
        if let Some(hit) = guard.as_ref()
            && hit.age() < self.config.cache
        {
            return Ok(hit.to_content());
        }

        match self.fetch().await {
            Ok(Fetched::Image { bytes, file_name }) => {
                let bytes = Arc::new(bytes);
                *guard = Some(Cached::Image {
                    bytes: Arc::clone(&bytes),
                    file_name: file_name.clone(),
                    at: Instant::now(),
                });
                Ok(Content::Image(bytes, file_name))
            }
            Ok(Fetched::Card(card)) => {
                let card = Arc::new(card);
                *guard = Some(Cached::Card { card: Arc::clone(&card), at: Instant::now() });
                Ok(Content::Card(card))
            }
            Err(reason) => match guard.as_ref() {
                Some(stale) if stale.age() < self.stale_max_age => match stale.image() {
                    Some((bytes, file_name)) => {
                        tracing::warn!(
                            error = %reason,
                            age_secs = stale.age().as_secs(),
                            "日报拉取失败，退回上次成功的图"
                        );
                        Ok(Content::Image(bytes, file_name))
                    }
                    // 缓存里是卡片：卡片是按当天内容画的，退回它就可能「顶」一张
                    // 日期不对的图（2026-11-19 那次事故的形态）。宁可报错。
                    None => {
                        tracing::warn!(
                            error = %reason,
                            age_secs = stale.age().as_secs(),
                            "日报拉取失败，缓存里只有卡片，不拿它当旧图退回"
                        );
                        Err(reason)
                    }
                },
                Some(stale) => {
                    tracing::warn!(
                        error = %reason,
                        age_secs = stale.age().as_secs(),
                        max_secs = self.stale_max_age.as_secs(),
                        "日报拉取失败，缓存已超过可用时限，不再退回"
                    );
                    Err(reason)
                }
                None => Err(reason),
            },
        }
    }

    /// 拉取一份早报：优先图，图拿不到就本地画卡片。
    ///
    /// 接口这一步在限流时重试（见 [`RATE_LIMIT_BACKOFF`]）。重试期间仍然持有
    /// 缓存锁：这个窗口只有 1 秒级，并发触发的几条「日报」若各打一次上游，
    /// 只会把窗口撞得更满 —— 让它们排队，第二个开始就命中缓存。
    async fn fetch(&self) -> Result<Fetched, String> {
        let report = self.fetch_report().await?;

        // 有图就先下。下载失败**不是**致命错误：同一个 JSON 里就带着当天的
        // 全部新闻，图床连不上时那些文字照样能排版成一张卡片。
        let mut image_error = None;
        if let Some(image_url) = report.image_url.as_deref() {
            let file_name = file_name_from_url(image_url);
            // 图片与接口不是同一台主机、也不带 token，限流与它无关；
            // 早报是长图，用默认的图片上限兜底。
            match crate::http::fetch_bytes(
                &self.http,
                image_url,
                crate::http::DEFAULT_IMAGE_MAX_BYTES,
            )
            .await
            {
                Ok(bytes) => return Ok(Fetched::Image { bytes, file_name }),
                Err(err) => {
                    tracing::warn!(error = %err, url = image_url, "日报图片下载失败，改发本地卡片");
                    image_error = Some(err.to_string());
                }
            }
        }

        // 连文字都没有（上游只给了个图就没了 / 上游改了字段）时才是真失败：
        // 把最具体的那句话交出去，而不是一句笼统的「获取失败」。
        if report.news.is_empty() && report.weiyu.is_none() {
            return Err(image_error.unwrap_or_else(|| "响应里没有图片地址".to_string()));
        }
        Ok(Fetched::Card(build_card(&report)))
    }

    /// 取一份早报数据，限流时按 [`RATE_LIMIT_BACKOFF`] 退避重试。
    async fn fetch_report(&self) -> Result<DailyReport, String> {
        let url = with_token(&self.config.api_url, &self.config.token);
        let mut attempt = 0;
        loop {
            match self.request_report(&url).await {
                Ok(report) => return Ok(report),
                Err(failure) => {
                    let Some(delay) = retry_delay(&self.retry_delays, attempt, failure.rate_limited)
                    else {
                        return Err(failure.message);
                    };
                    tracing::info!(
                        attempt = attempt + 1,
                        delay_ms = delay.as_millis() as u64,
                        error = %failure.message,
                        "日报接口限流，退避后重试"
                    );
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                }
            }
        }
    }

    /// 一次接口调用。失败原因里带「是否限流」，供上层决定重试。
    async fn request_report(&self, url: &str) -> Result<DailyReport, ApiFailure> {
        let body = crate::http::fetch_text(&self.http, url).await.map_err(|err| {
            // 上游偶尔也用 HTTP 429 表达同一件事，一并归到「可重试」。
            let rate_limited = matches!(err, crate::http::FetchError::Status(429));
            ApiFailure { message: err.to_string(), rate_limited }
        })?;
        parse_report(&body)
    }
}

/// 第 `attempt` 次失败后应当等多久再试；`None` 表示不再重试。
///
/// 抽成纯函数是为了让「只有限流才重试」「重试次数有上界」这两条能脱离网络单测。
fn retry_delay(delays: &[Duration], attempt: usize, rate_limited: bool) -> Option<Duration> {
    if !rate_limited {
        return None;
    }
    delays.get(attempt).copied()
}

#[async_trait]
impl Handler for DailyPlugin {
    async fn handle(&self, ctx: &Ctx) -> Handled {
        match self.content().await {
            Ok(Content::Image(bytes, file_name)) => {
                if let Err(err) = ctx.reply.image_named(&file_name, &bytes).await {
                    tracing::warn!(error = %err, hint = err.hint().unwrap_or("-"), "日报发送失败");
                }
            }
            // 图下不下来都照发早报：走卡片（渲染成 PNG 再上传），版式见 `build_card`。
            Ok(Content::Card(card)) => {
                if let Err(err) = ctx.reply.card(&card).await {
                    tracing::warn!(error = %err, hint = err.hint().unwrap_or("-"), "日报卡片发送失败");
                    // 卡片是最后一级兜底，不再退文字版；至少把原因说出来，
                    // 否则用户只看到「机器人没理我」。
                    let _ = ctx.reply.text(format!("日报获取失败：{err}")).await;
                }
            }
            Err(reason) => {
                tracing::warn!(error = %reason, "日报获取失败");
                // 失败也要回话：静默失败会让用户以为机器人没收到命令。
                if let Err(err) = ctx.reply.text(format!("日报获取失败：{reason}")).await {
                    tracing::warn!(error = %err, "日报错误提示发送失败");
                }
            }
        }
        Handled::Consumed
    }

    fn name(&self) -> &'static str {
        "日报"
    }
}

/// 把 token 拼到接口地址上。
///
/// 地址里已经有 `?` 时用 `&` —— 写死 `?token=` 会让形如
/// `...?format=json` 的地址拼出两个 `?`，服务端直接当成参数名的一部分。
pub fn with_token(api_url: &str, token: &str) -> String {
    let sep = if api_url.contains('?') { '&' } else { '?' };
    format!("{api_url}{sep}token={token}")
}

/// 解析上游响应，取出这次能用的东西（图地址 + 抬头 + 新闻 + 微语）。
///
/// 与 [`pick_image_url`] 的差别是**没有图也不算失败**：图床连不上时
/// `data.news` 照样是当天的早报全文，把它一起丢掉就等于把整条命令变成报错。
pub fn parse_report(body: &str) -> Result<DailyReport, ApiFailure> {
    let not_retryable = |message: String| ApiFailure { message, rate_limited: false };

    let parsed: DailyResponse = serde_json::from_str(body)
        .map_err(|err| not_retryable(format!("响应解析失败：{err}")))?;

    // 上游失败时 HTTP 仍是 200，必须看 body 里的 code —— 与官方 API 同一个坑。
    if let Some(code) = parsed.code
        && code != 200
    {
        let msg = parsed.message.unwrap_or_else(|| "未知错误".to_string());
        // 429 是限流，值得等一秒再试；其余业务码重试没有意义。
        return Err(ApiFailure {
            message: format!("接口返回 code={code}：{msg}"),
            rate_limited: code == RATE_LIMITED_CODE,
        });
    }

    let data = parsed.data.ok_or_else(|| not_retryable("响应缺少 data 字段".to_string()))?;
    // 优先 `data.image`（整张早报长图），退回 `data.head_image`（头图）。
    let image_url = data
        .image
        .or(data.head_image)
        .map(|url| url.trim().to_string())
        .filter(|url| !url.is_empty());
    let trimmed = |value: Option<String>| {
        value.map(|text| text.trim().to_string()).filter(|text| !text.is_empty())
    };
    Ok(DailyReport {
        date: trimmed(data.date),
        image_url,
        head_title: trimmed(data.head_title),
        news: data
            .news
            .into_iter()
            .map(|item| item.trim().to_string())
            // 空串不算「有内容」：上游偶尔给一条空的占位，留着会让
            // `fetch` 以为还有文字可用，最后发出一行光秃秃的标题。
            .filter(|item| !item.is_empty())
            .collect(),
        weiyu: trimmed(data.weiyu),
    })
}

/// 从响应体里挑出早报图片地址。
///
/// 优先 `data.image`（整张早报长图），退回 `data.head_image`（头图）。
pub fn pick_image_url(body: &str) -> Result<String, ApiFailure> {
    let report = parse_report(body)?;
    report
        .image_url
        .ok_or_else(|| ApiFailure { message: "响应里没有图片地址".to_string(), rate_limited: false })
}

/// 把一份早报排成长文卡（图拿不到时发的就是它）。
///
/// 版式对应 `templates/lines.svg`：
/// 橙色横幅放星期 → 标题行放抬头 + 日期戳 → 条目逐条成段（自动折行）
/// → 灰底框放微语。几何（折行、高度、倍率）全由 `Card` 负责，
/// 这里只决定「哪段文字放哪个位置」。
///
/// 条目**保留上游自带的「1、」序号**，不改成模板生成的 `1.`：序号是上游文案
/// 的一部分，改掉就与群里其它渠道转发的早报对不上了。
pub fn build_card(report: &DailyReport) -> Card {
    let mut card = Card::new(report.head_title.clone().unwrap_or_else(|| DEFAULT_TITLE.to_string()));

    if let Some(weekday) = report.date.as_deref().and_then(weekday_of) {
        card = card.subtitle(weekday_full(weekday));
    }
    if let Some(date) = report.date.as_deref() {
        card = card.stamp(format_date(date));
    }
    for item in &report.news {
        if item.is_empty() {
            continue;
        }
        card = card.paragraph(item.as_str());
    }
    if let Some(weiyu) = report.weiyu.as_deref() {
        // 前缀 `【微语】` 照留：群里转发的早报都带它，去掉反而不像同一份东西。
        card = card.note(weiyu.trim());
    }
    card
}

/// `2026-11-17` → `2026年11月17日`。
///
/// 卡片上那行日期是给人看的，与上游海报同一个写法；格式不符合预期时原样返回
/// （为了一行日期把整条早报变成报错不值得）。
fn format_date(date: &str) -> String {
    let mut parts = date.split('-');
    let (Some(year), Some(month), Some(day), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return date.to_string();
    };
    if year.len() != 4
        || month.parse::<u32>().is_err()
        || day.parse::<u32>().is_err()
        || month.len() != 2
        || day.len() != 2
    {
        return date.to_string();
    }
    format!("{year}年{month}月{day}日")
}

/// 横幅上要写「星期二」而不是「周二」。
///
/// `timewin::weekday_label` 给的是简写（词云标题那类地方只要简写），
/// 这里只做一次展示层转换：上游海报写的是「星期二」，群里看着才对得上。
fn weekday_full(short: &str) -> String {
    short.replacen('周', "星期", 1)
}

/// 从 `YYYY-MM-DD` 取中文星期名。
///
/// 上游**不给星期**（`data` 只有 date / news / weiyu / head_title / image /
/// head_image / audio），所以按日期算。日期不是这个格式、或者月份/日越界时返回
/// `None` —— 宁可横幅空着，也不要为了一条上游脏数据把整条早报变成报错。
fn weekday_of(date: &str) -> Option<&'static str> {
    let mut parts = date.split('-');
    let year: i64 = parts.next()?.parse().ok()?;
    let month: u32 = parts.next()?.parse().ok()?;
    let day: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    Some(crate::timewin::weekday_label(crate::timewin::days_from_civil(year, month, day)))
}

/// 从 URL 推断文件名。
///
/// 平台按文件名判定图片格式，猜错会让图片发不出去，所以只认已知扩展名，
/// 其余一律退回 PNG。
pub fn file_name_from_url(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or_default();
    let ext = path.rsplit('.').next().unwrap_or_default().to_ascii_lowercase();
    match ext.as_str() {
        "jpg" | "jpeg" => "daily.jpg".to_string(),
        "webp" => "daily.webp".to_string(),
        "gif" => "daily.gif".to_string(),
        _ => "daily.png".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use qqbot_render::CardRow;

    /// 真实响应的裁剪版（2026-09-29 实测）。
    const FIXTURE: &str = r#"{"request_id":"963459927030038529","success":true,"message":"success","code":200,"data":{"date":"2026-09-29","news":["1、xxx"],"weiyu":"【微语】xxx","image":"https:\/\/file.alapi.cn\/60s\/202609281790613210.png","audio":"https:\/\/file.alapi.cn\/60s\/audio\/x.mp3","head_image":"https:\/\/file.alapi.cn\/60s\/202609281790613210_head.png"},"time":1790666746,"usage":0}"#;

    #[test]
    fn appends_token_with_correct_separator() {
        assert_eq!(with_token("https://a/b", "T"), "https://a/b?token=T");
        assert_eq!(with_token("https://a/b?format=json", "T"), "https://a/b?format=json&token=T");
    }

    #[test]
    fn picks_image_from_real_response() {
        let url = pick_image_url(FIXTURE).unwrap();
        assert_eq!(url, "https://file.alapi.cn/60s/202609281790613210.png");
    }

    #[test]
    fn falls_back_to_head_image() {
        let body = r#"{"code":200,"data":{"head_image":"https://x/h.png"}}"#;
        assert_eq!(pick_image_url(body).unwrap(), "https://x/h.png");
    }

    #[test]
    fn reports_upstream_business_error() {
        // HTTP 200 但业务失败：必须报错，不能当成成功。
        let body = r#"{"code":400,"message":"token 无效","data":null}"#;
        let err = pick_image_url(body).unwrap_err();
        assert!(err.message.contains("code=400"), "{}", err.message);
        assert!(err.message.contains("token 无效"), "{}", err.message);
    }

    /// 429 是唯一值得重试的业务码 —— 上游的限流窗口只有 1 秒级。
    #[test]
    fn only_rate_limiting_is_retryable() {
        let limited = pick_image_url(r#"{"code":429,"message":"请求次数过多，请稍后再试"}"#)
            .unwrap_err();
        assert!(limited.rate_limited, "{limited:?}");
        // 文案是契约：用户看到的那句话不能因为内部重组而改变。
        assert_eq!(limited.message, "接口返回 code=429：请求次数过多，请稍后再试");

        for body in [
            r#"{"code":400,"message":"token 无效"}"#,
            r#"{"code":500,"message":"服务异常"}"#,
            r#"{"code":200,"data":{}}"#,
            r#"{"code":200}"#,
            "not json",
        ] {
            let err = pick_image_url(body).unwrap_err();
            assert!(!err.rate_limited, "只有 429 可以重试：{body} → {err:?}");
        }
    }

    /// 重试次数有上界：退避序列用尽就必须把错误交出去，不能无限重试。
    #[test]
    fn retry_budget_is_bounded() {
        let delays = RATE_LIMIT_BACKOFF;
        for attempt in 0..delays.len() {
            assert_eq!(
                retry_delay(&delays, attempt, true),
                Some(delays[attempt]),
                "第 {attempt} 次失败应当按序列退避"
            );
        }
        assert_eq!(retry_delay(&delays, delays.len(), true), None, "用尽后不再重试");
        // 非限流错误一次都不重试。
        for attempt in 0..delays.len() {
            assert_eq!(retry_delay(&delays, attempt, false), None);
        }
    }

    #[test]
    fn rejects_missing_image() {
        assert!(pick_image_url(r#"{"code":200,"data":{"date":"x"}}"#).is_err());
        assert!(pick_image_url(r#"{"code":200}"#).is_err());
        assert!(pick_image_url("not json").is_err());
    }

    /// 没有图**不算**解析失败：早报剩下那些文字照样能排版。
    #[test]
    fn a_report_without_an_image_is_still_usable() {
        let report = parse_report(FIXTURE).unwrap();
        assert_eq!(report.date.as_deref(), Some("2026-09-29"));
        assert_eq!(report.image_url.as_deref(), Some("https://file.alapi.cn/60s/202609281790613210.png"));
        assert_eq!(report.news, vec!["1、xxx".to_string()]);
        assert_eq!(report.weiyu.as_deref(), Some("【微语】xxx"));
        // 这份 fixture 没有 head_title：卡片标题应当退回默认文案（见 `build_card`）。
        assert!(report.head_title.is_none());
    }

    /// 上游给了 `head_title` 就照用 —— 它是海报上的抬头，比我们自创的更像那回事。
    #[test]
    fn parses_the_headline_title() {
        let report =
            parse_report(r#"{"code":200,"data":{"head_title":"每日60秒读懂世界","news":["1、a"]}}"#)
                .unwrap();
        assert_eq!(report.head_title.as_deref(), Some("每日60秒读懂世界"));
        assert_eq!(build_card(&report).title, "每日60秒读懂世界");

        // 只有空白等同于没有。
        let blank =
            parse_report(r#"{"code":200,"data":{"head_title":"   ","news":["1、a"]}}"#).unwrap();
        assert!(blank.head_title.is_none());
        assert_eq!(build_card(&blank).title, DEFAULT_TITLE);
    }

    /// 卡片版式：星期进横幅 → 日期进标题行 → 条目逐条成段 → 微语进灰底框。
    #[test]
    fn card_carries_weekday_date_items_and_weiyu() {
        let report = parse_report(
            r#"{"code":200,"data":{"date":"2026-11-17","news":["1、甲","2、乙"],"weiyu":"【微语】丙"}}"#,
        )
        .unwrap();
        let card = build_card(&report);

        assert_eq!(card.template(), "lines.svg", "长文卡必须走 lines.svg");
        assert_eq!(card.title, DEFAULT_TITLE);
        // 2026-11-17 是周二，上游不给星期，那个是算出来的。
        assert_eq!(card.subtitle.as_deref(), Some("星期二"));
        assert_eq!(card.stamp.as_deref(), Some("2026年11月17日"));

        let paragraphs: Vec<String> = card
            .rows
            .iter()
            .filter_map(|row| match row {
                CardRow::Paragraph { text } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(paragraphs, vec!["1、甲".to_string(), "2、乙".to_string()]);
        // 序号原样保留（上游文案的一部分），不被模板改写成 `1.`。
        assert!(paragraphs[0].starts_with("1、"), "{paragraphs:?}");
        assert_eq!(card.rows.last(), Some(&CardRow::Note { text: "【微语】丙".to_string() }));
    }

    /// 缺什么就少画什么：没有日期就不出横幅与日期戳，没有微语就不出灰底框。
    #[test]
    fn card_omits_what_the_upstream_did_not_send() {
        let report = parse_report(r#"{"code":200,"data":{"news":["1、a","2、b"]}}"#).unwrap();
        let card = build_card(&report);
        assert!(card.subtitle.is_none(), "没有日期就没有星期横幅");
        assert!(card.stamp.is_none(), "没有日期就没有日期戳");
        assert_eq!(card.title, DEFAULT_TITLE);
        assert_eq!(card.rows.len(), 2, "只有两段正文：{:?}", card.rows);
        assert!(!card.rows.iter().any(|row| matches!(row, CardRow::Note { .. })));

        // 空白条目不算内容：否则会渲染出几行空气，把卡片撑高。
        let blank = parse_report(r#"{"code":200,"data":{"news":["","  "]}}"#).unwrap();
        assert!(blank.news.is_empty(), "{:?}", blank.news);
        assert!(build_card(&blank).rows.is_empty());
    }

    /// 日期戳：能解析就写成年月日，解析不了就原样（不报错、不瞎猜）。
    #[test]
    fn date_stamp_is_human_readable_but_never_invented() {
        assert_eq!(format_date("2026-11-17"), "2026年11月17日");
        assert_eq!(format_date("2026-01-05"), "2026年01月05日");
        for odd in ["2026-11", "2026/11/17", "x", "", "2026-11-17T00:00:00"] {
            assert_eq!(format_date(odd), odd, "不该改写 {odd}");
        }
    }

    /// 上游日期不合预期时只写日期，不写错星期、也不报错。
    #[test]
    fn a_bad_date_does_not_break_the_heading() {
        for date in ["2026-13-01", "2026-11-32", "x", "2026-11", "2026-11-19-1", ""] {
            assert_eq!(weekday_of(date), None, "{date} 不该算出星期");
        }
        assert_eq!(weekday_of("2026-11-19"), Some("周四"));
        assert_eq!(weekday_of("2026-10-04"), Some("周日"));
    }

    #[test]
    fn infers_file_name_from_extension() {
        assert_eq!(file_name_from_url("https://x/a.png"), "daily.png");
        assert_eq!(file_name_from_url("https://x/a.JPG"), "daily.jpg");
        assert_eq!(file_name_from_url("https://x/a.webp?sign=1"), "daily.webp");
        assert_eq!(file_name_from_url("https://x/a.gif#f"), "daily.gif");
        // 没有扩展名 / 只有主机名里的点 → 退回 PNG
        assert_eq!(file_name_from_url("https://x.y/z"), "daily.png");
        assert_eq!(file_name_from_url(""), "daily.png");
    }

    /// 起一个回环服务器：每个连接回一条响应体，回完立刻断开。
    ///
    /// 刻意带 `Connection: close` —— 这里每次都是「用完即断」，
    /// 留着 keep-alive 会让第二个请求落到已经关闭的 socket 上。
    async fn scripted_server(
        build: impl FnOnce(&str) -> Vec<String> + Send + 'static,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("绑定回环端口");
        let addr = listener.local_addr().expect("取本地地址");
        let base = format!("http://{addr}");
        let replies = build(&base);
        let handle = tokio::spawn(async move {
            for reply in replies {
                let (mut socket, _) = listener.accept().await.expect("接受连接");
                let mut head = Vec::new();
                let mut buf = [0u8; 1024];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match tokio::time::timeout(Duration::from_secs(5), socket.read(&mut buf)).await {
                        Ok(Ok(0)) | Err(_) => break,
                        Ok(Ok(n)) => head.extend_from_slice(&buf[..n]),
                        Ok(Err(err)) => panic!("读请求失败：{err}"),
                    }
                }
                let raw = format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{reply}",
                    reply.len()
                );
                socket.write_all(raw.as_bytes()).await.expect("写响应");
                socket.flush().await.expect("刷响应");
            }
        });
        (base, handle)
    }

    /// 退避路径的端到端覆盖：第一次 429、第二次 200、第三次取图 —— 应当成功。
    ///
    /// 退避序列传 0 秒：真睡 1 秒的重试没人愿意在测试里等，
    /// 而这里要盯的是「重试真的发生了」而不是「等得准不准」。
    #[tokio::test]
    async fn retries_after_rate_limiting() {
        let (base, handle) = scripted_server(|base| {
            vec![
                // 上游用业务码表达限流，HTTP 仍是 200 —— 这正是线上的那个 429。
                r#"{"code":429,"message":"请求次数过多，请稍后再试"}"#.to_string(),
                format!(r#"{{"code":200,"data":{{"image":"{base}/daily.png"}}}}"#),
                "FAKE-DAILY-LONG-IMAGE".to_string(),
            ]
        })
        .await;

        let plugin = DailyPlugin::new(
            DailyConfig {
                api_url: format!("{base}/api/zaobao"),
                token: "test-token".to_string(),
                cache: Duration::from_secs(60),
            },
            crate::http::build_client().expect("构建 HTTP 客户端"),
        )
        .with_retry_delays(&[Duration::ZERO]);

        let fetched = plugin.fetch().await.expect("限流之后应当重试成功");
        match fetched {
            Fetched::Image { bytes, file_name } => {
                assert_eq!(bytes, b"FAKE-DAILY-LONG-IMAGE");
                assert_eq!(file_name, "daily.png");
            }
            Fetched::Card(card) => panic!("应当拿到图：{}", card.title),
        }
        handle.await.expect("mock 服务器任务不应 panic");
    }

    /// 重试用尽后退回上一次成功的图 —— 用户不该因为一条限流就拿不到早报。
    ///
    /// `cache` 传 0 秒：每次调用都会判定过期、必须去刷新，
    /// 这样才能把「刷新失败 → 退回旧图」这段单独逼出来。
    #[tokio::test]
    async fn serves_the_stale_image_when_refreshing_fails() {
        let limited = r#"{"code":429,"message":"请求次数过多，请稍后再试"}"#.to_string();
        let (base, handle) = scripted_server(move |base| {
            vec![
                // 第一次：正常拿到图。
                format!(r#"{{"code":200,"data":{{"image":"{base}/a.png"}}}}"#),
                "FIRST-IMAGE".to_string(),
                // 第二次：接口限流，重试一次仍是限流。
                limited.clone(),
                limited.clone(),
            ]
        })
        .await;

        let plugin = DailyPlugin::new(
            DailyConfig {
                api_url: format!("{base}/api/zaobao"),
                token: "test-token".to_string(),
                cache: Duration::ZERO,
            },
            crate::http::build_client().expect("构建 HTTP 客户端"),
        )
        .with_retry_delays(&[Duration::ZERO]);

        let Content::Image(first, name) = plugin.content().await.expect("第一次应当成功") else {
            panic!("第一次应当是图");
        };
        assert_eq!(first.as_slice(), b"FIRST-IMAGE");
        assert_eq!(name, "daily.png");

        let Content::Image(stale, name) = plugin.content().await.expect("刷新失败也要把上次的图发出去")
        else {
            panic!("应当退回旧图");
        };
        assert_eq!(stale.as_slice(), b"FIRST-IMAGE");
        assert_eq!(name, "daily.png");
        handle.await.expect("mock 服务器任务不应 panic");
    }

    /// 旧图不能无限期兜底。
    ///
    /// 这里把时限压到 0：与上一条同样的脚本（先成功、后限流），差别只在
    /// [`STALE_IMAGE_MAX_AGE`]。线上那次发的就是 46 小时前那张 ——
    /// 超过时限宁可直接报错，也不要发一张没人知道是哪天的图。
    #[tokio::test]
    async fn refuses_the_stale_image_after_the_limit() {
        let limited = r#"{"code":429,"message":"请求次数过多，请稍后再试"}"#.to_string();
        let (base, handle) = scripted_server(move |base| {
            vec![
                format!(r#"{{"code":200,"data":{{"image":"{base}/a.png"}}}}"#),
                "FIRST-IMAGE".to_string(),
                limited.clone(),
                limited.clone(),
            ]
        })
        .await;

        let plugin = DailyPlugin::new(
            DailyConfig {
                api_url: format!("{base}/api/zaobao"),
                token: "test-token".to_string(),
                cache: Duration::ZERO,
            },
            crate::http::build_client().expect("构建 HTTP 客户端"),
        )
        .with_retry_delays(&[Duration::ZERO])
        .with_stale_max_age(Duration::ZERO);

        assert!(matches!(plugin.content().await, Ok(Content::Image(..))), "第一次应当成功");
        let err = plugin.content().await.expect_err("超过时限就不能再退回旧图");
        assert!(err.contains("code=429"), "应当把上游那句话交出去：{err}");
        handle.await.expect("mock 服务器任务不应 panic");
    }

    /// 图下不下来都不影响早报：图床连不上时**画一张卡片**（不再发文字版）。
    ///
    /// 图片地址指向 `127.0.0.1:1`（没人监听，连接立刻被拒），所以这条测试
    /// 只需要服务器回**一条**响应 —— 它盯的正是「图片失败不等于整条命令失败」。
    #[tokio::test]
    async fn renders_a_card_when_the_image_cannot_be_downloaded() {
        let (base, handle) = scripted_server(|_| {
            vec![
                r#"{"code":200,"data":{"date":"2026-11-19","head_title":"每日60秒读懂世界","news":["1、厦门人社局：网传谣言","2、湖南慈利县高龄津贴"],"weiyu":"【微语】别急","image":"http://127.0.0.1:1/poster.png"}}"#.to_string(),
            ]
        })
        .await;

        let plugin = DailyPlugin::new(
            DailyConfig {
                api_url: format!("{base}/api/zaobao"),
                token: "test-token".to_string(),
                cache: Duration::ZERO,
            },
            crate::http::build_client().expect("构建 HTTP 客户端"),
        );

        let Content::Card(card) = plugin.content().await.expect("图失败也要发卡片") else {
            panic!("应当退回卡片");
        };
        assert_eq!(card.template(), "lines.svg");
        assert_eq!(card.title, "每日60秒读懂世界");
        assert_eq!(card.subtitle.as_deref(), Some("星期四"));
        assert_eq!(card.stamp.as_deref(), Some("2026年11月19日"));
        assert!(card.rows.iter().any(|row| row.label().contains("厦门人社局")));
        assert!(card.rows.iter().any(|row| row.label() == "【微语】别急"));
        assert!(card.height() > 0);
        handle.await.expect("mock 服务器任务不应 panic");
    }

    /// 卡片也在缓存里：图床挂掉期间连点两次，只该打一次上游。
    ///
    /// 服务器只准备了**一条**响应 —— 真打了第二次就会连到已关闭的端口。
    #[tokio::test]
    async fn caches_the_card_between_triggers() {
        let (base, handle) = scripted_server(|_| {
            vec![
                r#"{"code":200,"data":{"date":"2026-11-19","news":["1、甲"],"weiyu":"【微语】乙","image":"http://127.0.0.1:1/poster.png"}}"#.to_string(),
            ]
        })
        .await;

        let plugin = DailyPlugin::new(
            DailyConfig {
                api_url: format!("{base}/api/zaobao"),
                token: "test-token".to_string(),
                cache: Duration::from_secs(60),
            },
            crate::http::build_client().expect("构建 HTTP 客户端"),
        );

        let Content::Card(first) = plugin.content().await.expect("第一次应当拿到卡片") else {
            panic!("应当是卡片");
        };
        let Content::Card(second) = plugin.content().await.expect("第二次应当命中缓存") else {
            panic!("应当是卡片");
        };
        assert_eq!(first, second, "两次的内容必须一模一样（同一天的早报）");
        handle.await.expect("mock 服务器任务不应 panic");
    }

    /// 缓存里只有卡片时，**不**拿它当「旧图」退回。
    ///
    /// 卡片是按当天内容画的：图床挂掉那天缓存下来的卡片，隔一天再发出去就是
    /// 「日期不对」的图 —— 2026-11-19 那次事故换了来源而已。
    #[tokio::test]
    async fn does_not_serve_a_stale_card_as_the_old_image() {
        let limited = r#"{"code":429,"message":"请求次数过多，请稍后再试"}"#.to_string();
        let (base, handle) = scripted_server(move |_| {
            vec![
                // 第一次：图床连不上（127.0.0.1:1），于是拿到卡片。
                r#"{"code":200,"data":{"date":"2026-11-19","news":["1、甲"],"image":"http://127.0.0.1:1/poster.png"}}"#.to_string(),
                // 第二次：刷新时限流。
                limited.clone(),
                limited.clone(),
            ]
        })
        .await;

        let plugin = DailyPlugin::new(
            DailyConfig {
                api_url: format!("{base}/api/zaobao"),
                token: "test-token".to_string(),
                cache: Duration::ZERO,
            },
            crate::http::build_client().expect("构建 HTTP 客户端"),
        )
        .with_retry_delays(&[Duration::ZERO]);

        assert!(matches!(plugin.content().await, Ok(Content::Card(..))), "第一次应当是卡片");
        let err = plugin.content().await.expect_err("卡片不能当旧图退回");
        assert!(err.contains("code=429"), "应当把上游那句话交出去：{err}");
        handle.await.expect("mock 服务器任务不应 panic");
    }

    /// 非限流错误不许重试：token 无效重试一万次也还是无效。
    ///
    /// 服务器只准备了**一条**响应 —— 真重试了就会连到已关闭的端口，
    /// 错误文案会变成「请求失败：…」而不是上游那句话。
    #[tokio::test]
    async fn does_not_retry_business_errors() {
        let (base, handle) =
            scripted_server(|_| vec![r#"{"code":400,"message":"token 无效"}"#.to_string()]).await;

        let plugin = DailyPlugin::new(
            DailyConfig {
                api_url: format!("{base}/api/zaobao"),
                token: "bad".to_string(),
                cache: Duration::from_secs(60),
            },
            crate::http::build_client().expect("构建 HTTP 客户端"),
        )
        .with_retry_delays(&[Duration::ZERO, Duration::ZERO]);

        let err = plugin.fetch().await.unwrap_err();
        assert!(err.contains("code=400"), "应当保留上游错误：{err}");
        handle.await.expect("mock 服务器任务不应 panic");
    }

    /// 重试用尽后仍要把上游那句话交给用户 —— 不能变成一句「未知错误」。
    #[tokio::test]
    async fn gives_up_after_retries_are_exhausted() {
        let limited = r#"{"code":429,"message":"请求次数过多，请稍后再试"}"#.to_string();
        let (base, handle) =
            scripted_server(move |_| vec![limited.clone(), limited.clone(), limited]).await;

        let plugin = DailyPlugin::new(
            DailyConfig {
                api_url: format!("{base}/api/zaobao"),
                token: "test-token".to_string(),
                cache: Duration::from_secs(60),
            },
            crate::http::build_client().expect("构建 HTTP 客户端"),
        )
        .with_retry_delays(&[Duration::ZERO, Duration::ZERO]);

        let err = plugin.fetch().await.unwrap_err();
        assert!(err.contains("code=429"), "应当把上游文案交出去：{err}");
        handle.await.expect("mock 服务器任务不应 panic");
    }

    /// 报错文案里**不能**带 token —— 这句话是直接发到群里的。
    ///
    /// 2026-12 线上收到的原话就是
    /// `日报获取失败：请求失败：error sending request for url (…&token=…)`。
    /// 摘 URL 的地方在 `http`（构造错误时就 `without_url()`），这条测试盯住
    /// 日报这条路别再自己把带 token 的地址拼回去 —— 地址是这里拼的，风险也在这里。
    #[tokio::test]
    async fn failure_message_never_leaks_the_token() {
        let plugin = DailyPlugin::new(
            DailyConfig {
                // 1 号端口没人监听：请求立刻失败。
                api_url: "http://127.0.0.1:1/api/zaobao?format=json".to_string(),
                token: "S3CRET-TOKEN".to_string(),
                cache: Duration::from_secs(60),
            },
            crate::http::build_client().expect("构建 HTTP 客户端"),
        )
        .with_retry_delays(&[]);

        let err = plugin.fetch().await.unwrap_err();
        assert!(!err.contains("S3CRET-TOKEN"), "报错里不能带 token：{err}");
        assert!(!err.contains("127.0.0.1"), "报错里不能带接口地址：{err}");
        assert!(err.starts_with("请求失败："), "要保留语义前缀：{err}");
    }

    /// 真实网络冒烟（限流重试版）：连续拉两次必须**都**成功。
    ///
    /// 上游的免费 token 是 1 秒级限流（见模块文档），第二次请求必然先吃 429 ——
    /// 所以这条测试真正盯的是退避重试：没有它，第二次必定失败。
    /// 这也是唯一能在真实上游上验证「重试确实发生了」的地方。
    ///
    /// ```text
    /// QQBOT_DAILY_TOKEN=xxx cargo test -p qqbot-plugins live -- --ignored --nocapture
    /// ```
    #[tokio::test]
    #[ignore = "需要外网与真实 token"]
    async fn live_retry_survives_rate_limiting() {
        let token = std::env::var("QQBOT_DAILY_TOKEN").expect("需要 QQBOT_DAILY_TOKEN");
        let plugin = DailyPlugin::new(
            DailyConfig {
                api_url: "https://v2.alapi.cn/api/zaobao?format=json".to_string(),
                token,
                cache: Duration::from_secs(60),
            },
            crate::http::build_client().expect("构建 HTTP 客户端"),
        );
        // 直接调 fetch（绕过缓存）：要的就是两次真实请求。
        for attempt in 1..=2 {
            match plugin.fetch().await {
                Ok(Fetched::Image { bytes, file_name }) => {
                    println!("第 {attempt} 次成功：{file_name}，{} 字节", bytes.len());
                    assert!(bytes.len() > 1024, "图片太小，多半不是真图");
                }
                // 2026-11 起图床 `zboss.ossdx.authbox.cn` 在部分网络下连不上，
                // 那时这条链路会退成本地盘卡片 —— 接口通了就算这条冒烟通过。
                Ok(Fetched::Card(card)) => {
                    println!(
                        "第 {attempt} 次只拿到卡片：title={} 高度={} 段数={}",
                        card.title,
                        card.height(),
                        card.rows.len()
                    );
                    assert!(!card.title.is_empty());
                    assert!(card.height() > 0);
                }
                Err(err) => panic!("第 {attempt} 次拉取失败（重试没生效？）：{err}"),
            }
        }
    }

    /// 真实网络冒烟测试：确认「接口 → JSON 解析 → 图片下载」这条链路真的通。
    ///
    /// 默认忽略（需要外网与真实 token）：
    /// `QQBOT_DAILY_TOKEN=xxx cargo test -p qqbot-plugins live -- --ignored --nocapture`
    ///
    /// 图床连不上时（2026-11 实测）拿到的是卡片，`assert!` 只要求「有内容」。
    #[tokio::test]
    #[ignore = "需要外网与真实 token"]
    async fn live_fetch_downloads_an_image() {
        let token = std::env::var("QQBOT_DAILY_TOKEN").expect("需要 QQBOT_DAILY_TOKEN");
        let plugin = DailyPlugin::new(
            DailyConfig {
                api_url: "https://v2.alapi.cn/api/zaobao?format=json".to_string(),
                token,
                cache: Duration::from_secs(60),
            },
            crate::http::build_client().expect("构建 HTTP 客户端"),
        );
        match plugin.fetch().await.expect("拉取早报失败") {
            Fetched::Image { bytes, file_name } => {
                println!("下载成功：{file_name}，{} 字节", bytes.len());
                assert!(bytes.len() > 1024, "图片太小，多半不是真图");
            }
            Fetched::Card(card) => {
                println!("图床不可达，退成本地卡片：高度 {}", card.height());
                assert!(!card.title.is_empty());
            }
        }
    }
}
