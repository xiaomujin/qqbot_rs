use std::borrow::Cow;

use serde::Deserialize;

use crate::message::Target;

/// 「引用消息」在 `msg_elements[].message_type` 里的取值（**实测值，官方文档没写**）。
///
/// 回复一条消息时，事件里会多出一个 `message_type = 103` 的 `msg_elements` 元素：
/// 被引用消息的正文与附件都在它里面，同时 `message_scene.ext` 多出 `ref_msg_idx`。
/// 这是「回复收录」能成立的唯一依据 —— 早先基于非回复消息得出的
/// 「引用内容不在事件里」是错的。
pub const QUOTED_MESSAGE_TYPE: i32 = 103;

/// 用户对象。
///
/// 所有字段都可缺省：不同事件场景下官方只会填充其中一部分
/// （群聊填 `member_openid`，单聊填 `user_openid`）。
#[derive(Debug, Clone, Default, Deserialize)]
pub struct User {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub bot: bool,
    /// 这条提及是否指**本机器人**（实测：只有机器人自己被 @ 时为 `true`）。
    ///
    /// 机器人 openid 是按群下发的，事先无从得知，所以这是判断「是否被 @」的
    /// **唯一**可靠依据 —— 不要拿 openid 去比。文档没写这个字段，类型里不声明
    /// 就会被反序列化静默丢掉。
    #[serde(default)]
    pub is_you: bool,
    #[serde(default)]
    pub union_openid: Option<String>,
    #[serde(default)]
    pub union_user_account: Option<String>,
    /// 单聊场景的用户标识。
    #[serde(default)]
    pub user_openid: Option<String>,
    /// 群聊场景的群成员标识。
    #[serde(default)]
    pub member_openid: Option<String>,
    /// `member` / `admin` / `owner`。
    #[serde(default)]
    pub member_role: Option<String>,
}

/// 消息场景上下文。
#[derive(Debug, Clone, Default, Deserialize)]
pub struct MessageScene {
    #[serde(default)]
    pub source: Option<String>,
    /// `key=value` 形式，常见键：`msg_idx`、`ref_msg_idx`、`auth_token`。
    #[serde(default)]
    pub ext: Vec<String>,
}

/// 消息附件。
#[derive(Debug, Clone, Default, Deserialize)]
pub struct MessageAttachment {
    /// 实测存在但文档未写；目前观察到为空串。
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
    #[serde(default)]
    pub size: Option<u64>,
    #[serde(default)]
    pub content_type: Option<String>,
    #[serde(default)]
    pub voice_wav_url: Option<String>,
    #[serde(default)]
    pub asr_refer_text: Option<String>,
}

impl MessageAttachment {
    /// 能下载的 url：字段缺失与空串都算「没有」。
    ///
    /// 协议允许附件没有 url（实测引用元素里就有 `"url":""`），而空地址必定下载失败。
    /// 「空 url 不算数」这条规则放在字段旁边，收录路径按需取用 ——
    /// 返回 `Option<&str>` 而不是 `bool`，是为了让调用方**结构性地**拿不到那个空串。
    pub fn usable_url(&self) -> Option<&str> {
        self.url.as_deref().filter(|u| !u.is_empty())
    }
}

/// 结构化卡片数据。
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ArkData {
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub ark_type: Option<String>,
    #[serde(default)]
    pub ark_name: Option<String>,
    #[serde(default)]
    pub fields: Option<serde_json::Value>,
}

/// 顶层结构化卡片的只读视图。
///
/// 字段名是协议知识，留在事件模型里；插件只读取这里暴露的值，不再自己
/// 从 `serde_json::Value` 里摸。只有 `ark_data` 在消息顶层时才返回 ——
/// 引用、聊天记录里的卡片不属于当前这条消息，不能被顺手展开。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArkCard<'a> {
    /// 卡片类型，如 `miniapp` / `tuwen`。
    pub ark_type: Option<&'a str>,
    /// 卡片标题。小程序卡片没有链接时，标题是唯一可用于反查的文本。
    pub title: Option<&'a str>,
    /// 来源名称，如 `哔哩哔哩`。
    pub source: Option<&'a str>,
    /// 预览图地址。QQ 小程序卡片给的是转存后的地址，不一定是上游 CDN。
    pub preview: Option<&'a str>,
    /// 可跳转卡片带的真实地址；小程序卡片通常没有。
    pub jump_url: Option<&'a str>,
}

/// 消息元素（支持递归嵌套）。
#[derive(Debug, Clone, Default, Deserialize)]
pub struct MsgElement {
    #[serde(default)]
    pub msg_idx: Option<String>,
    #[serde(default)]
    pub author: Option<User>,
    #[serde(default)]
    pub message_type: Option<i32>,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub attachments: Vec<MessageAttachment>,
    #[serde(default)]
    pub ark_data: Option<ArkData>,
    #[serde(default)]
    pub msg_elements: Vec<MsgElement>,
}

/// 群聊 / 单聊消息事件的统一载体。
///
/// 官方对 `C2C_MESSAGE_CREATE`、`GROUP_AT_MESSAGE_CREATE`、`GROUP_MESSAGE_CREATE`
/// 使用同一套字段，差异只在 `group_openid` 是否存在，因此合并为一个结构。
#[derive(Debug, Clone, Deserialize)]
pub struct MessageEvent {
    /// 消息 ID，可用于被动回复与撤回。
    pub id: String,
    #[serde(default)]
    pub author: User,
    /// 消息文本。
    ///
    /// ⚠️ **全量模式下 @机器人 不会被剥离**：`GROUP_MESSAGE_CREATE` 的 content
    /// 形如 `<@9FC25631...> 日报`（实测）。只有 `GROUP_AT_MESSAGE_CREATE` 才带
    /// 剥离行为，而全量模式不会下发该事件。因此匹配前必须走 [`Self::plain_text`]。
    #[serde(default)]
    pub content: String,
    /// 群聊场景存在，单聊场景为空。
    #[serde(default)]
    pub group_openid: Option<String>,
    #[serde(default, deserialize_with = "crate::event::de_lenient_opt_string")]
    pub timestamp: Option<String>,
    #[serde(default)]
    pub message_type: Option<i32>,
    #[serde(default)]
    pub message_scene: Option<MessageScene>,
    #[serde(default)]
    pub attachments: Vec<MessageAttachment>,
    /// 消息中 @ 的用户（不含机器人自身）。
    #[serde(default)]
    pub mentions: Vec<User>,
    #[serde(default)]
    pub ark_data: Option<ArkData>,
    #[serde(default)]
    pub msg_elements: Vec<MsgElement>,
    /// 原始事件 JSON。
    ///
    /// `#[serde(skip)]`：它不是协议字段，而是由 `Event::parse` 在解析后回填。
    /// 需要它是因为类型里只声明了文档写到的字段 ——
    /// **没声明的会在反序列化时静默丢掉**，而附件、引用、聊天记录
    /// 恰恰是文档写得最含糊的部分。
    #[serde(skip)]
    pub raw: Option<String>,
}

impl MessageEvent {
    pub fn is_group(&self) -> bool {
        self.group_openid.is_some()
    }

    /// 推导发送目标。
    pub fn target(&self) -> Option<Target> {
        match self.group_openid.as_deref() {
            Some(g) if !g.is_empty() => Some(Target::group(g)),
            _ => self
                .author
                .user_openid
                .as_deref()
                .or(self.author.id.as_deref())
                .filter(|s| !s.is_empty())
                .map(Target::c2c),
        }
    }

    /// 发送者标识：群聊优先 `member_openid`，单聊用 `user_openid`。
    pub fn sender_openid(&self) -> Option<&str> {
        self.author
            .member_openid
            .as_deref()
            .or(self.author.user_openid.as_deref())
            .or(self.author.id.as_deref())
    }

    /// 群内角色：`member` / `admin` / `owner`。
    pub fn sender_role(&self) -> Option<&str> {
        self.author.member_role.as_deref()
    }

    pub fn is_admin(&self) -> bool {
        matches!(self.sender_role(), Some("admin") | Some("owner"))
    }

    /// 去除首尾空白与**开头 @提及**后的文本 —— 协议层的**最小**视图。
    ///
    /// 只剥开头，正文中间/结尾的提及原样保留，因此**不要**拿它当插件面的命令文本：
    /// 需要干净参数的调用方走 [`Self::plain_text`]（`Ctx::content()` 用的就是它）。
    /// 保留这个方法是因为它精确对应「官方剥了什么」，排障时要能区分两者。
    ///
    /// 全量模式下官方不剥离 @机器人 前缀，
    /// content 形如 `<@9FC25631...> 日报`；不处理的话，
    /// 用户 **@机器人 发命令永远匹配不上**（裸关键词却正常，很容易误判成权限问题）。
    ///
    /// 剥掉的是**任意**开头提及而非「仅机器人」：群聊里机器人的 openid 是
    /// **按群**下发的，事先无从得知；而「@某人 日报」这种消息本来也是在跟机器人说话。
    /// 正文中间的提及**不动** —— 那通常是消息内容的一部分。
    pub fn trimmed(&self) -> &str {
        let mut text = self.content.trim();
        while let Some(rest) = text.strip_prefix("<@")
            && let Some(end) = rest.find('>')
        {
            text = rest[end + 1..].trim_start();
        }
        text
    }

    /// 插件面的**干净文本**：任意位置的 `<@openid>` 一律当空白，再 trim。
    ///
    /// 与 [`Self::trimmed`] 的差别只在「提及出现在哪」：官方把提及内联在**光标处**，
    /// 先打字再点 @ 就落在结尾（库里真实样本：`我第一次下载给的6块<@28800DF7…>`），
    /// 于是 `r 2d10<@…>` 的参数会变成 `2d10<@…>`，解析失败后悄悄退回默认值 ——
    /// 从用户角度看就是「@ 和不 @ 结果不一样」。
    ///
    /// 早先只在骰子内部清，理由是「别的插件（词云语料、资源关键词）依赖正文原样」。
    /// 后来核了一遍消费方：用 `content()` 做**解析**的有十来处、用 `args()` 的只有
    /// 两处，局部清洗等于没修；而那两个被点名的消费者本来就希望文本干净 ——
    /// 语料里的 `<@…>` 只会变成垃圾词，资源关键词是**整串**匹配，带提及就查不到。
    /// 所以清洗上移到这一层，骰子那份私有实现随之删除。
    ///
    /// 提及替换为**一个空格**而不是直接删掉：`a<@X>b` 不能粘成 `ab`。
    /// 不做空白折叠 —— `Ctx` 的 `args` 走 `split_whitespace`，而 `content` 保留
    /// 原样对词云更友好。未闭合的 `<@` 原样保留（那不是提及，是正文）。
    ///
    /// 返回 `Cow`：绝大多数消息里根本没有提及，那时直接借用，连一次分配都省掉。
    pub fn plain_text(&self) -> Cow<'_, str> {
        let text = self.content.as_str();
        if !text.contains("<@") {
            return Cow::Borrowed(text.trim());
        }

        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(start) = rest.find("<@") {
            // 没有闭合尖括号就不猜：原样留下（`<@unterminated` 不是提及，是正文）。
            let Some(end) = rest[start + 2..].find('>') else {
                break;
            };
            out.push_str(&rest[..start]);
            out.push(' ');
            rest = &rest[start + 2 + end + 1..];
        }
        out.push_str(rest);

        // 替换出来的空格可能落在首尾：`日报<@X>` → `日报 `。
        let needs_trim = out.trim().len() != out.len();
        let out = if needs_trim { out.trim().to_string() } else { out };
        Cow::Owned(out)
    }

    /// 结构化卡片里的跳转地址（`ark_data.fields.jump_url`）。
    ///
    /// 实测两种卡片，差别决定**有没有现成链接**：
    /// - `ark_type = "tuwen"`（图文分享）带 `jump_url`，B 站分享常见
    ///   `https://b23.tv/…` —— 这是卡片消息里**唯一**能拿到的真实地址；
    /// - `ark_type = "miniapp"`（小程序卡片）的 fields 只有
    ///   `title` / `preview` / `source`，**根本没有链接**。从 App 直接分享到群里
    ///   默认生成的就是这一种；没有链接不等于没法解析，插件可按标题反查稿件。
    ///
    /// 协议知识放在这里：调用方不要再自己去 `fields` 里摸字段名。
    pub fn ark_jump_url(&self) -> Option<&str> {
        self.ark_card()?.jump_url
    }

    /// 当前消息顶层 `ark_data` 的只读视图。
    pub fn ark_card(&self) -> Option<ArkCard<'_>> {
        let data = self.ark_data.as_ref()?;
        let fields = data.fields.as_ref();
        let string = |name: &str| fields.and_then(|v| v.get(name)).and_then(serde_json::Value::as_str);
        Some(ArkCard {
            ark_type: data.ark_type.as_deref(),
            title: string("title"),
            source: string("source"),
            preview: string("preview"),
            jump_url: string("jump_url"),
        })
    }

    /// 第一个附件。
    ///
    /// **只用于日志**（定位「发了图却没被识别」）：它刻意不过滤空 url ——
    /// 日志要如实反映事件里有什么。要挑「能下载的那张」请用
    /// [`Self::quoted_attachments`] 那一侧的做法，由调用方过滤。
    pub fn first_attachment(&self) -> Option<&MessageAttachment> {
        self.attachments.first()
    }

    /// **被引用消息**里的所有附件，按 `msg_elements` 的顺序展开。
    ///
    /// 返回迭代器而不是「第一个」：附件允许没有 url（协议如此，且这种附件必定下载
    /// 失败），调用方要能继续往后找那一张真图 —— 返回 `Option` 会让「第一个恰好
    /// 没有 url」变成「这张消息没有图」。协议知识（那个 103）
    /// 留在协议类型旁边，插件不必自己解析原文。
    pub fn quoted_attachments(&self) -> impl Iterator<Item = &MessageAttachment> {
        self.msg_elements
            .iter()
            .filter(|e| e.message_type == Some(QUOTED_MESSAGE_TYPE))
            .flat_map(|e| e.attachments.iter())
    }
}

#[cfg(test)]
mod tests {
    use super::*;


    /// 全量模式下 @机器人 不会被服务端剥离，而是内联成 `<@openid>` 文本。
    /// 实测：`content = "<@0F1E2D3C4B5A69788796A5B4C3D2E1F0> 日报"`（openid 已脱敏）。
    ///
    /// `trimmed()` 只剥**开头**的提及（连续的都要剥），正文中间与原样的未闭合尖括号不动。
    #[test]
    fn trimmed_strips_leading_mentions_only() {
        let ev = |raw: &str| -> MessageEvent { serde_json::from_str(raw).unwrap() };
        for (raw, expected) in [
            (
                r#"{"id":"M1","content":"<@0F1E2D3C4B5A69788796A5B4C3D2E1F0> 日报","group_openid":"G1"}"#,
                "日报",
            ),
            (
                r#"{"id":"M1","content":"<@AAA> <@BBB>   查子弹 7N39","group_openid":"G1"}"#,
                "查子弹 7N39",
            ),
            // 正文中间的提及是消息内容的一部分，不能动。
            (r#"{"id":"M1","content":"喊 <@AAA> 来","group_openid":"G1"}"#, "喊 <@AAA> 来"),
            // 没有闭合尖括号时不能死循环，也不能把内容吃掉。
            (r#"{"id":"M2","content":"<@unterminated","group_openid":"G1"}"#, "<@unterminated"),
            // 只有提及 → 空串。
            (r#"{"id":"M1","content":"<@AAA>","group_openid":"G1"}"#, ""),
        ] {
            assert_eq!(ev(raw).trimmed(), expected, "{raw}");
        }
    }

    /// 提及替换为**一个空格**再 trim；未闭合的尖括号原样保留。
    #[test]
    fn plain_text_strips_mentions_anywhere() {
        let ev = |content: &str| -> MessageEvent {
            let quoted = serde_json::to_string(content).unwrap();
            serde_json::from_str(&format!(r#"{{"id":"M1","content":{quoted}}}"#)).unwrap()
        };

        // 结尾（先打字再点 @）与开头
        assert_eq!(ev("r 2d10<@AAA>").plain_text(), "r 2d10");
        assert_eq!(ev("<@AAA> 日报").plain_text(), "日报");
        // 中间：提及当空白，不能把前后粘成一个词
        assert_eq!(ev("a<@AAA>b<@BBB>c").plain_text(), "a b c");
        // 纯提及 → 空串
        assert_eq!(ev("<@AAA>").plain_text(), "");
        // 未闭合的尖括号是正文，不能吃掉
        assert_eq!(ev("喊 <@unterminated 来").plain_text(), "喊 <@unterminated 来");
    }

    /// 没有提及时必须借用：这是每条消息都要过的热路径。
    #[test]
    fn plain_text_borrows_when_no_mention() {
        let ev: MessageEvent =
            serde_json::from_str(r#"{"id":"M1","content":"  骰子 3d6  "}"#).unwrap();
        assert!(matches!(ev.plain_text(), Cow::Borrowed(_)));
        assert_eq!(ev.plain_text(), "骰子 3d6", "借用路径同样要 trim");
    }

    /// `mentions[].is_you` 是判断「是否被 @」的唯一可靠依据，不能丢。
    #[test]
    fn mention_is_you_is_kept() {
        let ev: MessageEvent = serde_json::from_str(
            r#"{"id":"M1","content":"<@BOT> 帮助","group_openid":"G1","mentions":[
                 {"id":"BOT","member_openid":"BOT","is_you":true,"bot":true,"username":"黑猫Bot"},
                 {"id":"U2","member_openid":"U2","username":"小明"}
               ]}"#,
        )
        .unwrap();
        assert!(ev.mentions[0].is_you);
        assert!(!ev.mentions[1].is_you, "字段缺省必须是 false，不能默认成 true");
        assert_eq!(ev.plain_text(), "帮助");
    }

    /// 卡片消息：只有图文分享（`tuwen`）带 `jump_url`，小程序卡片里没有链接，
    /// 但标题、来源和预览图仍可从协议层读出。
    #[test]
    fn ark_jump_url_is_only_on_tuwen_cards() {
        let tuwen: MessageEvent = serde_json::from_str(
            r#"{"id":"M1","message_type":3,"ark_data":{"ark_name":"图文","ark_type":"tuwen","fields":{
                 "tag":"哔哩哔哩","title":"t","desc":"UP主: x",
                 "jump_url":"https://b23.tv/AkGRfOj?share_medium=android"}}}"#,
        )
        .unwrap();
        assert_eq!(tuwen.ark_jump_url(), Some("https://b23.tv/AkGRfOj?share_medium=android"));
        assert_eq!(tuwen.ark_card().and_then(|c| c.title), Some("t"));

        let miniapp: MessageEvent = serde_json::from_str(
            r#"{"id":"M2","message_type":3,"ark_data":{"ark_name":"小程序","ark_type":"miniapp","fields":{
                 "title":"t","preview":"https://x/y","source":"哔哩哔哩"}}}"#,
        )
        .unwrap();
        assert_eq!(miniapp.ark_jump_url(), None, "小程序卡片里根本没有链接");
        let card = miniapp.ark_card().expect("小程序卡片必须能读出字段");
        assert_eq!(card.ark_type, Some("miniapp"));
        assert_eq!(card.title, Some("t"));
        assert_eq!(card.preview, Some("https://x/y"));
        assert_eq!(card.source, Some("哔哩哔哩"));

        let plain: MessageEvent = serde_json::from_str(r#"{"id":"M3","content":"hi"}"#).unwrap();
        assert_eq!(plain.ark_jump_url(), None, "没有卡片时不能凭空造一个");
        assert!(plain.ark_card().is_none());
    }

    /// 目标推导与发送者：群聊看 `group_openid` + `member_openid`，
    /// 单聊看 `user_openid`；两样都缺时 `author` 也不能让解析失败。
    #[test]
    fn message_events_map_to_the_right_target() {
        let raw = r#"{
            "id":"MSG1",
            "author":{"id":"U1","member_openid":"M1","member_role":"admin","username":"小明"},
            "content":"签到",
            "group_openid":"G1",
            "timestamp":"2026-07-21T10:30:00+08:00"
        }"#;
        let ev: MessageEvent = serde_json::from_str(raw).unwrap();
        assert!(ev.is_group());
        assert_eq!(ev.target(), Some(Target::group("G1")));
        assert_eq!(ev.sender_openid(), Some("M1"));
        assert!(ev.is_admin());
        assert_eq!(ev.trimmed(), "签到");

        let raw = r#"{"id":"MSG2","author":{"user_openid":"U2"},"content":"hi"}"#;
        let ev: MessageEvent = serde_json::from_str(raw).unwrap();
        assert!(!ev.is_group());
        assert_eq!(ev.target(), Some(Target::c2c("U2")));
        assert_eq!(ev.sender_openid(), Some("U2"));
        assert!(!ev.is_admin());

        let ev: MessageEvent = serde_json::from_str(r#"{"id":"X","group_openid":"G"}"#).unwrap();
        assert_eq!(ev.target(), Some(Target::group("G")));
        assert_eq!(ev.sender_openid(), None);
    }

    /// 实测结构：回复一条带图的消息时，被引用消息的附件在 `msg_elements` 里，
    /// 该元素的 `message_type = 103`，`message_scene.ext` 同时多出 `ref_msg_idx`。
    #[test]
    fn quoted_attachments_come_from_the_103_element() {
        let raw = r#"{"id":"M1","content":" 收录 引用图","group_openid":"G1","message_type":103,"message_scene":{"ext":["ref_msg_idx=REFIDX_AAA","msg_idx=REFIDX_BBB","auth_token=T"],"source":"default"},"msg_elements":[{"message_type":103,"content":"1\n2","msg_idx":"REFIDX_AAA","attachments":[{"content":"","content_type":"image/jpeg","filename":"a.jpeg","height":440,"size":47195,"url":"https://example.invalid/quoted.jpeg","width":583}]}]}"#;
        let ev: MessageEvent = serde_json::from_str(raw).unwrap();
        let att = ev.quoted_attachments().next().expect("应当从引用消息里取到附件");
        assert_eq!(att.url.as_deref(), Some("https://example.invalid/quoted.jpeg"));
        assert_eq!(att.filename.as_deref(), Some("a.jpeg"));
        assert_eq!(att.size, Some(47195));
        assert_eq!(att.content_type.as_deref(), Some("image/jpeg"));
        // 引用附件与「本条消息的附件」是两个来源，不能互相顶替。
        assert!(ev.first_attachment().is_none());

        let both: MessageEvent = serde_json::from_str(
            r#"{"id":"M1","attachments":[{"url":"https://example.invalid/own.png"}],"msg_elements":[{"message_type":103,"attachments":[{"url":"https://example.invalid/quoted.png"}]}]}"#,
        )
        .unwrap();
        assert_eq!(
            both.first_attachment().and_then(|a| a.url.as_deref()),
            Some("https://example.invalid/own.png")
        );
        assert_eq!(
            both.quoted_attachments().next().and_then(|a| a.url.as_deref()),
            Some("https://example.invalid/quoted.png")
        );
    }

    /// 多个 103 元素（多层引用）按出现顺序展开；非 103 元素与没有附件的 103
    /// 元素都不算图源。
    #[test]
    fn quoted_attachments_flatten_every_103_element() {
        let ev: MessageEvent = serde_json::from_str(
            r#"{"id":"M1","msg_elements":[
                 {"message_type":103,"attachments":[{"url":"https://x/1.png"}]},
                 {"message_type":0,"attachments":[{"url":"https://x/ignored.png"}]},
                 {"message_type":103,"attachments":[{"url":"https://x/2.png"}]}
               ]}"#,
        )
        .unwrap();
        let urls: Vec<_> = ev.quoted_attachments().filter_map(|a| a.url.as_deref()).collect();
        assert_eq!(urls, vec!["https://x/1.png", "https://x/2.png"]);

        let text_only: MessageEvent = serde_json::from_str(
            r#"{"id":"M1","msg_elements":[{"message_type":103,"content":"纯文本"}]}"#,
        )
        .unwrap();
        assert_eq!(text_only.quoted_attachments().count(), 0);
    }

    /// 回归：引用消息里**第一个**附件没有 url 时，迭代器必须能给出第二个。
    ///
    /// 收录原来只取「第一个」再在别处过滤空 url，于是这种情况会被当成
    /// 「这条消息没有图」，转而回查历史消息 —— 拿到上一条消息的图且不报错。
    #[test]
    fn quoted_attachments_keep_going_past_an_empty_url() {
        let ev: MessageEvent = serde_json::from_str(
            r#"{"id":"M1","msg_elements":[{"message_type":103,"attachments":[{"url":""},{"url":"https://example.invalid/real.png"}]}]}"#,
        )
        .unwrap();
        let urls: Vec<_> = ev.quoted_attachments().filter_map(|a| a.url.as_deref()).collect();
        assert_eq!(urls, vec!["", "https://example.invalid/real.png"]);
    }

    #[test]
    fn usable_url_rejects_missing_and_empty() {
        let att = |url: Option<&str>| MessageAttachment {
            url: url.map(str::to_string),
            ..MessageAttachment::default()
        };
        assert_eq!(att(Some("https://x/a.png")).usable_url(), Some("https://x/a.png"));
        assert_eq!(att(Some("")).usable_url(), None, "空串必须当成「没有」");
        assert_eq!(att(None).usable_url(), None);
    }
}
