use std::sync::{Arc, RwLock};

use qqbot_api::{ApiClient, MessageEvent, SendResult, Target};
use qqbot_media::{FileType, MediaUploader};
use qqbot_render::{Card, RenderService};
use qqbot_store::MessageStore;

use crate::error::CoreError;
use crate::message::SendRequest;
use crate::reply::Reply;
use crate::session::SessionRegistry;

/// 共享服务集合。
///
/// 字段收在 crate 内部（`pub(crate)` 或私有）：**发送链路的入口只有 [`Reply`]**，
/// 插件面拿到的是 [`Ctx`] / [`Reply`]，以及 `bot_name()` 这类只读访问器。
pub struct Services {
    pub(crate) api: ApiClient,
    pub(crate) media: MediaUploader,
    pub(crate) render: RenderService,
    pub(crate) sessions: Arc<SessionRegistry>,
    /// 消息持久化。`None` 表示未启用（此时词云回退到内存语料）。
    pub(crate) store: Option<Arc<MessageStore>>,
    bot_name: RwLock<String>,
}

impl Services {
    pub fn new(
        api: ApiClient,
        media: MediaUploader,
        render: RenderService,
        sessions: Arc<SessionRegistry>,
    ) -> Self {
        Self {
            api,
            media,
            render,
            sessions,
            store: None,
            bot_name: RwLock::new(String::from("qqbot")),
        }
    }

    /// 挂上消息存储。
    pub fn with_store(mut self, store: Arc<MessageStore>) -> Self {
        self.store = Some(store);
        self
    }

    pub fn bot_name(&self) -> String {
        self.bot_name.read().map(|n| n.clone()).unwrap_or_else(|_| "qqbot".to_string())
    }

    /// 进程内渲染指标快照，不暴露渲染队列或发送入口。
    pub fn render_stats(&self) -> qqbot_render::RenderStats {
        self.render.stats()
    }

    pub fn set_bot_name(&self, name: impl Into<String>) {
        if let Ok(mut guard) = self.bot_name.write() {
            *guard = name.into();
        }
    }

    /// 发送（走会话 actor 分配 `msg_seq` 与配额校验）。
    ///
    /// 只给 [`Reply`] 用 —— 被动凭证的挂载点在它内部，
    /// 从别处调用等于直接发主动消息。
    pub(crate) async fn send(&self, request: SendRequest) -> Result<SendResult, CoreError> {
        self.sessions.send(request).await
    }

    /// 渲染卡片为 PNG 字节。
    ///
    /// 插件只能走这条路：模板名与几何都在 `Card` 里，
    /// 通用的按名渲染（`RenderService::render_template`）不进插件面。
    pub(crate) async fn render_card_png(&self, card: &Card) -> Result<Vec<u8>, CoreError> {
        Ok(self.render.render_card(card).await?.png)
    }

    /// 渲染 SVG 源码为 PNG 字节。
    pub(crate) async fn render_svg_png(&self, svg: String) -> Result<Vec<u8>, CoreError> {
        Ok(self.render.render_svg(svg).await?.png)
    }

    /// 上传 PNG 并返回 `file_info`（带秒传缓存）。
    pub(crate) async fn upload_png(&self, target: &Target, png: &[u8]) -> Result<String, CoreError> {
        Ok(self.media.upload_png(target, png).await?)
    }

    /// 上传任意格式的图片并返回 `file_info`（带秒传缓存）。
    ///
    /// 平台靠 `file_name` 判定格式，所以从上游转发来的 JPEG **不能**冒充
    /// `image.png` —— 这正是它比 `upload_png` 多一个参数的原因。
    pub(crate) async fn upload_image(
        &self,
        target: &Target,
        file_name: &str,
        bytes: &[u8],
    ) -> Result<String, CoreError> {
        Ok(self.media.upload_bytes(target, FileType::Image, file_name, bytes).await?)
    }
}

/// 单条消息的处理上下文。
pub struct Ctx {
    pub services: Arc<Services>,
    pub message: Arc<MessageEvent>,
    pub target: Target,
    /// 这条消息的回复句柄。凭证在构造时就已挂上，插件不必（也不能）再补。
    pub reply: Reply,
    pub(crate) commands: crate::CommandIndex,
    created_at: i64,
    /// 命令文本：任意位置的 `<@openid>` 都当空白（见 `MessageEvent::plain_text`）。
    ///
    /// 在这里算一次、全链路共用：路由匹配、`args` / `rest`、日志、入库都读它。
    content: String,
    args: Vec<String>,
}

impl Ctx {
    /// 由入站消息构造；无法推导发送目标时返回 `None`。
    pub fn new(services: Arc<Services>, message: Arc<MessageEvent>) -> Option<Self> {
        let target = message.target()?;
        // 用 plain_text 而不是 trimmed：官方把提及内联在光标处，只剥开头的话
        // 参数会被污染成 `2d10<@…>`，解析失败后**静默**退回默认值。
        let content = message.plain_text().to_string();
        let args = content.split_whitespace().skip(1).map(str::to_string).collect();
        let reply = Reply::for_message(services.clone(), target.clone(), message.id.clone());
        let created_at = crate::dispatch::event_unix(&message);
        Some(Self { services, message, target, reply, commands: Default::default(), created_at, content, args })
    }

    /// 当前会话中已注册的命令，用于新资源关键词检查（避免与指令重名）。
    pub fn is_command(&self, text: &str) -> bool {
        self.commands.matches(self.is_group(), text)
    }

    /// 当前会话已注册命令的只读快照；供资源关键词检查等只读判断使用。
    pub fn commands(&self) -> &crate::CommandIndex {
        &self.commands
    }

    /// 入库与内存统计共用的事件 Unix 秒，已处理缺失和异常时间戳。
    pub fn created_at(&self) -> i64 {
        self.created_at
    }

    /// 去掉首尾空白、且把任意位置的 `<@openid>` 当空白后的全文。
    ///
    /// 这是路由匹配与插件解析的**唯一**依据；原文在 `ctx.message.content`。
    pub fn content(&self) -> &str {
        &self.content
    }

    /// 命令之后的参数列表（按空白切分）。
    pub fn args(&self) -> &[String] {
        &self.args
    }

    pub fn arg(&self, index: usize) -> Option<&str> {
        self.args.get(index).map(String::as_str)
    }

    /// 命令之后的原始文本（保留空格）。
    pub fn rest(&self) -> String {
        let cmd = self.content.split_whitespace().next().unwrap_or("");
        self.content
            .strip_prefix(cmd)
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    }

    pub fn is_group(&self) -> bool {
        self.target.is_group()
    }

    pub fn is_admin(&self) -> bool {
        self.message.is_admin()
    }

    pub fn sender_openid(&self) -> Option<&str> {
        self.message.sender_openid()
    }

    pub fn sender_name(&self) -> &str {
        self.message.author.username.as_deref().unwrap_or("未知用户")
    }

    /// 入站消息 id（被动回复凭证）。
    pub fn message_id(&self) -> &str {
        &self.message.id
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use qqbot_api::MessageEvent;

    fn services() -> Arc<Services> {
        use qqbot_api::ApiClientConfig;
        use qqbot_render::RenderConfig;
        use std::time::Duration;

        let api = ApiClient::new(ApiClientConfig::new("test-app", "test-secret")).unwrap();
        let media = MediaUploader::new(api.clone());
        let render = RenderService::new(RenderConfig::default());
        let sessions =
            Arc::new(SessionRegistry::new(Arc::new(api.clone()), 2, 16, Duration::from_secs(5)));
        Arc::new(Services::new(api, media, render, sessions))
    }

    fn message(raw: &str) -> Arc<MessageEvent> {
        Arc::new(serde_json::from_str(raw).unwrap())
    }

    /// 群聊 / 单聊两条入口共用同一套解析：trim 正文、切参数、识别场景。
    #[tokio::test]
    async fn parses_group_and_c2c_messages() {
        let m = message(r#"{"id":"M1","author":{"member_openid":"U1"},"content":"  塔科夫 价格 显卡  ","group_openid":"G1"}"#);
        let ctx = Ctx::new(services(), m).unwrap();
        assert_eq!(ctx.content(), "塔科夫 价格 显卡");
        assert_eq!(ctx.arg(0), Some("价格"));
        assert_eq!(ctx.arg(1), Some("显卡"));
        assert_eq!(ctx.rest(), "价格 显卡");
        assert!(ctx.is_group());
        assert_eq!(ctx.target, Target::group("G1"));

        let m = message(r#"{"id":"M2","author":{"user_openid":"U9","username":"小明"},"content":"你好"}"#);
        let ctx = Ctx::new(services(), m).unwrap();
        assert!(!ctx.is_group());
        assert_eq!(ctx.sender_name(), "小明");
        assert!(ctx.args().is_empty());
        assert_eq!(ctx.rest(), "");
    }

    /// 提及落在**参数后面**时不能污染参数（实测最常见的形态：先打字再点 @）。
    #[tokio::test]
    async fn mid_text_mention_does_not_pollute_args() {
        let m = message(
            r#"{"id":"M4","author":{"member_openid":"U1"},"content":"查子弹 7N39<@BOT>","group_openid":"G1"}"#,
        );
        let ctx = Ctx::new(services(), m).unwrap();
        assert_eq!(ctx.content(), "查子弹 7N39");
        assert_eq!(ctx.arg(0), Some("7N39"));
        assert_eq!(ctx.rest(), "7N39");
    }

    #[tokio::test]
    async fn missing_target_yields_none() {
        let m = message(r#"{"id":"M3","author":{},"content":"x"}"#);
        assert!(Ctx::new(services(), m).is_none());
    }
}
