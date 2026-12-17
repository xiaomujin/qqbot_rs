use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use jieba_rs::Jieba;
use qqbot_core::{Ctx, Handled, Handler};
use qqbot_render::{build_wordcloud_svg, WordItem};
use qqbot_store::{now_unix, MessageStore, Scope};

use crate::timewin::{Window, SHANGHAI_OFFSET};

/// 每个会话保留的最近消息条数。
const HISTORY_LIMIT: usize = 500;
/// 进入词云的最少不同词数。
const MIN_DISTINCT: usize = 3;

/// 最多同时跟踪多少个会话，防止 `HashMap` 只增不减。
const MAX_SESSIONS: usize = 2048;

/// 内存兜底也要能回答「谁在什么时候说了这句话」。
struct Sample {
    text: String,
    sender: Option<String>,
    created_at: i64,
}

/// 语料仓库。会话数按 FIFO 上限淘汰，单会话消息数按 `limit` 滚动覆盖。
struct History {
    sessions: HashMap<String, VecDeque<Sample>>,
    /// 会话的插入顺序，用于 FIFO 淘汰。
    order: VecDeque<String>,
    max_sessions: usize,
}

impl History {
    fn new(max_sessions: usize) -> Self {
        Self { sessions: HashMap::new(), order: VecDeque::new(), max_sessions }
    }

    fn record(&mut self, key: &str, sample: Sample, limit: usize) {
        // 快路径：会话已存在。原来走 contains_key + entry 两次哈希，
        // 并且无条件多分配一次 key.to_string() —— 而这条路才是常态。
        if let Some(queue) = self.sessions.get_mut(key) {
            if queue.len() >= limit {
                queue.pop_front();
            }
            queue.push_back(sample);
            return;
        }

        // 慢路径：新会话，先按 FIFO 淘汰。
        while self.sessions.len() >= self.max_sessions {
            match self.order.pop_front() {
                Some(oldest) => {
                    self.sessions.remove(&oldest);
                }
                None => break,
            }
        }
        self.order.push_back(key.to_string());

        self.sessions.entry(key.to_string()).or_default().push_back(sample);
    }

    fn texts(&self, key: &str, sender: Option<&str>, since: i64) -> Vec<String> {
        let Some(queue) = self.sessions.get(key) else { return Vec::new() };
        queue.iter()
            .filter(|s| s.created_at >= since && sender.is_none_or(|id| s.sender.as_deref() == Some(id)))
            .map(|s| s.text.clone())
            .collect()
    }

    fn len_of(&self, key: &str) -> usize {
        self.sessions.get(key).map(VecDeque::len).unwrap_or(0)
    }
}

/// 词云插件。
///
/// 正式指令 handler：解析词云命令、渲染并发送图片。普通群消息由共享同一份
/// 内存仓库的 `WordCloudRecorder` 记录；本次查询自身在取完语料快照后由本 handler 补记。
#[derive(Clone)]
pub struct WordCloudPlugin {
    /// 长期语料来源。`None` 时退化为进程内内存语料。
    store: Option<Arc<MessageStore>>,
    /// 统计窗口：只看最近这段时间的消息。
    window: Duration,
    history: Arc<Mutex<History>>,
    /// 分词器。`Jieba::new()` 要加载内置词典，只构造一次并跨 Handler 共享。
    jieba: Arc<Jieba>,
    limit: usize,
}

/// 默认统计窗口。
pub const DEFAULT_WINDOW: Duration = Duration::from_secs(30 * 24 * 3600);

/// 词云命令的解析结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Command {
    /// 只看发送者自己发的消息（「我的」）。
    pub mine: bool,
    /// `None` 表示用配置的默认窗口（裸 `词云`）。
    pub window: Option<Window>,
}

/// 解析词云命令。
///
/// 两种形式：
/// - `词云` —— 本群 + 配置的默认窗口；
/// - `(我的|本群)(今日|本周|本月|本年)词云` —— cq-bot 的 8 种组合。
///
/// 逐段取字而不用正则：全量模式下机器人能看到**所有**群消息，
/// 正则一旦写宽，`本群今日词云好看吗` 这类闲聊也会触发一次渲染。
pub fn parse_command(content: &str) -> Option<Command> {
    let text = content.trim();
    if text == "词云" {
        return Some(Command { mine: false, window: None });
    }
    let body = text.strip_suffix("词云")?;
    let mut chars = body.chars();
    let whose: String = chars.by_ref().take(2).collect();
    let when: String = chars.collect();
    let mine = match whose.as_str() {
        "我的" => true,
        "本群" => false,
        _ => return None,
    };
    Some(Command { mine, window: Some(Window::parse(&when)?) })
}

/// 词云标题，也用于「样本不足」提示。
fn command_title(cmd: Command, sender_name: &str) -> String {
    let when = match cmd.window {
        Some(window) => window.label(),
        None => "近期",
    };
    if cmd.mine { format!("{sender_name} 的{when}词云") } else { format!("本群{when}词云") }
}

impl WordCloudPlugin {
    pub fn new() -> Self {
        Self::with_limit(HISTORY_LIMIT)
    }

    /// 指定语料来源与统计窗口。`store` 为 `None` 时只用内存语料。
    pub fn with_store(store: Option<Arc<MessageStore>>, window: Duration) -> Self {
        Self { store, window, ..Self::with_limit(HISTORY_LIMIT) }
    }

    pub fn with_limit(limit: usize) -> Self {
        Self {
            store: None,
            window: DEFAULT_WINDOW,
            history: Arc::new(Mutex::new(History::new(MAX_SESSIONS))),
            jieba: Arc::new(Jieba::new()),
            limit,
        }
    }

    /// 当前跟踪的会话数（用于验证内存上限）。
    pub fn tracked_sessions(&self) -> usize {
        self.history.lock().map(|h| h.sessions.len()).unwrap_or(0)
    }

    fn record_at(&self, key: &str, text: &str, sender: Option<&str>, created_at: i64) {
        let sample = Sample { text: text.to_string(), sender: sender.map(str::to_string), created_at };
        let Ok(mut history) = self.history.lock() else { return };
        history.record(key, sample, self.limit);
    }

    /// 构造共享同一份内存语料的记录器。
    ///
    /// 注册时必须排在第一条指令之前：提前返回 `Consumed` 的命令也要被记录。
    pub(crate) fn recorder(&self) -> WordCloudRecorder {
        WordCloudRecorder(self.clone())
    }

    #[cfg(test)]
    fn record(&self, key: &str, text: &str) {
        self.record_at(key, text, None, now_unix());
    }

    fn select_texts(
        &self,
        key: &str,
        sender: Option<&str>,
        since: i64,
        stored: Option<anyhow::Result<Vec<String>>>,
    ) -> Vec<String> {
        match stored {
            Some(Ok(texts)) => return texts,
            Some(Err(err)) => tracing::warn!(error = %err, "读取消息存储失败，回退到内存语料"),
            None => {}
        }
        self.history.lock().map(|h| h.texts(key, sender, since)).unwrap_or_default()
    }

    /// 取该会话的语料。
    ///
    /// 优先走持久化存储（跨重启、可回溯整个窗口）；未启用存储或读取失败时，
    /// 回退到内存语料 —— 存储故障不该让功能完全不可用。
    async fn gather(&self, ctx: &Ctx, cmd: Command) -> Vec<String> {
        let key = ctx.target.key();

        // 「我的」但拿不到发送者 openid 时**不能退化成不限发送者** ——
        // 那会把整个群的话当成「我的」，比报错更难发现。
        let sender = if cmd.mine {
            let Some(id) = ctx.sender_openid().filter(|id| !id.is_empty()) else { return Vec::new() };
            Some(id)
        } else {
            None
        };
        let scope = if ctx.target.is_group() { Scope::Group } else { Scope::C2c };
        let now = now_unix();
        let since = match cmd.window {
            Some(window) => window.since(now, SHANGHAI_OFFSET),
            // 同 store 的 cutoff：避免未检查减法在 release 下回绕。
            None => {
                let window_secs = i64::try_from(self.window.as_secs()).unwrap_or(i64::MAX);
                now.saturating_sub(window_secs)
            }
        };
        let stored = match &self.store {
            Some(store) => Some(
                store
                    .recent_texts_excluding(scope, ctx.target.id(), sender, since, Some(ctx.message_id()))
                    .await,
            ),
            None => None,
        };
        self.select_texts(&key, sender, since, stored)
    }

    /// 统计该会话的词频。返回 (词表, 语料条数)。
    pub async fn collect(&self, ctx: &Ctx, cmd: Command) -> (Vec<WordItem>, usize) {
        let texts = self.gather(ctx, cmd).await;

        // 分词是纯 CPU 活，扔到 blocking 线程池，别占住异步运行时。
        let jieba = Arc::clone(&self.jieba);
        let (counts, samples) = tokio::task::spawn_blocking(move || {
            // 历史指令与闲聊使用同一套分词、停用词规则。
            (count_words(&jieba, &texts), texts.len())
        })
            .await
            .unwrap_or_default();

        (rank(counts), samples)
    }

    /// 同步查看原始内存语料。
    pub fn collect_memory(&self, key: &str) -> Vec<WordItem> {
        let texts = self.select_texts(key, None, i64::MIN, None);
        rank(count_words(&self.jieba, &texts))
    }

    pub fn sample_count(&self, key: &str) -> usize {
        self.history.lock().map(|h| h.len_of(key)).unwrap_or(0)
    }
}

/// 词频 → 词表：过滤停用词、按「重复词优先」筛选、确定性排序。
fn rank(counts: HashMap<String, u32>) -> Vec<WordItem> {
    let all: Vec<WordItem> = counts
        .into_iter()
        .filter(|(w, _)| !is_stopword(w))
        .map(|(w, c)| WordItem::new(w, c))
        .collect();

    // 正常情况只保留出现 >= 2 次的词（滤掉噪声）；
    // 但小群里重复词本来就少，此时退化为「不过滤词频」，
    // 否则新群第一次用「词云」只会看到「样本不足」。
    let repeated: Vec<WordItem> = all.iter().filter(|w| w.weight >= 2).cloned().collect();
    let mut items = if repeated.len() >= MIN_DISTINCT { repeated } else { all };

    // 确定性排序：HashMap 迭代顺序随机，仅按权重排会让同权重词的顺序每次不同。
    items.sort_by(|a, b| b.weight.cmp(&a.weight).then_with(|| a.text.cmp(&b.text)));
    items.truncate(60);
    items
}

fn count_words(jieba: &Jieba, texts: &[String]) -> HashMap<String, u32> {
    // 粗略预估：平均每条消息约 4 个有效词，避免反复 rehash。
    let mut counts: HashMap<String, u32> = HashMap::with_capacity(texts.len() * 4);
    for text in texts {
        for token in tokenize(jieba, text) {
            *counts.entry(token).or_insert(0) += 1;
        }
    }
    counts
}

impl Default for WordCloudPlugin {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Handler for WordCloudPlugin {
    async fn handle(&self, ctx: &Ctx) -> Handled {
        // 只处理正式的词云指令；普通群消息的语料由 WordCloudRecorder 记录。
        let Some(cmd) = parse_command(ctx.content()) else {
            return Handled::Next;
        };
        let title = command_title(cmd, ctx.sender_name());
        let (words, samples) = self.collect(ctx, cmd).await;
        // 本次查询在取完快照后才记入内存：从下一次统计开始生效，空群不能靠
        // 这一句「词云」自己凑出词来。样本不足的请求同样计入。
        if ctx.is_group() {
            self.record_at(&ctx.target.key(), ctx.content(), ctx.sender_openid(), ctx.created_at());
        }
        if words.len() < MIN_DISTINCT {
            // 默认机器人只能收到 **@ 它** 的消息；群主开启「接收所有消息」后
            // 会额外推送 GROUP_MESSAGE_CREATE（全量模式），语料随日常聊天累积。
            // 两种情况都要给出可操作的指引。
            let msg = format!(
                "「{title}」的样本还太少（已收集 {samples} 条，需要至少 {MIN_DISTINCT} 个不同的词）。\n\n群里多聊几句即可；若群主没有开启「接收所有消息」，则需要 **@ 我** 说几句自然语言。"
            );
            let _ = ctx.reply.markdown(msg).await;
            return Handled::Consumed;
        }

        let svg = build_wordcloud_svg(&words, 900, 640, &title);
        tracing::info!(words = words.len(), "渲染词云");
        if let Err(err) = ctx.reply.svg(svg).await {
            tracing::warn!(
                error = %err,
                hint = err.hint().unwrap_or("-"),
                "词云发送失败（渲染 / 上传 / 发送三阶段中的某一环）"
            );
        }
        Handled::Consumed
    }

    fn name(&self) -> &'static str {
        "词云"
    }
}

/// 语料记录器：包装词云插件并共享同一份内存语料，始终返回 [`Handled::Next`]。
///
/// 必须挂在路由链最前面，ping、骰子等提前消费的命令才能也恰好被记录一次。
/// 只记录群聊的普通消息；词云请求留给正式 handler 在收集快照之后记录一次，
/// 这样本次查询不会把自己算进本次统计。
#[derive(Clone)]
pub(crate) struct WordCloudRecorder(WordCloudPlugin);

#[async_trait]
impl Handler for WordCloudRecorder {
    async fn handle(&self, ctx: &Ctx) -> Handled {
        let text = ctx.content();
        // 先用结尾判断挡掉绝大多数消息，只有疑似词云指令才需要完整解析。
        let is_wordcloud_request = text.ends_with("词云") && parse_command(text).is_some();
        if ctx.is_group() && !text.is_empty() && !is_wordcloud_request {
            self.0.record_at(&ctx.target.key(), text, ctx.sender_openid(), ctx.created_at());
        }
        Handled::Next
    }

    fn name(&self) -> &'static str {
        "词云语料"
    }
}

/// 中文分词（jieba 精确模式）。
///
/// ⚠️ 早期版本用「CJK 连续串切二元组」的启发式，会把「今天天气真不错」切成
/// 今天 / 天天 / 天气 / 气真 / 真不 / 不错 —— 其中 **气真、真不、天天 都不是词**，
/// 纯粹是滑窗切出来的垃圾，词云看起来就是乱码。
/// 现改用真实词典分词，得到 今天 / 天气 / 不错。
pub fn tokenize(jieba: &Jieba, text: &str) -> Vec<String> {
    // 精确模式 + HMM：搜索模式（cut_for_search）会把长词再切出子词，
    // 反而重新引入「天天」「真不」这类滑窗垃圾，因此不用。
    jieba
        .cut(text, true)
        .into_iter()
        // jieba 0.11 的 cut 返回 Vec<Token>，需要取出其中的 word 字段
        .map(|token| token.word)
        .filter_map(normalize_token)
        .collect()
}

/// 过滤与归一化单个分词结果。
fn normalize_token(raw: &str) -> Option<String> {
    let token = raw.trim();
    if token.is_empty() {
        return None;
    }

    // 单遍扫描代替 `Vec<char>`：本函数对**每个 token** 都会调用，
    // collect 一次就是一次无谓的堆分配（500 条消息 × 约 10 词 ≈ 5000 次）。
    let mut len = 0usize;
    let mut has_cjk = false;
    let mut all_cjk = true;
    for c in token.chars() {
        len += 1;
        if is_cjk(c) {
            has_cjk = true;
        } else {
            all_cjk = false;
        }
    }

    if has_cjk {
        // 中文词：至少两个字，且必须**全部**是 CJK
        //（借此滤掉单字，以及 jieba 切出的「abc中文」这类混合片段）
        if len < 2 || !all_cjk {
            return None;
        }
        Some(token.to_string())
    } else {
        // 拉丁词 / 数字：去掉标点后至少两个字符
        let mut cleaned = String::with_capacity(token.len());
        cleaned.extend(token.chars().filter(|c| c.is_alphanumeric()));
        if cleaned.chars().count() < 2 {
            return None;
        }
        Some(cleaned.to_lowercase())
    }
}

fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0xF900..=0xFAFF | 0x2_0000..=0x2_FA1F
    )
}

fn is_stopword(word: &str) -> bool {
    const STOP: &[&str] = &[
        "什么", "这个", "那个", "就是", "可以", "没有", "我们", "你们", "他们", "自己",
        "一个", "不是", "还是", "但是", "因为", "所以", "如果", "已经", "现在", "知道",
        "the", "and", "you", "for", "that", "this", "with", "have", "http", "https", "www",
    ];
    STOP.contains(&word)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_eight_variants() {
        assert_eq!(parse_command("词云"), Some(Command { mine: false, window: None }));
        for (text, mine, window) in [
            ("我的今日词云", true, Window::Today),
            ("我的本周词云", true, Window::ThisWeek),
            ("我的本月词云", true, Window::ThisMonth),
            ("我的本年词云", true, Window::ThisYear),
            ("本群今日词云", false, Window::Today),
            ("本群本周词云", false, Window::ThisWeek),
            ("本群本月词云", false, Window::ThisMonth),
            ("本群本年词云", false, Window::ThisYear),
        ] {
            assert_eq!(
                parse_command(text),
                Some(Command { mine, window: Some(window) }),
                "{text}"
            );
        }
    }

    #[test]
    fn rejects_lookalikes() {
        // 全量模式下机器人能看到所有群消息，这类闲聊不能触发渲染。
        for text in [
            "本群今日词云好看吗",
            "我的词云",
            "今日词云",
            "大家今日词云",
            "本群昨日词云",
            "词云 今日",
            "",
        ] {
            assert_eq!(parse_command(text), None, "不该匹配：{text}");
        }
    }

    #[test]
    fn titles_name_the_window() {
        let cmd = |mine, window| Command { mine, window };
        assert_eq!(command_title(cmd(true, Some(Window::Today)), "小明"), "小明 的今日词云");
        assert_eq!(command_title(cmd(false, Some(Window::ThisWeek)), "小明"), "本群本周词云");
        assert_eq!(command_title(cmd(false, None), "小明"), "本群近期词云");
    }

    /// 分词：中文出真词、ASCII 成词、中英混排不粘连，单字 / 标点 / 单个 ASCII
    /// 字符这些信息量太低的碎片一律丢掉。
    #[test]
    fn tokenizes_real_words_only() {
        let j = Jieba::new();
        let t = tokenize(&j, "群里的大家早上好呀");
        for word in ["群里", "大家", "早上好"] {
            assert!(t.contains(&word.to_string()), "缺少真词 {word}: {t:?}");
        }
        // 单字虚词应被过滤
        assert!(!t.contains(&"的".to_string()), "{t:?}");
        assert!(!t.contains(&"呀".to_string()), "{t:?}");

        let t = tokenize(&j, "hello world Rust");
        assert!(t.contains(&"hello".to_string()));
        assert!(t.contains(&"world".to_string()));
        assert!(t.contains(&"rust".to_string()));

        let t = tokenize(&j, "我在用 rust 写机器人");
        assert!(t.contains(&"rust".to_string()), "{t:?}");
        assert!(t.contains(&"机器人".to_string()), "{t:?}");

        assert!(tokenize(&j, "的 了 ，。！？").is_empty(), "单字与标点不应产生 token");
        assert!(tokenize(&j, "，。！？  ").is_empty());
        assert_eq!(tokenize(&j, "abc"), vec!["abc".to_string()]);
        assert!(tokenize(&j, "a").is_empty(), "单个 ASCII 字符信息量太低");
    }

    /// 回归：这些全是二元组滑窗的产物，不是词。
    #[test]
    fn no_sliding_window_junk() {
        let j = Jieba::new();
        let t = tokenize(&j, "今天天气真不错");
        for junk in ["天天", "气真", "真不"] {
            assert!(!t.contains(&junk.to_string()), "出现伪词 {junk}: {t:?}");
        }
    }

    #[test]
    fn collects_and_filters_by_frequency() {
        let p = WordCloudPlugin::new();
        for _ in 0..3 {
            p.record("group:G1", "群里的大家早上好");
        }
        p.record("group:G1", "只出现一次");
        let items = p.collect_memory("group:G1");
        let words: Vec<&str> = items.iter().map(|i| i.text.as_str()).collect();
        assert!(words.contains(&"大家"), "{words:?}");
        assert!(!words.contains(&"出现"), "只出现 1 次的词应被过滤: {words:?}");
        assert!(items[0].weight >= 3);
    }

    #[test]
    fn collect_is_deterministic_across_runs() {
        let build = || {
            let p = WordCloudPlugin::new();
            for _ in 0..3 {
                p.record("group:G", "今天天气不错");
            }
            p.collect_memory("group:G").into_iter().map(|w| w.text).collect::<Vec<_>>()
        };
        assert_eq!(build(), build(), "词表顺序必须稳定，否则渲染缓存失效");
    }

    #[test]
    fn falls_back_to_all_words_when_repeats_are_scarce() {
        let p = WordCloudPlugin::new();
        p.record("group:G", "苹果香蕉橘子");
        p.record("group:G", "电脑键盘鼠标");
        let items = p.collect_memory("group:G");
        assert!(
            items.len() >= MIN_DISTINCT,
            "小样本应退化为不过滤词频，而不是返回空: {items:?}"
        );
    }

    #[test]
    fn history_is_bounded() {
        let p = WordCloudPlugin::with_limit(3);
        for i in 0..10 {
            p.record("k", &format!("消息{i}"));
        }
        assert_eq!(p.sample_count("k"), 3);
    }

    #[test]
    fn memory_fallback_respects_sender_and_day_even_after_read_failure() {
        let p = WordCloudPlugin::new();
        let today = Window::Today.since(1_800_000_000, SHANGHAI_OFFSET);
        p.record_at("G", "昨天", Some("甲"), today - 1);
        p.record_at("G", "零点", Some("甲"), today);
        p.record_at("G", "别人", Some("乙"), today + 1);
        p.record_at("G", "匿名", None, today + 1);
        p.record_at("G2", "另一个群", Some("甲"), today + 1);
        for stored in [None, Some(Err(anyhow::anyhow!("模拟读库失败")))] {
            assert_eq!(p.select_texts("G", Some("甲"), today, stored), ["零点"]);
        }
        assert_eq!(p.select_texts("G", None, today, None), ["零点", "别人", "匿名"]);
        assert!(p.select_texts("G", Some("甲"), today, Some(Ok(vec![]))).is_empty());
    }

    #[test]
    fn tracked_sessions_are_capped() {
        let p = WordCloudPlugin::new();
        // 塞入远超上限的会话，验证内存不会无界增长
        for i in 0..(MAX_SESSIONS + 500) {
            p.record(&format!("group:G{i}"), "今天天气不错");
        }
        assert_eq!(p.tracked_sessions(), MAX_SESSIONS, "会话数必须被上限截断");
        // 最老的会话应已被淘汰，最新的仍在
        assert_eq!(p.sample_count("group:G0"), 0);
        assert!(p.sample_count(&format!("group:G{}", MAX_SESSIONS + 499)) > 0);
    }

    #[test]
    fn sessions_are_isolated() {
        let p = WordCloudPlugin::new();
        p.record("group:A", "苹果香蕉橘子");
        p.record("group:B", "电脑键盘鼠标");
        let a = p.collect_memory("group:A");
        assert!(a.iter().all(|i| !i.text.contains("键盘")));
    }
}
