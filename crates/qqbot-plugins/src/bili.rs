//! B 站链接解析：发视频卡片。
//!
//! 卡片是 Markdown（`msg_type=2`）：封面直接写 B 站的公网 URL，由平台自己下载转存 ——
//! 我们不再下载再上传，因为 `msg_type=7` 的 `content` 是纯文本，塞不进 markdown，
//! 而 `msg_type=2` 又不能带富媒体 `file_info`，两者只能二选一。
//! 版式约定见 `docs/qq-bot-api-v2-protocol.md` 的「Markdown 消息」一节。
//!
//! 从 cq-bot 的 `BLPlugin` 迁移。源项目同时处理动态 / 专栏，但那两个靠
//! Chromium 截图，归 C2（需要先写 resvg 模板）；这里只做视频卡片。
//!
//! 入口有四种：正文链接、可跳转图文卡片的 `jump_url`、不带链接的 B 站小程序卡片，
//! 以及用户点选同名候选后发出的纯 BV 号。小程序卡片只能用标题搜索反查：
//! 标题精确且候选唯一时直接展开，同名多个时发作者列表让用户点选；搜不到不会猜。

use std::collections::{HashSet, VecDeque};
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use qqbot_core::{CoreError, Ctx, Handled, Handler};
use qqbot_store::ResourceStore;
use reqwest::header::{ACCEPT, COOKIE, REFERER, SET_COOKIE, USER_AGENT};
use serde::Deserialize;

use crate::http::{self, FetchError};
use crate::task::cmd_input;
use crate::timewin::{format_datetime, SHANGHAI_OFFSET};

/// 同一个会话里同一稿件多久之内不重复发卡片。
///
/// 群里同一条链接经常被几个人先后转发，不去重就是刷屏。
const DEDUP_TTL: Duration = Duration::from_secs(300);
/// 在途和已发的卡片共用一个上限，满时只淘汰已完成的最老记录。
const DEDUP_MAX_CARDS: usize = 2048;
/// 匿名搜索 Cookie 的复用时间。到期后下一次搜索前重新取一次。
const COOKIE_TTL: Duration = Duration::from_secs(30 * 60);
/// 同名候选最多列几条。沿用跳蚤 / 弹药的列表上限：十条在手机上约一屏，
/// 再多既不便于选择，也会让 Markdown 消息逼近长度上限。
const SEARCH_CHOICE_LIMIT: usize = 10;
/// 官方要求 `qqbot-cmd-input` 的 `text` / `show` 属性各自不超过 100 个字符。
const CMD_INPUT_ATTR_LIMIT: usize = 100;
const UNKNOWN_AUTHOR: &str = "作者未知";
/// 搜索与匿名 Cookie 请求模拟浏览器：2026-12 探测时自报 `qqbot-rs` 的请求遇到过 412，
/// 而普通 UA 也不能保证不被风控，仍须依赖 Cookie 刷新与一次重试兜底。
const BROWSER_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const SEARCH_REFERER: &str = "https://search.bilibili.com/";
/// 搜索排序用“最新发布”，不用默认的综合排序。
///
/// 实测综合排序会把完整标题拆成关键词，前 50 条全是相关搜索而没有一条精确同名；
/// 同名稿件实际存在，改按最新发布排序后一次就能返回它们。视频搜索不能靠
/// 综合排序的头部结果判断“有没有同名”。
const SEARCH_ORDER: &str = "pubdate";
/// 一页取 50 条，避免标题较长的同名稿件在默认的 20 条里被挤掉。
const SEARCH_PAGE_SIZE: &str = "50";

/// B 站插件配置。
// 不派生 Debug：里面的 ResourceStore 没有有意义的 Debug 表示。
#[derive(Clone)]
pub struct BiliConfig {
    /// 稿件信息接口（`bvid` 直接拼在后面）。
    pub view_api: String,
    /// UP 主信息接口（`uid` 直接拼在后面），用于订阅时校验 UID。
    pub card_api: String,
    /// 视频搜索接口；查询参数由 `search_videos` 用 `.query()` 编码，不能手工拼标题。
    pub search_api: String,
    /// 取匿名 Cookie 的站点地址（B 站主页会下发 `buvid3` / `b_nut`）。
    pub cookie_api: String,
    /// 订阅表。`None` 表示未启用持久化，订阅命令会给出提示而不是静默失败。
    pub store: Option<Arc<ResourceStore>>,
}

impl Default for BiliConfig {
    fn default() -> Self {
        Self {
            view_api: "https://api.bilibili.com/x/web-interface/view?bvid=".into(),
            card_api: "https://api.bilibili.com/x/web-interface/card?mid=".into(),
            search_api: "https://api.bilibili.com/x/web-interface/search/type".into(),
            cookie_api: "https://www.bilibili.com/".into(),
            store: None,
        }
    }
}

#[derive(Debug, Deserialize)]
struct CardResponse {
    #[serde(default)]
    code: i64,
    #[serde(default)]
    message: String,
    #[serde(default)]
    data: Option<CardData>,
}

#[derive(Debug, Deserialize)]
struct CardData {
    #[serde(default)]
    card: Option<CardInfo>,
}

#[derive(Debug, Deserialize)]
struct CardInfo {
    #[serde(default)]
    name: String,
}

/// UID 必须是纯数字。
///
/// 先本地挡一道：明显不合法的输入没必要打一次必然失败的请求，
/// 而 B 站对异常请求会返回风控页（HTTP 412），错误信息很难看。
pub fn valid_uid(raw: &str) -> bool {
    !raw.is_empty() && raw.len() <= 20 && raw.chars().all(|c| c.is_ascii_digit())
}

#[derive(Debug, Deserialize)]
struct BiliResponse {
    #[serde(default)]
    code: i64,
    #[serde(default)]
    message: String,
    #[serde(default)]
    data: Option<BiliVideo>,
}

#[derive(Debug, Deserialize)]
struct SearchResponse {
    #[serde(default)]
    code: i64,
    #[serde(default)]
    message: String,
    #[serde(default)]
    data: Option<SearchData>,
}

#[derive(Debug, Default, Deserialize)]
struct SearchData {
    #[serde(default)]
    result: Option<Vec<SearchVideo>>,
}

/// 搜索接口里实际参与选号的字段；其余字段 serde 会忽略。
#[derive(Debug, Clone, Default, Deserialize)]
struct SearchVideo {
    /// B 站把视频类型放在 JSON 的 `type` 字段里。
    #[serde(rename = "type", default)]
    kind: String,
    /// 作者昵称，只用于同名候选列表里给用户辨认，不参与稿件匹配。
    #[serde(default)]
    author: String,
    #[serde(default)]
    bvid: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    pic: String,
}

#[derive(Debug, Deserialize)]
pub struct BiliVideo {
    #[serde(default)]
    pub bvid: String,
    #[serde(default)]
    pub aid: i64,
    #[serde(default)]
    pub title: String,
    /// 封面图地址。
    #[serde(default)]
    pub pic: String,
    /// 投稿时间（Unix 秒）。
    #[serde(default)]
    pub pubdate: i64,
    #[serde(default)]
    pub owner: BiliOwner,
    #[serde(default)]
    pub stat: BiliStat,
}

#[derive(Debug, Default, Deserialize)]
pub struct BiliOwner {
    #[serde(default)]
    pub name: String,
}

#[derive(Debug, Default, Deserialize)]
pub struct BiliStat {
    #[serde(default)]
    pub view: i64,
    #[serde(default)]
    pub danmaku: i64,
    #[serde(default)]
    pub coin: i64,
    #[serde(default)]
    pub like: i64,
    #[serde(default)]
    pub reply: i64,
    #[serde(default)]
    pub share: i64,
}

/// 搜索结果为什么没有可选视频。只用于日志和单测，不应直接发进群。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PickMiss {
    EmptyTitle,
    NoExactMatch,
    CoverMismatch,
}

impl PickMiss {
    fn reason(self) -> &'static str {
        match self {
            Self::EmptyTitle => "卡片标题为空",
            Self::NoExactMatch => "搜索没有标题完全一致的视频",
            Self::CoverMismatch => "同名视频的封面与卡片不一致",
        }
    }
}

/// 一个通过筛选的同名候选。列表里直接把 BV 号放进可点击文本，选择无需缓存。
#[derive(Debug, Clone, PartialEq, Eq)]
struct SearchChoice {
    bvid: String,
    /// 已解码、折叠空白的作者昵称；为空时渲染成 [`UNKNOWN_AUTHOR`]。
    author: String,
}

/// 从 B 站小程序卡片得到的反查条件。
#[derive(Debug, Clone, PartialEq, Eq)]
struct CardExpectation {
    /// 已按 [`normalize_title`] 归一化。
    title: String,
    preview: String,
}

impl CardExpectation {
    fn from_message(message: &qqbot_api::MessageEvent) -> Option<Self> {
        let card = message.ark_card()?;
        if card.ark_type != Some("miniapp") || !card.source.is_some_and(is_bili_card_source) {
            return None;
        }
        let title = normalize_title(card.title?);
        if title.is_empty() {
            return None;
        }
        Some(Self { title, preview: card.preview.unwrap_or_default().trim().to_string() })
    }

    /// 搜索只是候选来源，最终以稿件接口返回的标题/封面为准再确认一次。
    fn matches_video(&self, video: &BiliVideo) -> bool {
        if normalize_title(&video.title) != self.title {
            return false;
        }
        if let Some(card_cover) = bili_cover_key(&self.preview) {
            return bili_cover_key(&video.pic) == Some(card_cover);
        }
        true
    }
}

/// 小程序卡片的来源必须是真实样本里的 B 站值，不能只凭标题“像视频”就搜。
fn is_bili_card_source(raw: &str) -> bool {
    let raw = raw.trim();
    raw == "哔哩哔哩" || raw.eq_ignore_ascii_case("bilibili")
}

/// 比较标题时只折叠空白：不做模糊匹配，也不擅自改全半角或标点。
fn normalize_title(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 解码搜索接口文本里的 HTML 实体（`&amp;` / 数字实体等）。
///
/// 不能直接连续 `str::replace`：例如原始标题里的 `&lt;` 会被接口编码成
/// `&amp;lt;`，先替换 `&amp;` 再替换 `&lt;` 就会多解一层。
fn decode_html_entities(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        let candidate = &rest[at..];
        let Some(end) = candidate.find(';') else {
            out.push_str(candidate);
            return out;
        };
        if let Some(decoded) = decode_html_entity(&candidate[1..end]) {
            out.push(decoded);
            rest = &candidate[end + 1..];
        } else {
            out.push('&');
            rest = &candidate[1..];
        }
    }
    out.push_str(rest);
    out
}

fn decode_html_entity(entity: &str) -> Option<char> {
    if let Some(hex) = entity.strip_prefix("#x").or_else(|| entity.strip_prefix("#X")) {
        return u32::from_str_radix(hex, 16).ok().and_then(char::from_u32);
    }
    if let Some(decimal) = entity.strip_prefix('#') {
        return decimal.parse::<u32>().ok().and_then(char::from_u32);
    }
    match entity {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        "nbsp" => Some('\u{00A0}'),
        _ => None,
    }
}

/// 搜索结果的标题（以及可能的作者高亮）把命中词包在 `<em class="keyword">` 里，
/// 还可能带 HTML 实体。只去掉这一种已知高亮标签，正文里真实出现的尖括号不能误删。
fn clean_search_text(raw: &str) -> String {
    let without_emphasis =
        raw.replace("<em class=\"keyword\">", "").replace("</em>", "");
    normalize_title(&decode_html_entities(&without_emphasis))
}

fn valid_bvid(raw: &str) -> bool {
    let raw = raw.trim();
    raw.len() == 12
        && raw.starts_with("BV")
        && raw[2..].bytes().all(|byte| byte.is_ascii_alphanumeric())
}

/// 只有整条消息（忽略首尾空白）就是一个 BV 号时，才把它当成展开选择。
///
/// 候选列表的点击文本直接放 BV 号；不额外加前缀，也明确不识别夹在句子里的 BV。
fn bare_bvid(content: &str) -> Option<&str> {
    let raw = content.trim();
    valid_bvid(raw).then_some(raw)
}

/// B 站封面在 CDN 上的稳定资源路径。
///
/// 搜索接口的 `pic` 是 `//i1.hdslb.com/bfs/...jpg`，稿件接口常给 `http://i0...`，
/// 卡片还可能带 `@...webp` 缩放后缀、分片域名也可能变。只比较 `/bfs/` 起的
/// 路径部分，忽略协议、域名、查询串和 `@` 之后的图片处理参数。
fn bili_cover_key(raw: &str) -> Option<&str> {
    let raw = raw.trim();
    let tail = &raw[raw.find("/bfs/")?..];
    let end = tail.find(['?', '#']).unwrap_or(tail.len());
    let path = &tail[..end];
    let path = path.split('@').next().unwrap_or(path);
    (!path.is_empty()).then_some(path)
}

/// 从一页搜索结果里取出全部可展示的同名候选，保持接口返回顺序。
///
/// 先要求标题精确相等；卡片预览若能和 B 站 CDN 对上，还必须同封面。
/// 当前 QQ 小程序给的 `preview` 是 `qq.ugcimg.cn` 的不透明转存地址，
/// 因而通常无法比封面。结果可能是唯一候选（直接展开），也可能是多个同名候选
/// （发作者列表让用户选）；同一 BV 重复出现只保留第一条。
fn pick_search_candidates(
    card_title: &str,
    card_preview: &str,
    results: &[SearchVideo],
) -> Result<Vec<SearchChoice>, PickMiss> {
    let card_title = normalize_title(card_title);
    if card_title.is_empty() {
        return Err(PickMiss::EmptyTitle);
    }
    let exact: Vec<&SearchVideo> = results
        .iter()
        .filter(|video| {
            video.kind == "video"
                && valid_bvid(&video.bvid)
                && clean_search_text(&video.title) == card_title
        })
        .collect();
    if exact.is_empty() {
        return Err(PickMiss::NoExactMatch);
    }

    let card_cover = bili_cover_key(card_preview);
    let mut seen = HashSet::new();
    let mut choices = Vec::new();
    for video in exact {
        if let Some(cover) = card_cover
            && bili_cover_key(&video.pic) != Some(cover)
        {
            continue;
        }
        let bvid = video.bvid.trim();
        if !seen.insert(bvid) {
            continue;
        }
        let author = clean_search_text(&video.author);
        choices.push(SearchChoice {
            bvid: bvid.to_string(),
            author: if author.is_empty() { UNKNOWN_AUTHOR.to_string() } else { author },
        });
    }
    if choices.is_empty() {
        return Err(if card_cover.is_some() { PickMiss::CoverMismatch } else { PickMiss::NoExactMatch });
    }
    Ok(choices)
}

/// 与 [`cmd_input`] 的 urlencode 口径一致：只放过 unreserved 字符，其余按字节 `%XX`。
fn cmd_attr_encoded_len(raw: &str) -> usize {
    raw.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => 1,
            _ => 3,
        })
        .sum()
}

/// `show` 属性上限 100 字符；按 urlencode 后的长度保守截断，保证作者名再长也能点。
fn fit_choice_label(author: &str) -> String {
    if cmd_attr_encoded_len(author) <= CMD_INPUT_ATTR_LIMIT {
        return author.to_string();
    }
    let ellipsis = '…';
    let budget = CMD_INPUT_ATTR_LIMIT - cmd_attr_encoded_len(&ellipsis.to_string());
    let mut out = String::new();
    let mut used = 0;
    for ch in author.chars() {
        let mut buf = [0u8; 4];
        let encoded = cmd_attr_encoded_len(ch.encode_utf8(&mut buf));
        if used + encoded > budget {
            break;
        }
        used += encoded;
        out.push(ch);
    }
    out.push(ellipsis);
    out
}

/// 多个同名视频的候选列表（Markdown）。
///
/// 每项只有作者名是 `qqbot-cmd-input` 的可点文本，`text` 直接放该稿件的 BV 号；
/// 用户点击后先把 BV 号插进输入框，再按发送才会到达机器人（群聊不支持 `cmd-enter`）。
/// 不保存候选、不设 token 或有效期，旧列表只要稿件还在就能继续点。
fn render_search_choices(choices: &[SearchChoice]) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "## 找到多个同名视频");
    let _ = writeln!(out);
    if choices.len() > SEARCH_CHOICE_LIMIT {
        let _ = writeln!(
            out,
            "同名共 {} 个，先列前 {} 个：",
            choices.len(),
            SEARCH_CHOICE_LIMIT
        );
        let _ = writeln!(out);
    }
    for (index, choice) in choices.iter().take(SEARCH_CHOICE_LIMIT).enumerate() {
        let label = fit_choice_label(&choice.author);
        let _ = writeln!(out, "{}. {}", index + 1, cmd_input(&choice.bvid, &label));
    }
    let _ = write!(out, "\n> 点击作者名，再按发送即可展开对应视频。");
    out
}

/// 中文标点。
///
/// 链接后面经常直接跟中文标点而没有空格（`看这个https://b23.tv/abc，不错`），
/// 只按空白切会把标点和后面的字一起吞进 URL。
fn is_cjk_punct(c: char) -> bool {
    matches!(
        c,
        '，' | '。'
            | '！'
            | '？'
            | '、'
            | '；'
            | '：'
            | '（'
            | '）'
            | '“'
            | '”'
            | '‘'
            | '’'
            | '《'
            | '》'
            | '【'
            | '】'
    )
}

/// 从消息里找出 B 站链接。
///
/// 只认两种域名：短链 `b23.tv/` 与完整域名 `bilibili.com/`。
/// 返回的链接**一定带协议头**，方便直接拿去请求。
pub fn find_link(content: &str) -> Option<String> {
    let host_at = ["b23.tv/", "bilibili.com/"]
        .iter()
        .filter_map(|host| content.find(host))
        .min()?;

    // 往前吃协议头；没有就当作裸域名，自己补 `https://`。
    let start = content[..host_at].rfind("http").unwrap_or(host_at);
    let end = content[start..]
        .find(|c: char| c.is_whitespace() || is_cjk_punct(c))
        .map_or(content.len(), |offset| start + offset);

    let raw = content[start..end].trim_end_matches(['/', '.', ',', ';']);
    if raw.is_empty() {
        return None;
    }
    if raw.starts_with("http") { Some(raw.to_string()) } else { Some(format!("https://{raw}")) }
}

/// 从链接里取 BV 号。
///
/// BV 号固定是 `BV` + 10 位字母数字，后面可能粘着查询参数，所以按长度截断。
pub fn extract_bvid(url: &str) -> Option<String> {
    let at = url.find("BV")?;
    let alnum: String = url[at..]
        .chars()
        .take_while(char::is_ascii_alphanumeric)
        .collect();
    (alnum.len() >= 12).then(|| alnum[..12].to_string())
}

/// 大数按「万 / 亿」缩写。
pub fn format_count(n: i64) -> String {
    if n <= 0 {
        return "0".to_string();
    }
    if n < 10_000 {
        n.to_string()
    } else if n < 100_000_000 {
        format!("{:.1}万", n as f64 / 10_000.0)
    } else {
        format!("{:.1}亿", n as f64 / 100_000_000.0)
    }
}

/// 卡片正文（Markdown）。
///
/// 版式：二级标题 → 封面 → `UP：昵称` → 六个数据分三行（每行左右两个）
/// → 行内链接 → BV 号一行 → 块引用收尾的投稿时间。
///
/// 每一条都是为**手机屏**定的（约定见 `docs/qq-bot-api-v2-protocol.md`
/// 的「Markdown 消息」一节）：手机一行大约只放得下 30 个显示单位（汉字算 2），
/// 超了就会折行，而断点多半落在分隔符上，看着像被截断 —— 所以数据每行只放两个，
/// UP 与时间不合成一行，长 URL 改成行内链接。
pub fn format_card(video: &BiliVideo) -> String {
    let title = sanitize_title(&video.title);
    let mut out = String::new();
    let _ = writeln!(out, "## {title}");

    let cover = https_url(&video.pic);
    if !cover.is_empty() {
        let _ = writeln!(out, "![{title} #320px #180px]({cover})");
    }

    // 空一行：markdown 里单个换行不保证断段。
    out.push('\n');
    let name = video.owner.name.trim();
    if !name.is_empty() {
        let _ = writeln!(out, "UP：{name}");
    }
    // 六个数据每行两个：一行三个是 30 个单位上下，手机上必然折行。
    let stat = &video.stat;
    let _ = writeln!(
        out,
        "播放 {} · 弹幕 {}",
        format_count(stat.view),
        format_count(stat.danmaku)
    );
    let _ = writeln!(
        out,
        "投币 {} · 点赞 {}",
        format_count(stat.coin),
        format_count(stat.like)
    );
    let _ = writeln!(
        out,
        "评论 {} · 分享 {}",
        format_count(stat.reply),
        format_count(stat.share)
    );

    // 正文里不再出现长 URL（它在手机上要占两行）：链接走行内语法，
    // BV 号另起一行，方便直接复制去 App 里搜。
    out.push('\n');
    let _ = writeln!(out, "[在 B 站观看](https://www.bilibili.com/video/{})", video.bvid);
    let _ = writeln!(out, "{}", video.bvid);

    // 投稿时间收在最底下，用块引用压住。
    if video.pubdate > 0 {
        out.push('\n');
        let _ = writeln!(out, "> {}", format_minute(video.pubdate, SHANGHAI_OFFSET));
    }

    // 末尾不留换行：多一个空行没有意义，还会让「最后一行是什么」不好断言。
    if out.ends_with('\n') {
        out.pop();
    }
    out
}

/// 标题里的半角方括号会把 `![标题 …](url)` 提前闭合，整张图就不渲染了。
///
/// 换成全角而不是反斜杠转义：官方文档没写支持 `\[` 转义，而全角在中文标题里
/// 视觉几乎无差别。`*` `_` `~` 不处理 —— 它们顶多让几个字变斜体，弄不坏结构。
fn sanitize_title(raw: &str) -> String {
    raw.trim()
        .chars()
        .map(|c| match c {
            '[' => '［',
            ']' => '］',
            // 标题里真出现换行会把卡片切成两段，压成空格。
            '\n' | '\r' => ' ',
            other => other,
        })
        .collect()
}

/// 封面地址升到 https。
///
/// 接口给的是 `http://`（实测 9 个真实稿件全是），而平台转存发生在 https 会话里，
/// 混合内容被拦的概率不为零；`https://` 变体实测同样 200，改写零成本。
fn https_url(raw: &str) -> String {
    let raw = raw.trim();
    match raw.strip_prefix("http://") {
        Some(rest) => format!("https://{rest}"),
        None => raw.to_string(),
    }
}

/// `YYYY-MM-DD HH:MM`。
///
/// 秒对「什么时候投的稿」没有信息量，还多占手机屏三个字符。
/// `format_datetime` 固定输出 19 个 ASCII 字节，截断安全；格式若变，下面的单测会先炸。
fn format_minute(ts: i64, offset: i64) -> String {
    let mut text = format_datetime(ts, offset);
    text.truncate(16);
    text
}

type CardKey = Arc<(String, String)>;

/// 插件实例内的卡片去重。占位与判重在同一次加锁内完成，网络请求不持锁。
#[derive(Default)]
struct CardHistory {
    keys: HashSet<CardKey>,
    /// 只有已提交的卡片参与按完成时间淘汰，获取稿件时不能提前耗掉五分钟窗口。
    sent: VecDeque<(Instant, CardKey)>,
}

impl CardHistory {
    fn evict_oldest(&mut self) {
        if let Some((_, key)) = self.sent.pop_front() {
            self.keys.remove(&key);
        }
    }

    fn reserve(&mut self, key: &CardKey, now: Instant) -> bool {
        while self.sent.front().is_some_and(|(at, _)| now.duration_since(*at) >= DEDUP_TTL) {
            self.evict_oldest();
        }
        if self.keys.contains(key) {
            return false;
        }
        if self.keys.len() >= DEDUP_MAX_CARDS {
            if self.sent.is_empty() {
                tracing::warn!("B 站卡片在途数已满，跳过本次展开");
                return false;
            }
            self.evict_oldest();
        }
        self.keys.insert(Arc::clone(key))
    }
}

/// 取稿失败或被取消时释放占位；一旦开始发送，只有明确失败才允许立刻重试。
struct CardClaim<'a> {
    history: &'a Mutex<CardHistory>,
    key: CardKey,
    submitted: bool,
}

impl<'a> CardClaim<'a> {
    fn acquire(history: &'a Mutex<CardHistory>, target: String, bvid: &str) -> Option<Self> {
        let key = Arc::new((target, bvid.to_string()));
        if !history.lock().ok()?.reserve(&key, Instant::now()) {
            return None;
        }
        Some(Self { history, key, submitted: false })
    }

    async fn send<T>(mut self, send: impl Future<Output = Result<T, CoreError>>) -> Result<T, CoreError> {
        // 发送中途任务被取消时，平台也可能已经接收。与 DeliveryUnknown 同样保留占位。
        self.submitted = true;
        let result = send.await;
        self.submitted = matches!(result, Ok(_) | Err(CoreError::DeliveryUnknown));
        result
    }
}

impl Drop for CardClaim<'_> {
    fn drop(&mut self) {
        let Ok(mut history) = self.history.lock() else { return };
        if self.submitted {
            history.sent.push_back((Instant::now(), Arc::clone(&self.key)));
        } else {
            history.keys.remove(&self.key);
        }
    }
}

/// 搜索接口的两种结果：正常的一页视频，或者明确的风控。
///
/// 风控单独分出来，是因为只有它值得刷新匿名 Cookie 后再试一次；
/// 超时、解析失败、业务码错误都不能靠重试解决。
enum SearchReply {
    Videos(Vec<SearchVideo>),
    Challenge(String),
}

/// 匿名搜索 Cookie。只留在进程内，不写日志，也不写入数据库。
struct CachedCookie {
    header: String,
    refreshed_at: Instant,
}

/// 只取不需要登录的跟踪 Cookie，丢掉 `Path` / `HttpOnly` 等响应指令。
fn anonymous_cookie_header(headers: &reqwest::header::HeaderMap) -> Option<String> {
    let mut pairs: Vec<(&str, &str)> = Vec::new();
    for value in headers.get_all(SET_COOKIE) {
        let Ok(raw) = value.to_str() else { continue };
        let pair = raw.split(';').next().unwrap_or_default().trim();
        let Some((name, value)) = pair.split_once('=') else { continue };
        let name = name.trim();
        let value = value.trim();
        if !value.is_empty()
            && matches!(name, "buvid3" | "buvid4" | "b_nut")
            && !pairs.iter().any(|(existing, _)| *existing == name)
        {
            pairs.push((name, value));
        }
    }
    if pairs.is_empty() {
        return None;
    }
    Some(
        pairs
            .into_iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("; "),
    )
}

/// B 站插件：链接展开 + 订阅管理。
///
/// `Clone` 是必需的：同一个实例要挂到监听器与两条命令路由上。
#[derive(Clone)]
pub struct BiliPlugin {
    config: BiliConfig,
    http: reqwest::Client,
    seen: Arc<Mutex<CardHistory>>,
    cookies: Arc<Mutex<Option<CachedCookie>>>,
}

impl BiliPlugin {
    pub fn new(config: BiliConfig, http: reqwest::Client) -> Self {
        Self {
            config,
            http,
            seen: Arc::new(Mutex::new(CardHistory::default())),
            cookies: Arc::new(Mutex::new(None)),
        }
    }

    /// `哔哩订阅 <uid>`。
    ///
    /// 与源项目的一处差异：**订阅与退订都要求群管理员**。
    /// 源项目只给订阅加了权限检查，退订谁都能点 —— 那意味着任何人都能
    /// 悄悄拆掉群里其他人配好的订阅。订阅是群级配置，两头都该由管理员管。
    async fn subscribe(&self, ctx: &Ctx) -> Handled {
        if !self.permit(ctx).await {
            return Handled::Consumed;
        }
        let Some(uid) = ctx.arg(0) else {
            let _ = ctx.reply.text("用法：哔哩订阅 <UID>").await;
            return Handled::Consumed;
        };
        if !valid_uid(uid) {
            let _ = ctx.reply.text("UID 必须是纯数字").await;
            return Handled::Consumed;
        }
        let Some(store) = &self.config.store else {
            let _ = ctx.reply.text("未启用持久化，订阅功能不可用").await;
            return Handled::Consumed;
        };

        let name = match self.fetch_up_name(uid).await {
            Ok(name) => name,
            Err(reason) => {
                tracing::warn!(error = %reason, uid, "校验 UID 失败");
                let _ = ctx.reply.text(format!("订阅失败：{reason}")).await;
                return Handled::Consumed;
            }
        };

        let group = ctx.target.id().to_string();
        match store.bili_subscribe(uid, &group, &name).await {
            Ok(true) => {
                let _ = ctx.reply.text(format!("UID: {uid}\n昵称: {name}\n订阅成功~")).await;
            }
            Ok(false) => {
                let _ = ctx.reply.text(format!("UID: {uid}\n昵称: {name}\n本群已经订阅过了")).await;
            }
            Err(err) => {
                tracing::warn!(error = %err, "写入订阅失败");
                let _ = ctx.reply.text("订阅失败：数据库写入出错").await;
            }
        }
        Handled::Consumed
    }

    /// `哔哩退订 <uid>`。
    async fn unsubscribe(&self, ctx: &Ctx) -> Handled {
        if !self.permit(ctx).await {
            return Handled::Consumed;
        }
        let Some(uid) = ctx.arg(0) else {
            let _ = ctx.reply.text("用法：哔哩退订 <UID>").await;
            return Handled::Consumed;
        };
        let Some(store) = &self.config.store else {
            let _ = ctx.reply.text("未启用持久化，订阅功能不可用").await;
            return Handled::Consumed;
        };

        let group = ctx.target.id().to_string();
        match store.bili_unsubscribe(uid, &group).await {
            Ok(true) => {
                let _ = ctx.reply.text(format!("{uid} 退订成功")).await;
            }
            Ok(false) => {
                let _ = ctx.reply.text(format!("{uid} 未订阅")).await;
            }
            Err(err) => {
                tracing::warn!(error = %err, "删除订阅失败");
                let _ = ctx.reply.text("退订失败：数据库写入出错").await;
            }
        }
        Handled::Consumed
    }

    /// 群管理员校验。
    ///
    /// 不通过时**回一条说明**：静默无视会让用户以为机器人没收到命令，
    /// 而实际上他只是没权限。
    async fn permit(&self, ctx: &Ctx) -> bool {
        if !ctx.is_group() {
            let _ = ctx.reply.text("订阅是群功能，请在群里使用").await;
            return false;
        }
        if !ctx.is_admin() {
            let _ = ctx.reply.text("只有群管理员能管理订阅").await;
            return false;
        }
        true
    }

    /// 校验 UID 并取昵称。
    async fn fetch_up_name(&self, uid: &str) -> Result<String, String> {
        let url = format!("{}{uid}", self.config.card_api);
        // 卡片接口要 Referer + Accept，所以自己拼 RequestBuilder 再交给 http::send。
        let res = crate::http::send(
            self.http
                .get(&url)
                .header("Accept", "application/json")
                .header("Referer", "https://space.bilibili.com/"),
        )
        .await
        .map_err(|err| err.to_string())?;
        let body = res.text().await.map_err(|err| FetchError::Body(err).to_string())?;
        let parsed: CardResponse =
            serde_json::from_str(&body).map_err(|err| format!("解析响应失败：{err}"))?;
        if parsed.code != 0 {
            return Err(if parsed.message.is_empty() {
                "该 UID 不存在".to_string()
            } else {
                parsed.message
            });
        }
        let name = parsed
            .data
            .and_then(|d| d.card)
            .map(|c| c.name)
            .unwrap_or_default();
        if name.trim().is_empty() {
            return Err("该 UID 不存在".to_string());
        }
        Ok(name)
    }

    /// 把短链解析成真实地址。
    ///
    /// 必须走 http::send 拿原始 Response —— fetch_text 拿不到重定向后的最终 URL。
    async fn resolve_short(&self, url: &str) -> Result<String, String> {
        let res = crate::http::send(self.http.get(url))
            .await
            .map_err(|err| err.to_string())?;
        Ok(res.url().to_string())
    }

    async fn fetch_video(&self, bvid: &str) -> Result<BiliVideo, String> {
        let url = format!("{}{bvid}", self.config.view_api);
        let res = crate::http::send(self.http.get(&url).header("Accept", "application/json"))
            .await
            .map_err(|err| err.to_string())?;
        let body = res.text().await.map_err(|err| FetchError::Body(err).to_string())?;
        let parsed: BiliResponse =
            serde_json::from_str(&body).map_err(|err| format!("解析响应失败：{err}"))?;
        if parsed.code != 0 {
            return Err(if parsed.message.is_empty() {
                format!("接口返回 code={}", parsed.code)
            } else {
                parsed.message
            });
        }
        parsed.data.ok_or_else(|| "接口没有返回稿件数据".to_string())
    }

    fn cached_cookie(&self) -> Option<String> {
        let cache = self.cookies.lock().ok()?;
        let cookie = cache.as_ref()?;
        (cookie.refreshed_at.elapsed() < COOKIE_TTL).then(|| cookie.header.clone())
    }

    fn remember_cookie(&self, header: String) {
        if let Ok(mut cache) = self.cookies.lock() {
            *cache = Some(CachedCookie { header, refreshed_at: Instant::now() });
        }
    }

    /// 取一次 B 站主页的匿名 Cookie。
    ///
    /// 不能用登录 Cookie：搜索只需要匿名跟踪标记，而登录凭证一旦进配置/日志
    /// 就是把用户账号交出去。这里只从 `Set-Cookie` 取三个已知的匿名名字。
    async fn refresh_cookie(&self) -> Result<String, String> {
        let req = self
            .http
            .get(&self.config.cookie_api)
            .header(USER_AGENT, BROWSER_USER_AGENT)
            .header(ACCEPT, "text/html,application/xhtml+xml");
        let res = http::send(req).await.map_err(|err| format!("刷新匿名 Cookie 失败：{err}"))?;
        let Some(header) = anonymous_cookie_header(res.headers()) else {
            return Err("B 站主页没有返回匿名 Cookie".to_string());
        };
        self.remember_cookie(header.clone());
        Ok(header)
    }

    async fn cookie_header(&self) -> Result<String, String> {
        if let Some(header) = self.cached_cookie() {
            return Ok(header);
        }
        self.refresh_cookie().await
    }

    /// 发一次视频搜索。HTTP 412 与 HTTP 200 但 `code=-412` 都归为风控。
    async fn search_once(&self, keyword: &str, cookie: &str) -> Result<SearchReply, String> {
        let req = self
            .http
            .get(&self.config.search_api)
            .query(&[
                ("search_type", "video"),
                ("keyword", keyword),
                ("page", "1"),
                ("order", SEARCH_ORDER),
                ("page_size", SEARCH_PAGE_SIZE),
            ])
            .header(USER_AGENT, BROWSER_USER_AGENT)
            .header(ACCEPT, "application/json")
            .header(REFERER, SEARCH_REFERER)
            .header(COOKIE, cookie);
        let res = match http::send(req).await {
            Ok(res) => res,
            Err(FetchError::Status(412)) => {
                return Ok(SearchReply::Challenge("HTTP 412".to_string()));
            }
            Err(err) => return Err(err.to_string()),
        };
        let body = res.text().await.map_err(|err| FetchError::Body(err).to_string())?;
        let parsed: SearchResponse =
            serde_json::from_str(&body).map_err(|err| format!("解析响应失败：{err}"))?;
        if parsed.code != 0 {
            let reason = if parsed.message.is_empty() {
                format!("接口返回 code={}", parsed.code)
            } else {
                parsed.message
            };
            if parsed.code == -412 {
                return Ok(SearchReply::Challenge(reason));
            }
            return Err(reason);
        }
        Ok(SearchReply::Videos(parsed.data.and_then(|data| data.result).unwrap_or_default()))
    }

    async fn search_videos(&self, keyword: &str) -> Result<Vec<SearchVideo>, String> {
        let cookie = self.cookie_header().await?;
        match self.search_once(keyword, &cookie).await? {
            SearchReply::Videos(videos) => Ok(videos),
            SearchReply::Challenge(reason) => {
                tracing::info!(%reason, "B 站搜索触发风控，刷新匿名 Cookie 后重试一次");
                let cookie = self.refresh_cookie().await?;
                match self.search_once(keyword, &cookie).await? {
                    SearchReply::Videos(videos) => Ok(videos),
                    SearchReply::Challenge(reason) => Err(format!("搜索仍被风控：{reason}")),
                }
            }
        }
    }

    async fn search_card_candidates(&self, card: &CardExpectation) -> Result<Vec<SearchChoice>, String> {
        let results = self.search_videos(&card.title).await?;
        pick_search_candidates(&card.title, &card.preview, &results)
            .map_err(|miss| miss.reason().to_string())
    }

    /// 展开已经确定的 BV。`card` 是搜索卡片时保留的反查条件；用户直接发纯 BV
    /// 或从候选列表点选时没有它，只能以稿件接口返回的当前信息为准。
    async fn expand_video(
        &self,
        ctx: &Ctx,
        bvid: &str,
        card: Option<&CardExpectation>,
    ) -> Handled {
        let Some(claim) = CardClaim::acquire(&self.seen, ctx.target.key(), bvid) else {
            tracing::debug!(bvid, "跳过重复或超出容量的 B 站卡片");
            return Handled::Consumed;
        };

        let video = match self.fetch_video(bvid).await {
            Ok(video) => video,
            Err(reason) => {
                tracing::warn!(error = %reason, bvid, "获取稿件信息失败");
                return Handled::Next;
            }
        };
        if let Some(card) = card && !card.matches_video(&video) {
            tracing::warn!(bvid, "B 站小程序卡片搜索到的稿件与卡片不一致，跳过展开");
            return Handled::Next;
        }

        // 一条 markdown 消息搞定：封面是正文里的一行，平台转存失败也不会
        // 影响标题/数据/链接（`force_verify_image_resource` 默认 false），
        // 所以这里**不做**兜底重发 —— 与其它 markdown 插件一致。
        let md = format_card(&video);
        if let Err(err) = claim.send(ctx.reply.markdown(md)).await {
            tracing::warn!(error = %err, hint = err.hint().unwrap_or("-"), "B 站卡片发送失败");
        }
        Handled::Consumed
    }

}

#[async_trait]
impl Handler for BiliPlugin {
    async fn handle(&self, ctx: &Ctx) -> Handled {
        match ctx.content().split_whitespace().next().unwrap_or_default() {
            "哔哩订阅" => return self.subscribe(ctx).await,
            "哔哩退订" => return self.unsubscribe(ctx).await,
            _ => {}
        }

        // 同名候选列表的点击会把这个 BV 号直接填进输入框。只有**整条消息**恰好
        // 是一个合法 BV 号才展开，避免把正文里顺手提到 BV 号的聊天也当成选择。
        // 选择完全无状态：不查缓存、不绑会话，旧列表或手动输入同一个 BV 等价。
        if let Some(bvid) = bare_bvid(ctx.content()) {
            return self.expand_video(ctx, bvid, None).await;
        }

        // 有现成链接（正文链接或图文分享的 `jump_url`）时走原路径。只有完全没有
        // 链接时，才看顶层 B 站小程序卡片：它不带 `jump_url`，但还有标题/来源可反查。
        let link =
            find_link(ctx.content()).or_else(|| ctx.message.ark_jump_url().and_then(find_link));
        let card;
        let bvid = if let Some(link) = link {
            // 短链要先跟一次重定向才知道指向哪。
            let resolved = if link.contains("b23.tv") {
                match self.resolve_short(&link).await {
                    Ok(url) => url,
                    Err(reason) => {
                        tracing::warn!(error = %reason, "B 站短链解析失败");
                        return Handled::Next;
                    }
                }
            } else {
                link
            };

            // 不是视频（动态 / 专栏）就交给后面的插件 —— C2 还没做，
            // 这里返回 Next 而不是 Consumed，免得把链接消息吞掉却不回应。
            let Some(bvid) = extract_bvid(&resolved) else {
                return Handled::Next;
            };
            card = None;
            bvid
        } else if let Some(expectation) = CardExpectation::from_message(&ctx.message) {
            match self.search_card_candidates(&expectation).await {
                Ok(choices) => match choices.as_slice() {
                    [only] => {
                        card = Some(expectation);
                        only.bvid.clone()
                    }
                    [] => {
                        tracing::warn!("B 站小程序卡片搜索没有可展示的同名候选");
                        return Handled::Next;
                    }
                    _ => {
                        let count = choices.len();
                        let md = render_search_choices(&choices);
                        if let Err(err) = ctx.reply.markdown(md).await {
                            tracing::warn!(
                                error = %err,
                                hint = err.hint().unwrap_or("-"),
                                "B 站同名候选列表发送失败"
                            );
                        } else {
                            tracing::info!(count, "B 站小程序卡片有多个同名候选，已发送作者列表");
                        }
                        return Handled::Consumed;
                    }
                },
                Err(reason) => {
                    tracing::warn!(error = %reason, "B 站小程序卡片搜索未命中");
                    return Handled::Next;
                }
            }
        } else {
            return Handled::Next;
        };

        self.expand_video(ctx, &bvid, card.as_ref()).await
    }

    fn name(&self) -> &'static str {
        "B 站卡片"
    }
}

#[cfg(test)]
mod tests {
    use reqwest::header::{HeaderMap, HeaderValue};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[tokio::test]
    async fn dedup_handles_interleaved_links_and_does_not_cross_groups() {
        let seen = Mutex::new(CardHistory::default());
        let claim = |group: &str, video: &str| CardClaim::acquire(&seen, group.to_string(), video);
        let first = claim("G1", "A").unwrap();
        assert!(claim("G1", "A").is_none(), "并发触发不能重复取稿");
        first.send(async { Ok(()) }).await.unwrap();
        claim("G1", "B").unwrap().send(async { Ok(()) }).await.unwrap();
        assert!(claim("G1", "A").is_none());
        assert!(claim("G1", "A").is_none(), "重复触发不能清掉原来的占位");
        assert!(claim("G2", "A").is_some());
        seen.lock().unwrap().sent.front_mut().unwrap().0 = Instant::now() - DEDUP_TTL;
        assert!(claim("G1", "A").is_some());
        assert!(claim("G1", "B").is_none());
    }

    #[tokio::test]
    async fn dedup_allows_retry_only_after_definite_failure() {
        let seen = Mutex::new(CardHistory::default());
        let claim = || CardClaim::acquire(&seen, "G".into(), "A");
        drop(claim().unwrap()); // 取稿失败，在发起发送之前退出。
        let failed = claim().unwrap().send(async { Err::<(), _>(CoreError::QuotaExceeded) }).await;
        assert!(failed.is_err());
        let unknown = claim().unwrap().send(async { Err::<(), _>(CoreError::DeliveryUnknown) }).await;
        assert!(unknown.is_err());
        assert!(claim().is_none(), "结果未知时重复发送可能刷屏");
    }

    #[test]
    fn dedup_capacity_never_evicts_inflight_cards() {
        let mut history = CardHistory::default();
        let key = |n: usize| Arc::new(("G".to_string(), n.to_string()));
        let now = Instant::now();
        for i in 0..DEDUP_MAX_CARDS {
            assert!(history.reserve(&key(i), now));
        }
        assert!(!history.reserve(&key(DEDUP_MAX_CARDS), now));
        history.sent.push_back((now, key(1)));
        assert!(history.reserve(&key(DEDUP_MAX_CARDS), now));
        assert!(history.keys.contains(&key(0)));
        assert!(!history.keys.contains(&key(1)));
        assert_eq!(history.keys.len(), DEDUP_MAX_CARDS);
    }

    #[test]
    fn uid_must_be_pure_digits() {
        assert!(valid_uid("703007996"));
        assert!(valid_uid("1"));
        for bad in ["", "abc", "123abc", "-1", "12 34", "123456789012345678901"] {
            assert!(!valid_uid(bad), "不该接受：{bad}");
        }
    }

    /// 两种链接写法都认（裸域名补协议头），链接后面紧跟中文标点也要截干净。
    #[test]
    fn finds_links_and_stops_at_chinese_punctuation() {
        assert_eq!(find_link("看看这个"), None);
        assert_eq!(
            find_link("https://www.bilibili.com/video/BV1mokxBtEZh").as_deref(),
            Some("https://www.bilibili.com/video/BV1mokxBtEZh")
        );
        assert_eq!(find_link("https://b23.tv/abc123").as_deref(), Some("https://b23.tv/abc123"));
        // 裸域名要补协议头。
        assert_eq!(find_link("b23.tv/abc").as_deref(), Some("https://b23.tv/abc"));

        // 链接后面直接跟中文标点、没有空格 —— 很常见的粘贴形式。
        assert_eq!(
            find_link("看这个https://b23.tv/abc123，挺有意思").as_deref(),
            Some("https://b23.tv/abc123")
        );
        assert_eq!(
            find_link("https://b23.tv/abc123。").as_deref(),
            Some("https://b23.tv/abc123")
        );
    }

    #[test]
    fn extracts_the_bvid_and_tolerates_query_params() {
        assert_eq!(
            extract_bvid("https://www.bilibili.com/video/BV1mokxBtEZh").as_deref(),
            Some("BV1mokxBtEZh")
        );
        assert_eq!(
            extract_bvid("https://www.bilibili.com/video/BV1mokxBtEZh?p=2&t=3").as_deref(),
            Some("BV1mokxBtEZh")
        );
        assert_eq!(extract_bvid("https://www.bilibili.com/read/cv19282068"), None);
        assert_eq!(extract_bvid("https://t.bilibili.com/1151722276789420041"), None);
    }

    #[test]
    fn a_choice_accepts_only_a_whole_message_that_is_one_bv() {
        let bvid = "BV1mokxBtEZh";
        assert_eq!(bare_bvid(bvid), Some(bvid));
        assert_eq!(bare_bvid("  BV1mokxBtEZh\n"), Some(bvid), "首尾空白由输入框带入时可忽略");
        assert_eq!(bare_bvid("哔哩选择 BV1mokxBtEZh"), None, "点击文本没有额外前缀");
        assert_eq!(bare_bvid("看看 BV1mokxBtEZh"), None, "普通聊天里提到的 BV 不触发");
        assert_eq!(bare_bvid("BV1mokxBtEZh 谢谢"), None);
        assert_eq!(bare_bvid("https://www.bilibili.com/video/BV1mokxBtEZh"), None);
    }

    #[test]
    fn cleans_search_emphasis_and_html_entities_once() {
        assert_eq!(normalize_title("  目标\u{3000}标题\n第二行 "), "目标 标题 第二行");
        assert_eq!(
            clean_search_text(r#"<em class="keyword">量子</em> &amp; 猫 &lt;3"#),
            "量子 & 猫 <3"
        );
        assert_eq!(clean_search_text("A &amp;lt; B"), "A &lt; B", "实体只能解一层");
        assert_eq!(decode_html_entities("&#x4E2D;&#25991;&quot;"), "中文\"");
        assert_eq!(clean_search_text("保留 <不是高亮> 标签"), "保留 <不是高亮> 标签");
    }

    #[test]
    fn cover_keys_ignore_host_scheme_and_size_suffix() {
        assert_eq!(
            bili_cover_key("http://i0.hdslb.com/bfs/archive/abc.jpg@672w_378h_1c.webp?x=1"),
            Some("/bfs/archive/abc.jpg")
        );
        assert_eq!(
            bili_cover_key("//i1.hdslb.com/bfs/archive/abc.jpg"),
            Some("/bfs/archive/abc.jpg")
        );
        assert_eq!(bili_cover_key("https://qq.ugcimg.cn/v1/token"), None);
    }

    fn search_video(kind: &str, bvid: &str, title: &str, pic: &str) -> SearchVideo {
        SearchVideo {
            kind: kind.to_string(),
            author: "测试作者".to_string(),
            bvid: bvid.to_string(),
            title: title.to_string(),
            pic: pic.to_string(),
        }
    }

    fn test_bvid(n: u32) -> String {
        format!("BV1{n:09}")
    }

    #[test]
    fn picks_exact_title_instead_of_the_first_fuzzy_result() {
        let fuzzy = test_bvid(1);
        let exact = test_bvid(2);
        let results = vec![
            search_video("video", &fuzzy, "这个结果并不精确", "//i0.hdslb.com/bfs/archive/a.jpg"),
            search_video(
                "video",
                &exact,
                r#"目标<em class="keyword">标题</em>"#,
                "//i0.hdslb.com/bfs/archive/b.jpg",
            ),
        ];
        assert_eq!(
            pick_search_candidates("目标标题", "https://qq.ugcimg.cn/v1/token", &results),
            Ok(vec![SearchChoice { bvid: exact, author: "测试作者".into() }])
        );
        assert_eq!(
            pick_search_candidates("完全不存在的标题", "https://qq.ugcimg.cn/v1/token", &results),
            Err(PickMiss::NoExactMatch)
        );
        assert_eq!(pick_search_candidates("   ", "", &results), Err(PickMiss::EmptyTitle));

        let non_video = vec![search_video(
            "article",
            &test_bvid(3),
            "目标标题",
            "//i0.hdslb.com/bfs/archive/c.jpg",
        )];
        assert_eq!(
            pick_search_candidates("目标标题", "https://qq.ugcimg.cn/v1/token", &non_video),
            Err(PickMiss::NoExactMatch)
        );
        let invalid_bvid =
            vec![search_video("video", "BV123", "目标标题", "//i0.hdslb.com/bfs/archive/d.jpg")];
        assert_eq!(
            pick_search_candidates("目标标题", "https://qq.ugcimg.cn/v1/token", &invalid_bvid),
            Err(PickMiss::NoExactMatch)
        );
    }

    #[test]
    fn multiple_exact_titles_become_choices_after_comparable_cover_filtering() {
        let first = test_bvid(10);
        let second = test_bvid(11);
        let mut first_video = search_video(
            "video",
            &first,
            "同名视频",
            "//i0.hdslb.com/bfs/archive/a.jpg@100w.webp",
        );
        first_video.author = "作者甲".into();
        let mut second_video = search_video(
            "video",
            &second,
            r#"同名<em class="keyword">视频</em>"#,
            "//i1.hdslb.com/bfs/archive/b.jpg",
        );
        second_video.author = "作者乙".into();
        let results = vec![first_video, second_video];
        assert_eq!(
            pick_search_candidates("同名视频", "https://i2.hdslb.com/bfs/archive/b.jpg?x=1", &results),
            Ok(vec![SearchChoice { bvid: second.clone(), author: "作者乙".into() }]),
            "能比封面时只剩唯一个同名稿件，仍走原路径"
        );
        assert_eq!(
            pick_search_candidates("同名视频", "https://qq.ugcimg.cn/v1/token", &results),
            Ok(vec![
                SearchChoice { bvid: first.clone(), author: "作者甲".into() },
                SearchChoice { bvid: second.clone(), author: "作者乙".into() },
            ]),
            "QQ 的转存预览图不能比封面，按搜索顺序保留每个同名候选供用户选择"
        );
        assert_eq!(
            pick_search_candidates(
                "同名视频",
                "https://i2.hdslb.com/bfs/archive/other.jpg",
                &results
            ),
            Err(PickMiss::CoverMismatch)
        );

        let single = vec![search_video(
            "video",
            &first,
            "同名视频",
            "//i0.hdslb.com/bfs/archive/a.jpg",
        )];
        assert_eq!(
            pick_search_candidates(
                "同名视频",
                "https://i0.hdslb.com/bfs/archive/other.jpg",
                &single
            ),
            Err(PickMiss::CoverMismatch),
            "卡片封面能比较且不一致时，哪怕只有一个同名结果也不能接受"
        );
    }

    #[test]
    fn choices_are_deduplicated_by_bvid_and_clean_the_author_name() {
        let first = test_bvid(20);
        let second = test_bvid(21);
        let mut first_video = search_video("video", &first, "同名视频", "//i0.hdslb.com/a.jpg");
        first_video.author = r#"<em class="keyword">作者</em>甲 &amp; 朋友"#.into();
        let mut second_video = search_video("video", &second, "同名视频", "//i0.hdslb.com/b.jpg");
        second_video.author = "  \u{3000} ".into();
        let results = vec![first_video.clone(), first_video, second_video];

        assert_eq!(
            pick_search_candidates("同名视频", "https://qq.ugcimg.cn/v1/token", &results),
            Ok(vec![
                SearchChoice { bvid: first, author: "作者甲 & 朋友".into() },
                SearchChoice { bvid: second, author: UNKNOWN_AUTHOR.into() },
            ])
        );
    }

    #[test]
    fn choice_list_puts_only_a_bv_number_in_each_clickable_text() {
        let first = test_bvid(30);
        let second = test_bvid(31);
        let choices = vec![
            SearchChoice { bvid: first.clone(), author: "作者甲".into() },
            SearchChoice { bvid: second.clone(), author: "作者乙".into() },
        ];
        let want = format!(
            "## 找到多个同名视频\n\n1. {}\n2. {}\n\n> 点击作者名，再按发送即可展开对应视频。",
            cmd_input(&first, "作者甲"),
            cmd_input(&second, "作者乙")
        );
        let md = render_search_choices(&choices);
        assert_eq!(md, want);
        assert_eq!(md.matches("<qqbot-cmd-input ").count(), 2);
        assert!(md.contains(&format!("text=\"{first}\"")), "{md}");
        assert!(md.contains(&format!("text=\"{second}\"")), "{md}");
        assert!(!md.contains("哔哩选择"), "点击文本里只放纯 BV 号: {md}");
    }

    #[test]
    fn choice_list_is_capped_and_long_author_labels_still_fit_the_attribute() {
        let choices: Vec<SearchChoice> = (1..=12)
            .map(|n| SearchChoice {
                bvid: test_bvid(n + 40),
                author: format!("作者{n}"),
            })
            .collect();
        let md = render_search_choices(&choices);
        assert!(md.contains("同名共 12 个，先列前 10 个："), "{md}");
        assert_eq!(md.matches("<qqbot-cmd-input ").count(), SEARCH_CHOICE_LIMIT);
        assert!(!md.contains(&test_bvid(51)), "第 11 条不应出现在列表里: {md}");
        assert!(!md.contains(&test_bvid(52)), "第 12 条不应出现在列表里: {md}");

        let long_author = "很长的作者名".repeat(20);
        let label = fit_choice_label(&long_author);
        assert!(label.ends_with('…'), "{label}");
        assert!(cmd_attr_encoded_len(&label) <= CMD_INPUT_ATTR_LIMIT, "{label}");
        assert!(long_author.starts_with(label.strip_suffix('…').unwrap()));
        let md = render_search_choices(&[SearchChoice {
            bvid: test_bvid(60),
            author: long_author,
        }]);
        assert!(md.contains(&cmd_input(&test_bvid(60), &label)), "{md}");
    }

    #[test]
    fn only_bilibili_miniapp_cards_enter_the_search_fallback() {
        let ev = |raw: &str| -> qqbot_api::MessageEvent { serde_json::from_str(raw).unwrap() };
        let miniapp = ev(
            r#"{"id":"M1","message_type":3,"ark_data":{"ark_type":"miniapp","fields":{
                 "title":" 目标\u3000标题 ","preview":"https://qq.ugcimg.cn/v1/token",
                 "source":"哔哩哔哩","source_logo":"https://x/logo.png"}}}"#,
        );
        assert_eq!(
            CardExpectation::from_message(&miniapp),
            Some(CardExpectation {
                title: "目标 标题".into(),
                preview: "https://qq.ugcimg.cn/v1/token".into(),
            })
        );

        let tuwen = ev(
            r#"{"id":"M2","message_type":3,"ark_data":{"ark_type":"tuwen","fields":{
                 "title":"目标标题","source":"哔哩哔哩","jump_url":"https://b23.tv/abc"}}}"#,
        );
        assert_eq!(CardExpectation::from_message(&tuwen), None, "有链接的图文卡片仍走旧路径");

        let other_source = ev(
            r#"{"id":"M3","message_type":3,"ark_data":{"ark_type":"miniapp","fields":{
                 "title":"目标标题","preview":"https://x/y","source":"不是 B 站"}}}"#,
        );
        assert_eq!(CardExpectation::from_message(&other_source), None);
        let ascii_source = ev(
            r#"{"id":"M4","message_type":3,"ark_data":{"ark_type":"miniapp","fields":{
                 "title":"目标标题","preview":"https://x/y","source":"BILIBILI"}}}"#,
        );
        assert!(CardExpectation::from_message(&ascii_source).is_some());

        let nested = ev(
            r#"{"id":"M5","msg_elements":[{"message_type":3,"ark_data":{"ark_type":"miniapp","fields":{
                 "title":"目标标题","preview":"https://x/y","source":"哔哩哔哩"}}}]}"#,
        );
        assert_eq!(
            CardExpectation::from_message(&nested),
            None,
            "引用或聊天记录里的卡片不能当成当前消息展开"
        );
    }

    #[test]
    fn final_view_must_match_the_card_title_and_comparable_cover() {
        let card =
            CardExpectation { title: "目标 标题".into(), preview: "https://qq.ugcimg.cn/v1/token".into() };
        let mut video = sample();
        video.title = " 目标\u{3000}标题 ".into();
        assert!(card.matches_video(&video));
        video.title = "另一个稿件".into();
        assert!(!card.matches_video(&video));

        let comparable = CardExpectation {
            title: "标题".into(),
            preview: "http://i9.hdslb.com/bfs/archive/abc.jpg@320w.webp?x=1".into(),
        };
        let mut video = sample();
        assert!(comparable.matches_video(&video));
        video.pic = "https://i0.hdslb.com/bfs/archive/other.jpg".into();
        assert!(!comparable.matches_video(&video));
    }

    #[test]
    fn anonymous_cookie_header_keeps_only_tracking_cookies() {
        let mut headers = HeaderMap::new();
        headers.append(SET_COOKIE, HeaderValue::from_static("buvid3=abc; Path=/; HttpOnly"));
        headers.append(SET_COOKIE, HeaderValue::from_static("b_nut=123; Path=/"));
        headers.append(SET_COOKIE, HeaderValue::from_static("SESSDATA=secret; Path=/"));
        assert_eq!(
            anonymous_cookie_header(&headers).as_deref(),
            Some("buvid3=abc; b_nut=123"),
            "不能把登录 Cookie 或响应指令塞进请求头"
        );
        assert_eq!(anonymous_cookie_header(&HeaderMap::new()), None);
    }

    fn mock_response(status: &str, headers: &[(&str, &str)], body: &str) -> Vec<u8> {
        let mut raw = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n",
            body.len()
        );
        for (name, value) in headers {
            raw.push_str(&format!("{name}: {value}\r\n"));
        }
        raw.push_str("\r\n");
        raw.push_str(body);
        raw.into_bytes()
    }

    /// 按顺序回放脚本响应，并返回客户端实际发出的请求头（用于核对 Cookie 刷新）。
    async fn scripted_server(
        replies: Vec<Vec<u8>>,
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("绑定回环端口");
        let addr = listener.local_addr().expect("取本地地址");
        let handle = tokio::spawn(async move {
            let mut requests = Vec::with_capacity(replies.len());
            for reply in replies {
                let (mut socket, _) = listener.accept().await.expect("接受连接");
                let mut head = Vec::new();
                let mut buf = [0u8; 2048];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match tokio::time::timeout(Duration::from_secs(5), socket.read(&mut buf)).await {
                        Ok(Ok(0)) | Err(_) => break,
                        Ok(Ok(n)) => head.extend_from_slice(&buf[..n]),
                        Ok(Err(err)) => panic!("读请求失败：{err}"),
                    }
                }
                requests.push(String::from_utf8_lossy(&head).into_owned());
                socket.write_all(&reply).await.expect("写响应");
                socket.flush().await.expect("刷响应");
            }
            requests
        });
        (format!("http://{addr}"), handle)
    }

    fn search_test_plugin(base: &str) -> BiliPlugin {
        let config = BiliConfig {
            search_api: format!("{base}/search"),
            cookie_api: format!("{base}/"),
            ..BiliConfig::default()
        };
        BiliPlugin::new(config, http::build_client().expect("构建测试客户端"))
    }

    #[tokio::test]
    async fn search_412_refreshes_anonymous_cookie_and_retries_once() {
        let bvid = test_bvid(7);
        let body = serde_json::json!({
            "code": 0,
            "message": "OK",
            "data": {"result": [{
                "type": "video",
                "bvid": bvid,
                "title": "目标<em class=\"keyword\">标题</em>",
                "pic": "//i0.hdslb.com/bfs/archive/a.jpg"
            }]}
        })
        .to_string();
        let replies = vec![
            mock_response(
                "200 OK",
                &[("Set-Cookie", "buvid3=first; Path=/"), ("Set-Cookie", "b_nut=1; Path=/")],
                "home",
            ),
            mock_response("412 Precondition Failed", &[], r#"{"code":-412}"#),
            mock_response(
                "200 OK",
                &[("Set-Cookie", "buvid3=second; Path=/"), ("Set-Cookie", "b_nut=2; Path=/")],
                "home",
            ),
            mock_response("200 OK", &[], &body),
        ];
        let (base, server) = scripted_server(replies).await;
        let plugin = search_test_plugin(&base);

        let results = plugin.search_videos("目标标题").await.expect("412 后刷新 Cookie 应重试成功");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].bvid, bvid);

        let requests = server.await.expect("mock 服务器任务不应 panic");
        assert_eq!(requests.len(), 4);
        assert!(requests[0].starts_with("GET / "));
        assert!(requests[1].starts_with("GET /search?"));
        assert!(requests[1].to_ascii_lowercase().contains("buvid3=first"));
        assert!(requests[1].contains("order=pubdate"), "{}", requests[1]);
        assert!(requests[1].contains("page_size=50"), "{}", requests[1]);
        assert!(requests[2].starts_with("GET / "));
        assert!(requests[3].to_ascii_lowercase().contains("buvid3=second"));
        assert!(requests[3].contains("order=pubdate"), "{}", requests[3]);
        assert!(requests[3].contains("page_size=50"), "{}", requests[3]);
    }

    #[tokio::test]
    async fn search_gives_up_after_the_second_challenge() {
        let replies = vec![
            mock_response("200 OK", &[("Set-Cookie", "buvid3=first; Path=/")], "home"),
            mock_response(
                "200 OK",
                &[],
                r#"{"code":-412,"message":"request was banned"}"#,
            ),
            mock_response("200 OK", &[("Set-Cookie", "buvid3=second; Path=/")], "home"),
            mock_response("412 Precondition Failed", &[], r#"{"code":-412}"#),
        ];
        let (base, server) = scripted_server(replies).await;
        let plugin = search_test_plugin(&base);

        let err = plugin.search_videos("目标标题").await.expect_err("第二次风控必须放弃");
        assert!(err.contains("搜索仍被风控"), "{err}");
        let requests = server.await.expect("mock 服务器任务不应 panic");
        assert_eq!(requests.len(), 4, "只能重试一次，不能形成循环");
    }

    #[test]
    fn formats_counts_with_units() {
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(-5), "0", "负数不该显示成负的播放量");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(9_999), "9999");
        assert_eq!(format_count(12_345), "1.2万");
        assert_eq!(format_count(123_456_789), "1.2亿");
    }

    /// 1700000000 = 2023-11-14 22:13:20 UTC，+8 小时即上海时区的次日清晨。
    fn sample() -> BiliVideo {
        BiliVideo {
            bvid: "BV1mokxBtEZh".into(),
            aid: 115914909417877,
            title: "标题".into(),
            pic: "https://i0.hdslb.com/bfs/archive/abc.jpg".into(),
            pubdate: 1_700_000_000,
            owner: BiliOwner { name: "UP主".into() },
            stat: BiliStat { view: 12_345, danmaku: 67, coin: 8, like: 9, reply: 10, share: 11 },
        }
    }

    #[test]
    fn renders_the_card_as_markdown() {
        assert_eq!(
            format_card(&sample()),
            "## 标题\n\
             ![标题 #320px #180px](https://i0.hdslb.com/bfs/archive/abc.jpg)\n\
             \n\
             UP：UP主\n\
             播放 1.2万 · 弹幕 67\n\
             投币 8 · 点赞 9\n\
             评论 10 · 分享 11\n\
             \n\
             [在 B 站观看](https://www.bilibili.com/video/BV1mokxBtEZh)\n\
             BV1mokxBtEZh\n\
             \n\
             > 2023-11-15 06:13"
        );
    }

    #[test]
    fn rewrites_the_http_cover_to_https() {
        // 接口给的封面是 http://（实测 9 个真实稿件全是），必须升到 https。
        let mut video = sample();
        video.pic = "http://i1.hdslb.com/bfs/archive/x.jpg".into();
        assert!(format_card(&video).contains("(https://i1.hdslb.com/bfs/archive/x.jpg)"));
        // 已经是 https 的不能被降级成 http。
        video.pic = "https://i1.hdslb.com/x.jpg".into();
        assert!(format_card(&video).contains("(https://i1.hdslb.com/x.jpg)"));
    }

    #[test]
    fn omits_the_image_line_when_the_cover_is_missing() {
        let mut video = sample();
        video.pic = "  ".into();
        let text = format_card(&video);
        assert!(!text.contains("!["), "{text}");
        assert!(text.starts_with("## 标题\n\nUP："), "{text}");
    }

    #[test]
    fn brackets_in_the_title_cannot_break_the_image_line() {
        // `[教程] xxx` 里的 `]` 会把 `![标题 …](url)` 提前闭合，图片就不渲染了。
        let mut video = sample();
        video.title = "[教程] 如何 [白嫖]".into();
        let text = format_card(&video);
        assert!(text.contains("## ［教程］ 如何 ［白嫖］"), "{text}");
        assert!(text.contains("![［教程］ 如何 ［白嫖］ #320px #180px]("), "{text}");
    }

    #[test]
    fn drops_the_time_when_pubdate_is_unknown() {
        let mut video = sample();
        video.pubdate = 0;
        let text = format_card(&video);
        assert!(text.contains("UP：UP主\n"), "{text}");
        // pubdate 为 0 时不该打出一个 1970 年的时间，也不该留下空的块引用。
        assert!(!text.contains("1970"), "{text}");
        assert!(!text.contains("> "), "{text}");
    }

}
