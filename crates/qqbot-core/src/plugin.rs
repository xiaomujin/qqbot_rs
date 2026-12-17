use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use qqbot_api::Target;
use regex::Regex;

use crate::ctx::{Ctx, Services};
use crate::reply::Reply;

/// 处理结果，对应 Shiro 的 `MESSAGE_BLOCK` / `MESSAGE_IGNORE`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Handled {
    /// 已消费，终止责任链。
    Consumed,
    /// 继续交给下一个规则。
    Next,
}

/// 按钮 / 菜单回调（互动事件）的处理上下文。
///
/// 与 [`Ctx`] 的区别只在「消息上下文没有的东西」：按钮 data 与点击者 openid。
/// 出站一律走 [`InteractionCtx::reply`] —— 构造时就挂好了事件凭证。
pub struct InteractionCtx {
    pub services: Arc<Services>,
    pub target: Target,
    pub sender_openid: Option<String>,
    /// 互动事件 id。发送用的被动凭证由 [`InteractionCtx::reply`] 持有，
    /// 这里保留原值供插件按需读取。
    pub event_id: Option<String>,
    /// 回调按钮的 data，形如 `task:59c512ad86f7741f0d09de9b:page:2`。
    pub button_data: String,
    /// 用事件凭证构造的回复句柄；没有 `event_id` 时只能发主动消息。
    pub reply: Reply,
}

/// 命令处理器。
#[async_trait]
pub trait Handler: Send + Sync + 'static {
    async fn handle(&self, ctx: &Ctx) -> Handled;

    /// 处理按钮 / 菜单回调事件。
    ///
    /// 默认不处理（[`Handled::Next`]）—— 只有关心互动的插件才覆盖它，
    /// 其余插件的实现不受影响。
    async fn on_interaction(&self, _ctx: &InteractionCtx) -> Handled {
        Handled::Next
    }

    /// 插件名，用于日志与指标。
    fn name(&self) -> &str {
        "handler"
    }
}

/// 闭包返回的装箱 Future。
///
/// Rust 的 `Fn(&Ctx) -> impl Future` 无法表达「返回的 Future 借用参数」这一约束
/// （即 `for<'a> Fn(&'a Ctx) -> Fut<'a>`），因此这里显式装箱。
pub type BoxedHandlerFuture<'a> = Pin<Box<dyn Future<Output = Handled> + Send + 'a>>;

/// 闭包形式的处理器，便于写简单插件与测试。
///
/// ```ignore
/// FnHandler::new("echo", |ctx| Box::pin(async move {
///     ctx.reply.text("hi").await.ok();
///     Handled::Consumed
/// }))
/// ```
pub struct FnHandler<F> {
    name: String,
    f: F,
}

impl<F> FnHandler<F>
where
    F: for<'a> Fn(&'a Ctx) -> BoxedHandlerFuture<'a> + Send + Sync + 'static,
{
    pub fn new(name: impl Into<String>, f: F) -> Self {
        Self { name: name.into(), f }
    }
}

#[async_trait]
impl<F> Handler for FnHandler<F>
where
    F: for<'a> Fn(&'a Ctx) -> BoxedHandlerFuture<'a> + Send + Sync + 'static,
{
    async fn handle(&self, ctx: &Ctx) -> Handled {
        (self.f)(ctx).await
    }

    fn name(&self) -> &str {
        &self.name
    }
}

/// 匹配器。全部针对**去掉首尾空白后的消息全文**匹配。
#[derive(Debug, Clone)]
pub enum Matcher {
    Any,
    /// 全文完全相等。
    Exact(String),
    /// 全文前缀。
    Prefix(String),
    /// 首个空格分隔的 token 相等（`"帮助 签到"` 也能命中 `Command("帮助")`）。
    Command(String),
    /// 正则。
    Regex(Regex),
}

impl Matcher {
    pub fn matches(&self, input: &str) -> bool {
        match self {
            Matcher::Any => true,
            Matcher::Exact(s) => input == s,
            Matcher::Prefix(p) => input.starts_with(p.as_str()),
            Matcher::Command(c) => input.split_whitespace().next() == Some(c.as_str()),
            Matcher::Regex(re) => re.is_match(input),
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Matcher::Any => "*".to_string(),
            Matcher::Exact(s) => s.clone(),
            Matcher::Prefix(p) => format!("{p}*"),
            Matcher::Command(c) => c.clone(),
            Matcher::Regex(re) => format!("/{}/", re.as_str()),
        }
    }
}

/// 生效场景。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Group,
    C2c,
    Any,
}

impl Scope {
    pub fn accepts(self, is_group: bool) -> bool {
        match self {
            Scope::Any => true,
            Scope::Group => is_group,
            Scope::C2c => !is_group,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Scope::Group => "群聊",
            Scope::C2c => "单聊",
            Scope::Any => "全部",
        }
    }
}

/// 一条路由规则。
pub struct Rule {
    pub name: String,
    pub scope: Scope,
    pub matcher: Matcher,
    /// 帮助里展示的文案；`None` 时用 `matcher.describe()`。
    ///
    /// 正则 matcher 的 `describe()` 是**给排障看的**（`/^[.。][rR]($|[\s\d-])/`），
    /// 直接列进指令表等于把正则丢给用户。
    pub display: Option<String>,
    /// 数值越大越先执行。
    pub priority: i32,
    pub handler: Arc<dyn Handler>,
    /// 不在帮助里展示。用于 `Matcher::Any` 这类「监听器」——它们不是用户可见命令。
    pub hidden: bool,
}

/// 路由表信息（用于自动生成帮助）。
#[derive(Debug, Clone)]
pub struct RouteInfo {
    pub name: String,
    pub scope: Scope,
    /// matcher 的原始文案（正则就是正则字面量）。
    pub matcher: String,
    /// 帮助里优先展示的文案，见 [`Rule::display`]。
    pub display: Option<String>,
    pub priority: i32,
    pub hidden: bool,
}

/// 注册完成后的命令快照。不持有处理器，避免经插件引用整个路由表。
/// 隐藏的精确别名仍是命令，通配监听器不参与语料过滤和资源冲突判断。
#[derive(Default, Clone)]
pub struct CommandIndex(Arc<[(Scope, Matcher)]>);

impl CommandIndex {
    /// 与消息路由共用匹配语义。展示文字不参与判断。
    pub fn matches(&self, is_group: bool, text: &str) -> bool {
        let text = text.trim();
        self.0.iter().any(|(scope, matcher)| scope.accepts(is_group) && matcher.matches(text))
    }
}

/// 显式路由表 + 责任链。
///
/// 选择显式路由表而非过程宏注解，理由：
/// 1. 路由表是**数据**，可打印、可单测、可自动生成帮助
/// 2. Rust 过程宏的编译错误定位差，会显著拖慢迭代
/// 3. 注册发生在编译期，不需要运行期扫描
#[derive(Default)]
pub struct Router {
    rules: Vec<Rule>,
}

impl Router {
    pub fn new() -> Self {
        Self { rules: Vec::new() }
    }

    pub fn len(&self) -> usize {
        self.rules.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// 注册规则。插入后按 priority 稳定排序（同优先级保持注册顺序）。
    pub fn add(&mut self, rule: Rule) {
        self.rules.push(rule);
        self.rules.sort_by_key(|r| std::cmp::Reverse(r.priority));
    }

    pub fn on<H: Handler>(
        &mut self,
        scope: Scope,
        matcher: Matcher,
        priority: i32,
        handler: H,
    ) -> &mut Self {
        let name = handler.name().to_string();
        self.add(Rule {
            name,
            scope,
            matcher,
            display: None,
            priority,
            handler: Arc::new(handler),
            hidden: false,
        });
        self
    }

    /// 注册一个**监听器**：它会看到所有消息（返回 [`Handled::Next`] 不打断责任链），
    /// 但不会出现在自动生成的帮助里。
    pub fn on_listener<H: Handler>(&mut self, matcher: Matcher, handler: H) -> &mut Self {
        let name = handler.name().to_string();
        self.add(Rule {
            name,
            scope: Scope::Any,
            matcher,
            display: None,
            priority: 0,
            handler: Arc::new(handler),
            hidden: true,
        });
        self
    }

    pub fn on_group<H: Handler>(&mut self, matcher: Matcher, handler: H) -> &mut Self {
        self.on(Scope::Group, matcher, 0, handler)
    }

    pub fn on_c2c<H: Handler>(&mut self, matcher: Matcher, handler: H) -> &mut Self {
        self.on(Scope::C2c, matcher, 0, handler)
    }

    pub fn on_any<H: Handler>(&mut self, matcher: Matcher, handler: H) -> &mut Self {
        self.on(Scope::Any, matcher, 0, handler)
    }

    /// 注册 `Scope::Any` 规则，并指定帮助里的展示文案。
    ///
    /// 正则及前缀路由通过它提供用户可读的用法。
    pub fn on_any_displayed<H: Handler>(
        &mut self,
        matcher: Matcher,
        display: impl Into<String>,
        handler: H,
    ) -> &mut Self {
        let name = handler.name().to_string();
        self.add(Rule {
            name,
            scope: Scope::Any,
            matcher,
            display: Some(display.into()),
            priority: 0,
            handler: Arc::new(handler),
            hidden: false,
        });
        self
    }

    /// 提取当前命令集，保留类型和作用域。
    pub fn command_index(&self) -> CommandIndex {
        CommandIndex(self.rules.iter()
            .filter(|r| !matches!(r.matcher, Matcher::Any))
            .map(|r| (r.scope, r.matcher.clone()))
            .collect())
    }

    pub fn routes(&self) -> Vec<RouteInfo> {
        self.rules
            .iter()
            .map(|r| RouteInfo {
                name: r.name.clone(),
                scope: r.scope,
                matcher: r.matcher.describe(),
                display: r.display.clone(),
                priority: r.priority,
                hidden: r.hidden,
            })
            .collect()
    }

    /// 按顺序执行责任链，直到某条规则返回 [`Handled::Consumed`]。
    pub async fn dispatch(&self, ctx: &Ctx) -> Handled {
        let is_group = ctx.is_group();
        for rule in &self.rules {
            if !rule.scope.accepts(is_group) {
                continue;
            }
            if !rule.matcher.matches(ctx.content()) {
                continue;
            }

            let started = Instant::now();
            let outcome = rule.handler.handle(ctx).await;
            metrics::histogram!("qqbot_plugin_duration_seconds", "plugin" => rule.name.clone())
                .record(started.elapsed().as_secs_f64());

            tracing::debug!(
                plugin = %rule.name,
                matcher = %rule.matcher.describe(),
                outcome = ?outcome,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "插件执行完成"
            );

            if outcome == Handled::Consumed {
                return Handled::Consumed;
            }
        }
        Handled::Next
    }

    /// 把互动事件按注册顺序交给各插件的 [`Handler::on_interaction`]。
    ///
    /// 与 [`Router::dispatch`] 不同，这里**不做 matcher / scope 过滤**：
    /// 按钮回调没有「消息全文」可匹配，是否处理由插件自己按 `button_data` 判断。
    pub async fn dispatch_interaction(&self, ctx: &InteractionCtx) -> Handled {
        for rule in &self.rules {
            let started = Instant::now();
            let outcome = rule.handler.on_interaction(ctx).await;
            metrics::histogram!("qqbot_plugin_duration_seconds", "plugin" => rule.name.clone())
                .record(started.elapsed().as_secs_f64());

            tracing::debug!(
                plugin = %rule.name,
                outcome = ?outcome,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "互动事件处理完成"
            );

            if outcome == Handled::Consumed {
                return Handled::Consumed;
            }
        }
        Handled::Next
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 匹配器与作用域的语义（与协议文档里的指令写法一致）。
    #[test]
    fn matchers_and_scopes_behave_as_documented() {
        assert!(Matcher::Any.matches("任意内容"));
        assert!(Matcher::Exact("签到".into()).matches("签到"));
        assert!(!Matcher::Exact("签到".into()).matches("签到 2"));
        assert!(Matcher::Prefix("塔科夫 ".into()).matches("塔科夫 价格"));
        assert!(!Matcher::Prefix("塔科夫 ".into()).matches("塔科夫"));
        assert!(Matcher::Command("帮助".into()).matches("帮助 签到"));
        assert!(Matcher::Command("帮助".into()).matches("帮助"));
        assert!(!Matcher::Command("帮助".into()).matches("帮助我"));
        assert!(Matcher::Regex(Regex::new(r"^1[3-9]\d{9}$").unwrap()).matches("13800138000"));

        assert!(Scope::Any.accepts(true));
        assert!(Scope::Any.accepts(false));
        assert!(Scope::Group.accepts(true));
        assert!(!Scope::Group.accepts(false));
        assert!(Scope::C2c.accepts(false));
        assert!(!Scope::C2c.accepts(true));
    }

    fn noop(name: &str) -> FnHandler<impl for<'a> Fn(&'a Ctx) -> BoxedHandlerFuture<'a> + Send + Sync + 'static> {
        let owned = name.to_string();
        FnHandler::new(owned, |_ctx| Box::pin(async { Handled::Next }))
    }

    /// 正则 matcher 的 `describe()` 不能直接给用户看，但原始文案要留着。
    #[test]
    fn route_display_replaces_an_unreadable_matcher() {
        let mut r = Router::new();
        r.on_any_displayed(Matcher::Regex(Regex::new(r"^[.。][rR]").unwrap()), ".r 数字", noop("骰子"));

        let info = r.routes();
        assert_eq!(info[0].matcher, "/^[.。][rR]/", "排障时仍可读取原始 matcher");
        assert_eq!(info[0].display.as_deref(), Some(".r 数字"));
    }

    #[test]
    fn command_index_uses_matchers_and_scope_including_hidden_aliases() {
        let mut r = Router::new();
        r.on_group(Matcher::Prefix("跳蚤".into()), noop("市场"));
        r.on_listener(Matcher::Exact("隐藏别名".into()), noop("别名"));
        r.on_listener(Matcher::Any, noop("监听"));
        r.on_any_displayed(Matcher::Regex(Regex::new(r"^\.r\s+\d+$").unwrap()), ".r 数字", noop("骰子"));
        let commands = r.command_index();
        assert!(commands.matches(true, "跳蚤m4a1"));
        assert!(!commands.matches(false, "跳蚤m4a1"));
        assert!(commands.matches(true, "隐藏别名"));
        assert!(!commands.matches(true, "隐藏别名 只是聊天"));
        assert!(commands.matches(true, ".r 100"));
        assert!(!commands.matches(true, ".r 数字"));
    }

    /// 路由表按「优先级 → 注册顺序」排序，并够拼出命令表（名称 / matcher / 作用域文案）。
    #[test]
    fn routes_are_ordered_and_describable_for_help() {
        let mut r = Router::new();
        r.on(Scope::Any, Matcher::Exact("a".into()), 0, noop("low"));
        r.on(Scope::Any, Matcher::Exact("b".into()), 10, noop("high"));
        r.on(Scope::Any, Matcher::Exact("c".into()), 10, noop("high2"));
        r.on_group(Matcher::Exact("签到".into()), noop("签到"));

        let info = r.routes();
        let names: Vec<String> = info.iter().map(|x| x.name.clone()).collect();
        assert_eq!(&names[..3], ["high", "high2", "low"], "高优先级在前，同级按注册顺序");

        let sign = info.iter().find(|x| x.name == "签到").expect("签到应当在命令表里");
        assert_eq!(sign.matcher, "签到");
        assert_eq!(sign.scope.label(), "群聊");
    }
}
