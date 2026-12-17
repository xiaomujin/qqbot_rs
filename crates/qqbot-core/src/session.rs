//! 会话状态 actor。
//!
//! 这是整套架构里最关键的一块：官方协议的三条硬约束
//! （`msg_seq` 递增、被动回复窗口、主动消息配额）都是**按键串行的状态机**，
//! 因此用「固定 N 个 shard actor + 按 key 哈希路由」来承载，做到零锁且天然有序。
//!
//! ⚠️ 注意：**不是**每个群一个 actor，而是固定 N 个 actor，每个内部持有
//! `HashMap<SessionKey, SessionState>`。

use std::collections::{HashMap, VecDeque};
use std::hash::{BuildHasher, RandomState};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use qqbot_api::{ApiClient, ApiError, OutMessage, SendResult, Target};
use tokio::sync::{mpsc, oneshot};

use crate::error::CoreError;
use crate::message::SendRequest;

/// 被动回复窗口规则。官方文档：
/// - 单聊：60 分钟 / 4 次
/// - 群聊：5 分钟 / 5 次
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowRules {
    pub ttl: Duration,
    pub max_replies: u8,
}

impl WindowRules {
    pub const C2C: Self = Self { ttl: Duration::from_secs(60 * 60), max_replies: 4 };
    pub const GROUP: Self = Self { ttl: Duration::from_secs(5 * 60), max_replies: 5 };

    pub fn for_target(target: &Target) -> Self {
        if target.is_group() {
            Self::GROUP
        } else {
            Self::C2C
        }
    }
}

/// 主动消息配额规则（单关系维度）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuotaRules {
    pub per_minute: u32,
    pub per_day: u32,
}

impl QuotaRules {
    /// 官方：单关系维度 20 qpm，每日上限 1000 条/用户(群)。
    pub const DEFAULT: Self = Self { per_minute: 20, per_day: 1000 };
}

/// 主动消息配额账本。
#[derive(Debug)]
pub struct Quota {
    rules: QuotaRules,
    minute_used: u32,
    minute_reset: Instant,
    day_used: u32,
    day: u64,
}

impl Quota {
    /// `now` 由调用方显式注入。
    ///
    /// 若在这里用 `Instant::now()` 初始化窗口起点，会出现这样的错序：
    /// 调用方先取 `now`、再构造状态（窗口起点晚于 `now`），于是第一次不触发滚动，
    /// 第二次 `now >= minute_reset` 才触发——把计数清零，**每个窗口多放行一条消息**。
    pub fn new(rules: QuotaRules, now: Instant) -> Self {
        Self {
            rules,
            minute_used: 0,
            minute_reset: now + Duration::from_secs(60),
            day_used: 0,
            day: today(),
        }
    }

    /// 尝试消耗一次主动消息额度。
    pub fn try_consume(&mut self, now: Instant) -> bool {
        let day = today();
        if day != self.day {
            self.day = day;
            self.day_used = 0;
        }
        if now >= self.minute_reset {
            self.minute_used = 0;
            self.minute_reset = now + Duration::from_secs(60);
        }
        if self.minute_used >= self.rules.per_minute || self.day_used >= self.rules.per_day {
            return false;
        }
        self.minute_used += 1;
        self.day_used += 1;
        true
    }

    pub fn remaining_today(&self) -> u32 {
        self.rules.per_day.saturating_sub(self.day_used)
    }

    pub fn remaining_this_minute(&self) -> u32 {
        self.rules.per_minute.saturating_sub(self.minute_used)
    }
}

fn today() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() / 86_400)
        .unwrap_or(0)
}

/// 被动回复窗口。
#[derive(Debug, Clone)]
pub struct PassiveWindow {
    pub msg_id: String,
    pub deadline: Instant,
    pub remaining: u8,
}

// 活跃群的全量消息也要登记，限制每个会话的驻留记录数。超限时先淘汰最早的窗口。
const MAX_WINDOWS: usize = 256;

/// 单个会话的状态。
#[derive(Debug)]
pub struct SessionState {
    is_group: bool,
    rules: WindowRules,
    /// 被动回复序号，同一 `msg_id` 下必须递增，否则重复发送会被拒绝。
    msg_seq: u32,
    windows: VecDeque<PassiveWindow>,
    quota: Quota,
    last_active: Instant,
}

impl SessionState {
    pub fn new(is_group: bool, now: Instant) -> Self {
        let rules = if is_group { WindowRules::GROUP } else { WindowRules::C2C };
        Self {
            is_group,
            rules,
            msg_seq: 0,
            windows: VecDeque::new(),
            quota: Quota::new(QuotaRules::DEFAULT, now),
            last_active: now,
        }
    }

    pub fn rules(&self) -> WindowRules {
        self.rules
    }

    pub fn is_group(&self) -> bool {
        self.is_group
    }

    pub fn last_active(&self) -> Instant {
        self.last_active
    }

    pub fn msg_seq(&self) -> u32 {
        self.msg_seq
    }

    pub fn quota(&self) -> &Quota {
        &self.quota
    }

    /// 收到入站消息时登记被动回复窗口。
    ///
    /// 窗口从**收到消息**时开始计时，而不是从回复时开始，否则窗口会被错误放大。
    pub fn observe(&mut self, msg_id: &str, now: Instant) {
        self.last_active = self.last_active.max(now);
        self.expire_window(self.last_active);
        let deadline = now + self.rules.ttl;
        if deadline <= self.last_active || self.windows.iter().any(|w| w.msg_id == msg_id) {
            return;
        }
        // 并发派发可能打乱观察顺序，按接收时间排序，便于从队首过期。
        let pos = self.windows.partition_point(|w| w.deadline <= deadline);
        self.windows.insert(pos, PassiveWindow {
            msg_id: msg_id.to_string(),
            deadline,
            remaining: self.rules.max_replies,
        });
        if self.windows.len() > MAX_WINDOWS {
            self.windows.pop_front();
        }
    }

    /// 尝试分配一个被动回复序号。
    ///
    /// 返回 `Some(msg_seq)` 表示可以被动回复；`None` 表示窗口不匹配/已过期/次数用尽。
    pub fn allocate_passive(&mut self, msg_id: &str, now: Instant) -> Option<u32> {
        let window = self.windows.iter_mut().rev().find(|w| w.msg_id == msg_id)?;
        if now >= window.deadline || window.remaining == 0 {
            return None;
        }
        window.remaining -= 1;
        self.msg_seq = self.msg_seq.wrapping_add(1);
        self.last_active = now;
        Some(self.msg_seq)
    }

    /// 尝试消耗一次主动消息额度。
    pub fn try_active(&mut self, now: Instant) -> bool {
        self.last_active = now;
        self.quota.try_consume(now)
    }

    /// 最近一条消息的被动窗口剩余次数（0 表示不可被动回复）。
    pub fn passive_remaining(&self, now: Instant) -> u8 {
        match self.windows.back() {
            Some(w) if now < w.deadline => w.remaining,
            _ => 0,
        }
    }

    /// 丢弃过期的被动窗口。
    pub fn expire_window(&mut self, now: Instant) {
        while self.windows.front().is_some_and(|w| now >= w.deadline) {
            self.windows.pop_front();
        }
    }
}

/// 发往某个会话 shard 的消息。
pub enum SessionMsg {
    /// 登记被动回复窗口（收到入站消息时调用，fire-and-forget）。
    Observe { key: String, msg_id: String, is_group: bool, received: Instant },
    /// 发送消息。
    Send {
        key: String,
        request: SendRequest,
        deadline: tokio::time::Instant,
        started: oneshot::Sender<()>,
        ack: oneshot::Sender<Result<SendResult, CoreError>>,
    },
}

/// 会话 actor 注册表：按 key 哈希路由到固定数量的 shard。
pub struct SessionRegistry {
    shards: Vec<mpsc::Sender<SessionMsg>>,
    hasher: RandomState,
    timeout: Duration,
}

impl SessionRegistry {
    /// `shards` 建议取 CPU 核数 × 2；每个 shard 内部持有全部会话状态。
    ///
    /// 发送边缘收 [`SendApi`] 而不是具体的 [`ApiClient`]：这样「被动过期 →
    /// 主动重试」这段策略可以用脚本化 adapter 在进程内断言，不必起 mock HTTP。
    pub fn new(
        api: Arc<dyn SendApi>,
        shards: usize,
        queue_capacity: usize,
        timeout: Duration,
    ) -> Self {
        let shards = shards.max(1);
        // mpsc::channel(0) 会直接 assert panic；这是 pub 构造器，必须自己兜住。
        let queue_capacity = queue_capacity.max(1);
        let mut senders = Vec::with_capacity(shards);
        for index in 0..shards {
            let (tx, rx) = mpsc::channel(queue_capacity);
            let actor = SessionShard {
                index,
                inbox: rx,
                states: HashMap::new(),
                api: api.clone(),
            };
            tokio::spawn(actor.run());
            senders.push(tx);
        }
        tracing::info!(shards, "会话 actor 已启动");
        Self { shards: senders, hasher: RandomState::new(), timeout }
    }

    pub fn shard_count(&self) -> usize {
        self.shards.len()
    }

    fn route(&self, key: &str) -> &mpsc::Sender<SessionMsg> {
        let idx = (self.hasher.hash_one(key) as usize) % self.shards.len();
        &self.shards[idx]
    }

    /// 登记被动回复窗口（失败仅记录日志，不影响主流程）。
    pub fn observe(&self, target: &Target, msg_id: &str) {
        self.observe_at(target, msg_id, Instant::now());
    }

    pub(crate) fn observe_at(&self, target: &Target, msg_id: &str, received: Instant) {
        let key = target.key();
        // 先把借用用完再移动 key：`Target::key()` 内部是 format!，
        // 重复调用等于每条入站消息白付一次分配 + 一次哈希。
        let shard = self.route(&key);
        let msg = SessionMsg::Observe {
            key,
            msg_id: msg_id.to_string(),
            is_group: target.is_group(),
            received,
        };
        // 用 key 路由到同一个 shard，保证与后续 Send 的顺序一致。
        if let Err(err) = shard.try_send(msg) {
            tracing::warn!(error = %err, "登记被动窗口失败");
        }
    }

    /// 发送消息（经由会话 actor 分配 `msg_seq` 并校验配额）。
    pub async fn send(&self, request: SendRequest) -> Result<SendResult, CoreError> {
        let key = request.target.key();
        let (ack_tx, ack_rx) = oneshot::channel();
        let (started, mut start_rx) = oneshot::channel();
        let deadline = tokio::time::Instant::now() + self.timeout;
        // ⚠️ 入队也必须受超时保护：shard 队列有界，而 actor 在 handle_send 里
        // 串行 await 一次 HTTP 调用。队列满时裸 `send().await` 会无限期挂起，
        // 而这段等待还占着 dispatch 的并发许可。
        let shard = self.route(&key);
        let msg = SessionMsg::Send { key, request, deadline, started, ack: ack_tx };
        match tokio::time::timeout_at(deadline, shard.send(msg)).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return Err(CoreError::Closed),
            Err(_) => {
                tracing::warn!("会话 shard 队列已满，入队超时");
                return Err(CoreError::Canceled);
            }
        }

        match tokio::time::timeout_at(deadline, ack_rx).await {
            Ok(Ok(result)) => result,
            _ => {
                // close 和分片的 started.send 只有一方能先成功。抢到发送权后，
                // 即使 HTTP 响应丢失也不能让上层把这次请求当成「确定没发」。
                start_rx.close();
                if start_rx.try_recv().is_ok() {
                    Err(CoreError::DeliveryUnknown)
                } else {
                    Err(CoreError::Canceled)
                }
            }
        }
    }

}

/// 发送一条消息。`SessionShard` 只依赖这一个方法 —— 它原来直接收 `&ApiClient`，
/// 而 `ApiClient` 自建 reqwest client，于是「被动过期 → 主动重试」这段策略
/// 只能靠起 mock HTTP 观察。
#[async_trait]
pub trait SendApi: Send + Sync {
    async fn send_message(&self, target: &Target, msg: &OutMessage) -> Result<SendResult, ApiError>;
}

/// 唯一的生产实现：转发到 [`ApiClient::send_message`]。
#[async_trait]
impl SendApi for ApiClient {
    async fn send_message(&self, target: &Target, msg: &OutMessage) -> Result<SendResult, ApiError> {
        ApiClient::send_message(self, target, msg).await
    }
}

struct SessionShard {
    index: usize,
    inbox: mpsc::Receiver<SessionMsg>,
    states: HashMap<String, SessionState>,
    api: Arc<dyn SendApi>,
}

/// 空闲多久后回收会话状态。
///
/// 被动回复窗口最长 60 分钟（单聊），因此 2 小时足以保证不会误删仍在用的窗口。
/// 代价是：被回收的会话其「当日主动消息计数」会归零——服务端仍会做最终限流，
/// 且空闲 2 小时后又恰好发满 1000 条的场景可以忽略。
const SESSION_IDLE_TTL: Duration = Duration::from_secs(2 * 60 * 60);
/// 回收扫描周期。
const SESSION_SWEEP_INTERVAL: Duration = Duration::from_secs(5 * 60);

impl SessionShard {
    async fn run(self) {
        // 解构 self：这样 select 的两条分支可以分别借用 inbox 与 states，
        // 不会互相冲突。
        let SessionShard { index, mut inbox, mut states, api } = self;

        let mut sweep = tokio::time::interval(SESSION_SWEEP_INTERVAL);
        sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // interval 的首次 tick 立即就绪，先消费掉。
        sweep.tick().await;

        loop {
            tokio::select! {
                _ = sweep.tick() => {
                    evict_idle(&mut states, Instant::now(), index);
                }
                msg = inbox.recv() => {
                    let Some(msg) = msg else { break };
                    match msg {
                        SessionMsg::Observe { key, msg_id, is_group, received } => {
                            let now = Instant::now();
                            states
                                .entry(key)
                                .or_insert_with(|| SessionState::new(is_group, now))
                                .observe(&msg_id, received);
                        }
                        SessionMsg::Send { key, request, deadline, started, ack } => {
                            if tokio::time::Instant::now() >= deadline || ack.is_closed() || started.send(()).is_err() {
                                let _ = ack.send(Err(CoreError::Canceled));
                                continue;
                            }
                            let send = handle_send(api.as_ref(), &mut states, &key, request);
                            let result = tokio::time::timeout_at(deadline, send).await
                                .unwrap_or(Err(CoreError::DeliveryUnknown));
                            let _ = ack.send(result);
                        }
                    }
                }
            }
        }
        tracing::debug!(shard = index, "会话 shard 退出");
    }
}

/// 回收长期空闲的会话状态，避免 `HashMap` 只增不减。
fn evict_idle(states: &mut HashMap<String, SessionState>, now: Instant, shard: usize) {
    let before = states.len();
    states.retain(|_, s| {
        s.expire_window(now);
        now.saturating_duration_since(s.last_active()) < SESSION_IDLE_TTL
    });
    let removed = before - states.len();
    if removed > 0 {
        metrics::counter!("qqbot_session_evicted_total").increment(removed as u64);
        tracing::debug!(shard, removed, remaining = states.len(), "回收空闲会话状态");
    }
}

async fn handle_send(
    api: &dyn SendApi,
    states: &mut HashMap<String, SessionState>,
    key: &str,
    request: SendRequest,
) -> Result<SendResult, CoreError> {
    let now = Instant::now();
    let is_group = request.target.is_group();
    if request.event_id.as_ref().is_some_and(|id| id.trim().is_empty() || request.reply_to.is_some()) {
        return Err(CoreError::Api(ApiError::Protocol("事件凭证为空或与消息凭证冲突".into())));
    }

    // 1) 状态决策放在独立作用域内完成：&mut SessionState 绝不跨 await 持有。
    let (msg_id, msg_seq, mode) = {
        let state = states
            .entry(key.to_string())
            .or_insert_with(|| SessionState::new(is_group, now));
        state.expire_window(now);

        let passive = request
            .reply_to
            .as_deref()
            .and_then(|id| state.allocate_passive(id, now).map(|seq| (id.to_string(), seq)));

        match passive {
            Some((id, seq)) => (Some(id), Some(seq), "passive"),
            None if request.event_id.is_some() => (None, None, "event"),
            None => {
                // 被动不可用（无凭证 / 窗口过期 / 次数用尽）→ 走主动消息，消耗配额
                if !state.try_active(now) {
                    metrics::counter!("qqbot_send_rejected_total", "reason" => "quota").increment(1);
                    return Err(CoreError::QuotaExceeded);
                }
                (None, None, "active")
            }
        }
    };

    let mut message = request.to_out_message();
    message.msg_id = msg_id;
    message.msg_seq = msg_seq;
    message.event_id = request.event_id.clone();
    metrics::counter!("qqbot_send_total", "mode" => mode, "kind" => request.body.kind()).increment(1);

    let result = api.send_message(&request.target, &message).await;

    // 2) 服务端判定被动窗口已过期（err_code 40034005）：清掉本地窗口后改用主动消息重试一次。
    //    本地时钟与服务端存在偏差时，这一步能避免直接丢消息。
    if let Err(err) = &result && err.is_passive_expired() && message.msg_id.is_some() {
        tracing::warn!(key, "被动回复窗口已被服务端判定过期，改用主动消息重试");

        let retry_now = Instant::now();
        let allowed = {
            let state = states
                .entry(key.to_string())
                .or_insert_with(|| SessionState::new(is_group, retry_now));
            // 服务端可能比本地先判过期，保留零次数记录，避免重推重新开启窗口。
            if let Some(window) = state.windows.iter_mut().find(|w| Some(&w.msg_id) == message.msg_id.as_ref()) {
                window.remaining = 0;
            }
            state.try_active(retry_now)
        };
        if !allowed {
            metrics::counter!("qqbot_send_rejected_total", "reason" => "quota_after_expired").increment(1);
            return Err(CoreError::QuotaExceeded);
        }

        let mut retry = request.to_out_message();
        retry.event_id = request.event_id.clone();
        metrics::counter!("qqbot_send_total", "mode" => "active_retry", "kind" => request.body.kind())
            .increment(1);

        let retry_result = api.send_message(&request.target, &retry).await;
        if let Err(e) = &retry_result {
            tracing::warn!(key, error = %e, "主动消息重试仍失败");
        }
        return retry_result.map_err(send_error);
    }

    match &result {
        Ok(_) => {
            // INFO 级：线上日志可直接看到每一次真实出站消息。
            tracing::info!(key, mode, msg_seq = ?msg_seq, "消息已发送");
        }
        Err(err) => {
            tracing::warn!(
                key,
                mode,
                error = %err,
                hint = err.hint().unwrap_or("-"),
                "消息发送失败"
            );
        }
    }

    result.map_err(send_error)
}

fn send_error(err: ApiError) -> CoreError {
    match err {
        ApiError::Http(ref e) if !e.is_connect() && !e.is_builder() => CoreError::DeliveryUnknown,
        ApiError::Json(_) => CoreError::DeliveryUnknown,
        other => CoreError::Api(other),
    }
}

/// 供外部（如 Bot 运行时）复用的 shard 数量建议。
pub fn recommended_shards() -> usize {
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4) * 2
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    /// 可编程的发送 adapter：记录每次调用收到的出站消息，按脚本依次返回结果。
    ///
    /// 进程内就能钉住「被动分配 → 主动回退 → 服务端判过期后重试一次」这段策略，
    /// 不必起 mock HTTP 数请求 —— e2e 那条是端到端证据，这条是策略本身的证据。
    struct ScriptedApi {
        /// 按调用序消费；用尽后返回协议错误（测试里出现即说明调用次数超出预期）。
        script: Mutex<VecDeque<Result<SendResult, ApiError>>>,
        calls: Mutex<Vec<OutMessage>>,
    }

    impl ScriptedApi {
        fn new(script: Vec<Result<SendResult, ApiError>>) -> Self {
            Self { script: Mutex::new(script.into()), calls: Mutex::new(Vec::new()) }
        }

        fn call_count(&self) -> usize {
            self.calls.lock().unwrap().len()
        }

        fn calls(&self) -> Vec<OutMessage> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl SendApi for ScriptedApi {
        async fn send_message(
            &self,
            _target: &Target,
            msg: &OutMessage,
        ) -> Result<SendResult, ApiError> {
            self.calls.lock().unwrap().push(msg.clone());
            self.script
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(ApiError::Protocol("脚本已用尽".to_string())))
        }
    }

    /// 建一个已登记被动窗口的群会话状态。
    fn state_with_window(key: &str) -> HashMap<String, SessionState> {
        let now = Instant::now();
        let mut state = SessionState::new(true, now);
        state.observe("M1", now);
        HashMap::from([(key.to_string(), state)])
    }

    /// 服务端判定被动窗口过期的错误（err_code 40034005）。
    fn passive_expired() -> ApiError {
        ApiError::Business {
            code: 40034005,
            message: "回复消息msg_id已过期".to_string(),
            trace_id: None,
        }
    }

    /// 官方窗口规则：群聊 5 分钟 / 5 次，单聊 60 分钟 / 4 次，且都能恰好用满。
    #[test]
    fn passive_window_rules_match_official_docs() {
        // 常量本身就是协议事实，先钉死，避免下面用常量推常量变成恒真。
        assert_eq!(WindowRules::C2C.ttl, Duration::from_secs(3600));
        assert_eq!(WindowRules::C2C.max_replies, 4);
        assert_eq!(WindowRules::GROUP.ttl, Duration::from_secs(300));
        assert_eq!(WindowRules::GROUP.max_replies, 5);

        // (是否群聊, 可用次数, 窗口长度秒)
        for (is_group, max_replies, ttl_secs) in [(true, 5u8, 300), (false, 4, 3600)] {
            let now = Instant::now();
            let mut s = SessionState::new(is_group, now);
            s.observe("M1", now);
            for expected in 1..=max_replies {
                assert_eq!(
                    s.allocate_passive("M1", now),
                    Some(u32::from(expected)),
                    "第 {expected} 次应当放行且 msg_seq 递增"
                );
            }
            assert_eq!(s.allocate_passive("M1", now), None, "用满 {max_replies} 次后应被拒绝");

            // 窗口从**收到消息**时开始计时，不是从回复时开始。
            let mut fresh = SessionState::new(is_group, now);
            fresh.observe("M1", now);
            assert_eq!(
                fresh.allocate_passive("M1", now + Duration::from_secs(ttl_secs + 1)),
                None,
                "超过 {ttl_secs} 秒的窗口不该再放行"
            );
        }

        // 同一个 5 分钟节点上，群聊已过期而单聊仍有效 —— 两个窗口长度确实不同。
        let now = Instant::now();
        let at_five_minutes = now + Duration::from_secs(5 * 60 + 1);
        let mut group = SessionState::new(true, now);
        group.observe("M1", now);
        assert_eq!(group.allocate_passive("M1", at_five_minutes), None, "群聊窗口 5 分钟");
        let mut c2c = SessionState::new(false, now);
        c2c.observe("M1", now);
        assert!(c2c.allocate_passive("M1", at_five_minutes).is_some(), "单聊窗口 60 分钟");
    }

    #[test]
    fn overlapping_windows_keep_independent_budgets_and_original_deadlines() {
        let now = Instant::now();
        let mut s = SessionState::new(true, now);
        s.observe("M1", now);
        s.allocate_passive("M1", now);
        s.observe("M2", now + Duration::from_secs(1));
        s.observe("M1", now + Duration::from_secs(2));
        assert_eq!(s.passive_remaining(now), 5);
        assert_eq!(s.allocate_passive("M1", now + Duration::from_secs(3)), Some(2));
        assert_eq!(s.windows[0].remaining, 3);
        let later = now + WindowRules::GROUP.ttl;
        assert!(s.allocate_passive("M1", later).is_none());
        assert!(s.allocate_passive("M2", later).is_some());
        for i in 0..MAX_WINDOWS {
            s.observe(&format!("more-{i}"), later);
        }
        assert_eq!(s.windows.len(), MAX_WINDOWS);
        assert!(s.allocate_passive("M2", later).is_none());
    }

    /// 主动配额：每分钟与每日上限都按配置生效，且窗口起点由调用方的 `now` 决定。
    #[test]
    fn quota_rules_limit_per_minute_and_per_day() {
        let now = Instant::now();

        let mut q = Quota::new(QuotaRules { per_minute: 3, per_day: 1000 }, now);
        assert!(q.try_consume(now));
        assert!(q.try_consume(now));
        assert!(q.try_consume(now));
        assert!(!q.try_consume(now), "超过 3/min 应被拒绝");
        // 一分钟后恢复
        assert!(q.try_consume(now + Duration::from_secs(61)));

        let mut q = Quota::new(QuotaRules { per_minute: 1000, per_day: 2 }, now);
        assert!(q.try_consume(now));
        assert!(q.try_consume(now + Duration::from_secs(61)));
        assert!(!q.try_consume(now + Duration::from_secs(122)), "每日 2 条用满即拒绝");
        assert_eq!(q.remaining_today(), 0);

        // 回归：窗口起点必须由调用方的 `now` 决定。若在 `Quota::new` 里取
        // `Instant::now()`，起点会晚于 `now`，第 4 次先触发滚动清零 —— 每窗口多放行一条。
        let mut q = Quota::new(QuotaRules { per_minute: 3, per_day: 1000 }, now);
        assert!(q.try_consume(now), "第 1 次");
        assert!(q.try_consume(now + Duration::from_millis(1)), "第 2 次");
        assert!(q.try_consume(now + Duration::from_millis(2)), "第 3 次");
        assert!(
            !q.try_consume(now + Duration::from_millis(3)),
            "第 4 次必须被拒绝——窗口不应被陈旧时间戳错误重置"
        );
    }

    #[test]
    fn idle_sessions_are_evicted_but_ttl_covers_the_longest_window() {
        // 单聊被动窗口是 60 分钟；TTL 必须明显大于它，否则会误删仍在使用的窗口。
        assert!(SESSION_IDLE_TTL >= WindowRules::C2C.ttl * 2);

        let mut states: HashMap<String, SessionState> = HashMap::new();
        let now = Instant::now();
        states.insert("group:A".into(), SessionState::new(true, now));
        states.insert("group:B".into(), SessionState::new(true, now));

        // A 最后活跃于 now；B 在 TTL 之后仍然活跃
        states.get_mut("group:A").unwrap().observe("M", now);
        let later = now + SESSION_IDLE_TTL + Duration::from_secs(1);
        states.get_mut("group:B").unwrap().observe("M", later);

        evict_idle(&mut states, later, 0);

        assert!(states.contains_key("group:B"), "活跃会话不应被回收");
        assert!(!states.contains_key("group:A"), "空闲超过 TTL 的会话应被回收");
    }

    /// 回归：这个测试以前是**恒真**的 —— 断言两边是同一个表达式，永远不会失败，
    /// 而且它根本没调用 `route()`，却顶着「同一 key 路由稳定」的名字。
    /// 虚假信心比没有测试更糟。
    #[tokio::test]
    async fn route_is_stable_for_same_key() {
        let api =
            ApiClient::new(qqbot_api::ApiClientConfig::new("test-app", "test-secret")).unwrap();
        let reg = SessionRegistry::new(Arc::new(api), 8, 16, Duration::from_secs(5));

        let key = "group:G1";
        assert!(
            std::ptr::eq(reg.route(key), reg.route(key)),
            "同一个 key 必须路由到同一个 shard"
        );

        // 顺带确认哈希没退化成常数：64 个 key 应铺开到多个 shard。
        let distinct = (0..64)
            .map(|i| reg.route(&format!("group:G{i}")) as *const _)
            .collect::<std::collections::HashSet<_>>()
            .len();
        assert!(distinct > 1, "路由应把 key 分散到多个 shard，实际只用到 {distinct} 个");
    }

    /// 正常被动回复：带上 `msg_id`，且同一 `msg_id` 下 `msg_seq` 递增。
    #[tokio::test]
    async fn passive_reply_carries_msg_id_and_increasing_seq() {
        let api = ScriptedApi::new(vec![Ok(SendResult::default()), Ok(SendResult::default())]);
        let mut states = state_with_window("group:G1");
        let request = SendRequest::text(Target::group("G1"), "hi").replying_to("M1");

        handle_send(&api, &mut states, "group:G1", request.clone()).await.unwrap();
        handle_send(&api, &mut states, "group:G1", request).await.unwrap();

        let calls = api.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].msg_id.as_deref(), Some("M1"));
        assert_eq!(calls[0].msg_seq, Some(1));
        assert_eq!(calls[1].msg_id.as_deref(), Some("M1"));
        assert_eq!(calls[1].msg_seq, Some(2), "同一 msg_id 下 msg_seq 必须递增");
    }

    #[tokio::test]
    async fn event_credential_does_not_consume_active_quota() {
        let api = ScriptedApi::new((0..21).map(|_| Ok(SendResult::default())).collect());
        let mut states = HashMap::new();
        for i in 0..21 {
            let req = SendRequest::text(Target::group("G1"), "ok").responding_to_event(format!("E{i}"));
            handle_send(&api, &mut states, "group:G1", req).await.unwrap();
        }
        assert_eq!(states["group:G1"].quota().remaining_this_minute(), 20);
        assert!(api.calls().iter().all(|m| m.event_id.is_some() && m.msg_id.is_none()));
    }

    #[tokio::test(start_paused = true)]
    async fn timed_out_queue_never_sends_and_inflight_outcome_is_unknown() {
        struct BlockFirst(std::sync::atomic::AtomicUsize);
        #[async_trait]
        impl SendApi for BlockFirst {
            async fn send_message(&self, _: &Target, _: &OutMessage) -> Result<SendResult, ApiError> {
                if self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    std::future::pending::<()>().await;
                }
                Ok(SendResult::default())
            }
        }
        let api = Arc::new(BlockFirst(0.into()));
        let reg = SessionRegistry::new(api.clone(), 1, 4, Duration::from_secs(2));
        let send = || reg.send(SendRequest::text(Target::group("G"), "test"));
        let (first, second) = tokio::join!(send(), send());
        assert!(matches!(first, Err(CoreError::DeliveryUnknown)));
        assert!(matches!(second, Err(CoreError::Canceled)));
        send().await.unwrap();
        assert_eq!(api.0.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn server_expiry_invalidates_only_the_rejected_window() {
        let api = ScriptedApi::new(vec![Err(passive_expired()), Ok(SendResult::default())]);
        let mut states = state_with_window("g");
        states.get_mut("g").unwrap().observe("M2", Instant::now());
        let request = SendRequest::text(Target::group("G"), "ok").replying_to("M1");
        handle_send(&api, &mut states, "g", request).await.unwrap();
        let state = states.get_mut("g").unwrap();
        assert!(state.allocate_passive("M1", Instant::now()).is_none());
        assert!(state.allocate_passive("M2", Instant::now()).is_some());
    }

    /// 发送策略：只有「服务端判被动过期」（40034005）才重试一次，且重试要改成
    /// 不带凭证的主动消息；配额不足时一次请求都不发；其它失败原样返回、不重试。
    #[tokio::test]
    async fn send_policy_retries_only_after_server_rejects_the_passive_window() {
        // 非「被动过期」的失败 → 不重试，错误原样返回。
        let api = ScriptedApi::new(vec![Err(ApiError::RateLimited)]);
        let mut states = state_with_window("group:G1");
        let err = handle_send(
            &api,
            &mut states,
            "group:G1",
            SendRequest::text(Target::group("G1"), "hi").replying_to("M1"),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, CoreError::Api(ApiError::RateLimited)),
            "错误应原样返回，实际 {err:?}"
        );
        assert_eq!(api.call_count(), 1, "只有被动过期才重试，其它失败不重试");

        // 被动过期 → 改用主动消息重试一次；第二次必须**不带** `msg_id`：
        // 带着过期的凭证重发只会再被拒一次。
        let api = ScriptedApi::new(vec![Err(passive_expired()), Ok(SendResult::default())]);
        let mut states = state_with_window("group:G1");
        let result = handle_send(
            &api,
            &mut states,
            "group:G1",
            SendRequest::text(Target::group("G1"), "hi").replying_to("M1"),
        )
        .await;
        assert!(result.is_ok(), "重试成功时整体应返回 Ok");
        let calls = api.calls();
        assert_eq!(calls.len(), 2, "过期后应恰好重试一次");
        assert_eq!(calls[0].msg_id.as_deref(), Some("M1"), "第一次是被动回复");
        assert!(calls[0].msg_seq.is_some());
        assert!(calls[1].msg_id.is_none(), "重试必须改用主动消息，不能带 msg_id");
        assert!(calls[1].msg_seq.is_none(), "主动消息没有 msg_seq");

        // 主动配额耗尽 → 拒绝，且一次请求都不该发出去。
        let api = ScriptedApi::new(vec![]);
        let now = Instant::now();
        let mut state = SessionState::new(true, now);
        // 默认 20/min：全部消耗掉，模拟主动额度用尽。
        for _ in 0..QuotaRules::DEFAULT.per_minute {
            assert!(state.try_active(now));
        }
        let mut states = HashMap::from([("group:G1".to_string(), state)]);

        // 没有 reply_to（主动消息），且配额已空。
        let err = handle_send(
            &api,
            &mut states,
            "group:G1",
            SendRequest::text(Target::group("G1"), "hi"),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, CoreError::QuotaExceeded), "应是配额错误，实际 {err:?}");
        assert_eq!(api.call_count(), 0, "配额不足时一次请求都不该发出");
    }
}
