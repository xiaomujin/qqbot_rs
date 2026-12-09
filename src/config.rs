//! 配置加载。
//!
//! 优先级（从高到低）：
//!
//! 1. **环境变量** `QQBOT_*` / `RUST_LOG` —— 部署期覆盖（容器 / CI / systemd）
//! 2. **`config.toml`** —— 本机基线，允许只写一部分
//! 3. **内置默认值**
//!
//! 三条设计约束：
//!
//! - **部分合并**：`config.toml` 里没写的键落到默认值，以后新增键不会让旧文件失效。
//! - **拼错就报错**（`deny_unknown_fields`）：serde 默认会**静默忽略**未知字段，
//!   那恰好是配置文件最坑人的默认行为。
//! - **「缺失」与「非法」分开**：缺失用默认；写了但解析不了则**直接报错**。
//!   静默回退（例如 `QQBOT_RETENTION_DAYS=abc` 悄悄变成 365 天）是最难查的一类问题。
//!
//! 另外，`Config::resolve` 是**纯函数**，环境变量作为参数注入。
//! 这不是洁癖：edition 2024 起 `std::env::set_var` 是 `unsafe`，而本 workspace
//! `unsafe_code = "deny"`，所以直接读 `std::env` 的加载器在本仓库里
//! **根本写不出测试**。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use qqbot_api::{ApiClientConfig, Intents};
use qqbot_plugins::DailyConfig;
use qqbot_render::RenderConfig;
use qqbot_store::{StoreConfig, DAY_SECS};
use serde::Deserialize;

/// 配置文件文件名。
const CONFIG_FILE: &str = "config.toml";
/// 默认数据库位置。
const DEFAULT_DB_PATH: &str = "data/qqbot.db";
/// 默认保留期（天）。
const DEFAULT_RETENTION_DAYS: u64 = 365;

/// 保留期 / 统计窗口的天数上界（100 年）。
///
/// `retention_days * DAY_SECS` 是**未检查**的 u64 乘法：没有上界时，一个荒谬的
/// 配置值会让乘积在 release 下回绕成很小的值，最终把 `cutoff` 算成「刚刚」，
/// 于是 `DELETE FROM messages WHERE created_at < cutoff` 会清空整张表。
const MAX_RETENTION_DAYS: u64 = 36_500;
/// 默认词云统计窗口（天）。
const DEFAULT_WORDCLOUD_WINDOW_DAYS: u64 = 30;
/// 默认日志级别。
const DEFAULT_LOG_LEVEL: &str = "info";
/// 默认单条事件处理并发。
const DEFAULT_DISPATCH_CONCURRENCY: usize = 16;
/// 默认渲染超时（秒）。比 `RenderConfig::default()` 的 3s 宽松一点，线上更稳。
const DEFAULT_RENDER_TIMEOUT_SECS: u64 = 5;

/// 会话分片数上界。它决定 `SessionRegistry` 内部 Vec 的长度，不设上界会被一条
/// 配置直接撑爆内存。
const MAX_SESSION_SHARDS: usize = 1024;
/// 事件处理并发上界。
const MAX_DISPATCH_CONCURRENCY: usize = 4096;
/// 渲染超时上界（秒）。
const MAX_RENDER_TIMEOUT_SECS: u64 = 3600;

/// 默认日报接口。换成任何返回 `data.image` 的接口都能用。
const DEFAULT_DAILY_API_URL: &str = "https://v2.alapi.cn/api/zaobao?format=json";
/// 默认日报缓存时长（秒）。早报一天只更新一次，30 分钟足够挡住连点。
const DEFAULT_DAILY_CACHE_SECS: u64 = 1800;
/// 日报缓存上界（秒）—— 一天的秒数，再长就失去「日报」的意义了。
const MAX_DAILY_CACHE_SECS: u64 = 86_400;

/// 从消息收录的素材默认落盘目录。
const DEFAULT_RESOURCES_BASEPATH: &str = "data/resources";

/// 塔科夫数据默认刷新周期（小时）。
///
/// 1 小时是「价格新鲜度」与「带宽」的折中：一次刷新约 21 MB，
/// 一天约 500 MB。`0` 关闭自动刷新（手动命令仍在）。
const DEFAULT_TARKOV_REFRESH_HOURS: u64 = 1;
/// 刷新周期上界（一周）。没有上界的话 `* 3600` 在极端配置下会溢出。
const MAX_TARKOV_REFRESH_HOURS: u64 = 168;

#[derive(Debug, Clone)]
pub struct Config {
    pub app_id: String,
    pub client_secret: String,
    pub api_base: String,
    pub intents: Intents,
    /// `None` 表示采用 `/gateway/bot` 返回的建议分片数。
    pub shards: Option<u32>,
    pub session_shards: usize,
    pub event_buffer: usize,
    pub dedup_capacity: u64,
    pub dispatch_concurrency: usize,
    pub render: RenderConfig,
    /// 覆盖网关地址（`QQBOT_GATEWAY_URL`）；`None` 表示走 `/gateway/bot` 探测。
    pub gateway_url: Option<String>,
    /// 消息持久化配置。`None` 表示不启用（词云退化为内存语料）。
    pub store: Option<StoreConfig>,
    /// 词云统计窗口：只看最近这段时间的消息。
    pub wordcloud_window: Duration,
    /// 日报插件配置。`None` 表示未配置 token，**该命令不会被注册**。
    pub daily: Option<DailyConfig>,
    /// 从消息收录的素材落盘根目录。
    pub resources_basepath: PathBuf,
    /// 塔科夫静态图目录（B9–B15）。`None` 表示不注册那个插件。
    pub tarkov_images_dir: Option<PathBuf>,
    /// 塔科夫数据自动刷新周期（小时）。`0` 表示关闭（手动命令仍可用）。
    pub tarkov_refresh_hours: u64,
    /// 系统控制者。`None` 表示沿用数据库里的值（首次建库会播种默认值）。
    pub system_controllers: Option<Vec<String>>,
    /// 日志级别（`RUST_LOG` > `config.toml` > 默认值，**已在这里解析完**）。
    pub log_level: String,
    /// `log_level` 的来源名（`RUST_LOG` / `log_level` / `默认值`）。
    ///
    /// 只给 `init_tracing` 报错时点名用 —— 有了它，日志级别就**只有一处**解析，
    /// 而不是「配置里算一遍、初始化时再读一次环境算一遍」。
    pub log_level_source: &'static str,
    /// 配置来源摘要，供启动日志打印。**不含任何密钥值**，只有来源名与路径。
    pub sources: String,
}

impl Config {
    pub fn api_config(&self) -> ApiClientConfig {
        ApiClientConfig {
            app_id: self.app_id.clone(),
            client_secret: self.client_secret.clone(),
            base_url: self.api_base.clone(),
        }
    }

    /// 按优先级加载配置：环境变量 > `config.toml` > 内置默认值。
    ///
    /// # Errors
    ///
    /// 以下情况返回错误（**不是**回退到默认值）：
    ///
    /// - 凭据在所有来源里都拿不到；
    /// - `QQBOT_CONFIG` 指定的文件不存在或读不出来；
    /// - `config.toml` 解析失败（含键名拼错 —— `deny_unknown_fields`）；
    /// - 某个 `QQBOT_*` 环境变量已设置但解析不了（如 `QQBOT_RETENTION_DAYS=abc`）。
    ///
    /// `config.toml` 不存在**本身不是错误**：环境变量给全了凭据就照常启动。
    pub fn load() -> Result<Self> {
        let env = EnvSource::process();
        // cwd 只在这里取一次：`discover` 保持纯函数，才能对「查找顺序」写测试。
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let found = discover(&env, &cwd)?;
        Self::resolve(&env, &found)
    }

    /// 纯函数：把「环境变量 + 配置文件」解析成最终配置。
    ///
    /// 拆出来是为了可测：测试传一个假 `EnvSource` 与内存里的 TOML 文本即可，
    /// 不需要（也无法）改真实进程环境。
    fn resolve(env: &EnvSource, found: &Discovered) -> Result<Self> {
        let file = found.config.as_ref();

        // ---- 凭据：env > config.toml ----
        let app_id = non_empty(env.get("QQBOT_APP_ID"))
            .or_else(|| file.and_then(|f| non_empty(f.app_id.as_deref())));
        let client_secret = non_empty(env.get("QQBOT_APP_SECRET"))
            .or_else(|| file.and_then(|f| non_empty(f.client_secret.as_deref())));

        let (Some(app_id), Some(client_secret)) = (app_id, client_secret) else {
            bail!(
                "未能获取凭据。已尝试：\n  · 环境变量 QQBOT_APP_ID / QQBOT_APP_SECRET\n  · 配置文件 {}\n\n复制模板后填写，或直接设置环境变量：\n  cp config.example.toml config.toml",
                found.path.display()
            );
        };

        // ---- 接口地址 ----
        let api_base = non_empty(env.get("QQBOT_API_BASE"))
            .or_else(|| file.and_then(|f| non_empty(f.api_base.as_deref())))
            .unwrap_or_else(|| qqbot_api::DEFAULT_API_BASE.to_string());
        let gateway_url = non_empty(env.get("QQBOT_GATEWAY_URL"))
            .or_else(|| file.and_then(|f| non_empty(f.gateway_url.as_deref())));

        // ---- 消息持久化 ----
        // db_path 是**三态**：未表态 → 继续往下找；表态为空 → 明确关闭；表态为路径 → 用它。
        // 所以这里不能用「空串视为未设置」的 `get()`，必须用 `get_raw()`。
        let db_path = match env.get_raw("QQBOT_DB_PATH") {
            Some(raw) if raw.trim().is_empty() => None,
            Some(raw) => Some(PathBuf::from(raw.trim())),
            None => match file.and_then(|f| f.db_path.as_deref()) {
                Some(raw) if raw.trim().is_empty() => None,
                Some(raw) => Some(PathBuf::from(raw.trim())),
                None => Some(PathBuf::from(DEFAULT_DB_PATH)),
            },
        };

        // clamp 同时给出下界与上界；上界保证下面 `* DAY_SECS` 不可能溢出。
        let retention_days = env
            .parsed::<u64>("QQBOT_RETENTION_DAYS")?
            .or(file.and_then(|f| f.retention_days))
            .unwrap_or(DEFAULT_RETENTION_DAYS)
            .clamp(1, MAX_RETENTION_DAYS);
        let window_days = env
            .parsed::<u64>("QQBOT_WORDCLOUD_WINDOW_DAYS")?
            .or(file.and_then(|f| f.wordcloud_window_days))
            .unwrap_or(DEFAULT_WORDCLOUD_WINDOW_DAYS)
            .clamp(1, MAX_RETENTION_DAYS);
        let store = db_path.map(|path| StoreConfig {
            path,
            retention: Duration::from_secs(retention_days * DAY_SECS),
            ..StoreConfig::default()
        });

        // ---- 日志：RUST_LOG 是既有的标准覆盖名，不另设 QQBOT_LOG_LEVEL ----
        // 来源名与取值一起算出来：`init_tracing` 只做「合法性校验 + 回退」，
        // 不再自己读一遍环境（否则优先级有两份实现，而生效的那份没有测试）。
        let (log_level, log_level_source) = match non_empty(env.get("RUST_LOG")) {
            Some(v) => (v, "RUST_LOG"),
            None => match file.and_then(|f| non_empty(f.log_level.as_deref())) {
                Some(v) => (v, "log_level"),
                None => (DEFAULT_LOG_LEVEL.to_string(), "默认值"),
            },
        };

        // ---- 并发 ----
        let session_shards = env
            .parsed::<usize>("QQBOT_SESSION_SHARDS")?
            .or(file.and_then(|f| f.session_shards))
            .unwrap_or_else(qqbot_core::recommended_shards)
            .clamp(1, MAX_SESSION_SHARDS);
        let dispatch_concurrency = env
            .parsed::<usize>("QQBOT_DISPATCH_CONCURRENCY")?
            .or(file.and_then(|f| f.dispatch_concurrency))
            .unwrap_or(DEFAULT_DISPATCH_CONCURRENCY)
            .clamp(1, MAX_DISPATCH_CONCURRENCY);
        let render_timeout_secs = env
            .parsed::<u64>("QQBOT_RENDER_TIMEOUT_SECS")?
            .or(file.and_then(|f| f.render.timeout_secs))
            .unwrap_or(DEFAULT_RENDER_TIMEOUT_SECS)
            .clamp(1, MAX_RENDER_TIMEOUT_SECS);

        // ---- 日报 ----
        // token 为空即视为**不启用**：宁可没有这个命令，也不要一个每次调用
        // 都必然失败的插件挂在帮助列表里。
        // 注意缓存时长只在启用时才解析 —— 关掉的功能不该因为一个拼错的
        // 环境变量而让整个进程起不来。
        let daily = match non_empty(env.get("QQBOT_DAILY_TOKEN"))
            .or_else(|| file.and_then(|f| non_empty(f.daily.token.as_deref())))
        {
            Some(token) => {
                let api_url = non_empty(env.get("QQBOT_DAILY_API_URL"))
                    .or_else(|| file.and_then(|f| non_empty(f.daily.api_url.as_deref())))
                    .unwrap_or_else(|| DEFAULT_DAILY_API_URL.to_string());
                let cache_secs = env
                    .parsed::<u64>("QQBOT_DAILY_CACHE_SECS")?
                    .or(file.and_then(|f| f.daily.cache_secs))
                    .unwrap_or(DEFAULT_DAILY_CACHE_SECS)
                    .clamp(1, MAX_DAILY_CACHE_SECS);
                Some(DailyConfig {
                    api_url,
                    token,
                    cache: Duration::from_secs(cache_secs),
                })
            }
            None => None,
        };

        // ---- 资源管理 ----
        let resources_basepath = PathBuf::from(
            non_empty(env.get("QQBOT_RESOURCES_BASEPATH"))
                .or_else(|| file.and_then(|f| non_empty(f.resources.basepath.as_deref())))
                .unwrap_or_else(|| DEFAULT_RESOURCES_BASEPATH.to_string()),
        );
        // ---- 塔科夫静态图（B9–B15） ----
        // 没配就不注册：这批图是固定的 19 个，没放图时注册了也只会报「读取失败」。
        let tarkov_images_dir = non_empty(env.get("QQBOT_TARKOV_IMAGES_DIR"))
            .or_else(|| file.and_then(|f| non_empty(f.tarkov.images_dir.as_deref())))
            .map(PathBuf::from);
        // ---- 塔科夫数据刷新周期 ----
        // 每一小时刷一次七个静态 JSON（约 21 MB）。`0` = 关闭自动刷新。
        let tarkov_refresh_hours = env
            .parsed::<u64>("QQBOT_TARKOV_REFRESH_HOURS")?
            .or(file.and_then(|f| f.tarkov.refresh_hours))
            .unwrap_or(DEFAULT_TARKOV_REFRESH_HOURS)
            .min(MAX_TARKOV_REFRESH_HOURS);

        // 显式配置时**覆盖数据库**，这也是控制者列表被改坏后的恢复通道。
        let system_controllers = match non_empty(env.get("QQBOT_SYSTEM_CONTROLLERS")) {
            Some(raw) => Some(split_list(&raw)),
            None => file.and_then(|f| f.resources.system_controllers.clone()),
        };

        Ok(Self {
            app_id,
            client_secret,
            api_base,
            // 群聊 + 单聊；需要按钮交互时再加上 INTERACTION。
            // intents / shards / event_buffer / dedup_capacity 刻意不做成配置项：
            // 它们是产品决策与内存上界，不是运维旋钮。
            intents: Intents::GROUP_AND_C2C_EVENT | Intents::INTERACTION,
            shards: None,
            session_shards,
            event_buffer: 2048,
            dedup_capacity: 8192,
            dispatch_concurrency,
            render: RenderConfig {
                timeout: Duration::from_secs(render_timeout_secs),
                ..RenderConfig::default()
            },
            gateway_url,
            store,
            wordcloud_window: Duration::from_secs(window_days * DAY_SECS),
            daily,
            resources_basepath,
            tarkov_images_dir,
            tarkov_refresh_hours,
            system_controllers,
            log_level,
            log_level_source,
            sources: describe_sources(env, found),
        })
    }
}

impl Default for Config {
    /// 内置默认值那一层：与 [`Config::resolve`] 在「环境变量与 `config.toml`
    /// 都没表态」时的取值一致。**凭据为空**，所以它连不上线上，
    /// 只服务测试与 `self-test`。
    ///
    /// 注意 `store` 默认是 `Some(data/qqbot.db)`（与产品默认一致）：
    /// 测试要落库时**必须显式换路径**，否则会写到仓库里的 `data/qqbot.db`。
    /// 产品路径也不要用它 —— 那是 `Config::load` 的活。
    fn default() -> Self {
        Self {
            app_id: String::new(),
            client_secret: String::new(),
            api_base: qqbot_api::DEFAULT_API_BASE.to_string(),
            // 与 `resolve` 一致：intents / shards / event_buffer / dedup_capacity
            // 是产品决策与内存上界，不是运维旋钮。
            intents: Intents::GROUP_AND_C2C_EVENT | Intents::INTERACTION,
            shards: None,
            session_shards: qqbot_core::recommended_shards(),
            event_buffer: 2048,
            dedup_capacity: 8192,
            dispatch_concurrency: DEFAULT_DISPATCH_CONCURRENCY,
            render: RenderConfig {
                timeout: Duration::from_secs(DEFAULT_RENDER_TIMEOUT_SECS),
                ..RenderConfig::default()
            },
            gateway_url: None,
            store: Some(StoreConfig {
                path: PathBuf::from(DEFAULT_DB_PATH),
                retention: Duration::from_secs(DEFAULT_RETENTION_DAYS * DAY_SECS),
                ..StoreConfig::default()
            }),
            wordcloud_window: Duration::from_secs(DEFAULT_WORDCLOUD_WINDOW_DAYS * DAY_SECS),
            daily: None,
            resources_basepath: PathBuf::from(DEFAULT_RESOURCES_BASEPATH),
            tarkov_images_dir: None,
            tarkov_refresh_hours: DEFAULT_TARKOV_REFRESH_HOURS,
            system_controllers: None,
            log_level: DEFAULT_LOG_LEVEL.to_string(),
            log_level_source: "默认值",
            sources: String::new(),
        }
    }
}

/// 生成「配置来源」摘要，供启动日志打印。
///
/// 只列**被设置过**的来源，不列默认值 —— 默认值不会让人困惑，
/// 「我改的到底是哪个文件」才会。
fn describe_sources(env: &EnvSource, found: &Discovered) -> String {
    let mut parts = Vec::new();

    // 不必排序：`EnvSource` 用 BTreeMap 存，`keys()` 本来就有序，
    // 这也让 `sources` 在多次运行之间是确定的。
    let env_keys: Vec<&str> = env
        .keys()
        .filter(|k| k.starts_with("QQBOT_") || *k == "RUST_LOG")
        .collect();
    if !env_keys.is_empty() {
        parts.push(format!("环境变量({})", env_keys.join(", ")));
    }
    if found.config.is_some() {
        parts.push(format!("配置文件({})", found.path.display()));
    }
    // 走到这里至少有一个来源：凭据必须来自环境变量或 config.toml，
    // 两者上面都登记过；都没有的话 resolve 早就报错返回了。
    parts.join(" + ")
}

/// 环境变量来源。
///
/// 单独抽出来是为了**可测试**：edition 2024 起 `env::set_var` 是 unsafe，
/// 而 workspace 禁用了 `unsafe_code`，所以测试无法改真实进程环境。
#[derive(Debug, Default, Clone)]
struct EnvSource {
    vars: BTreeMap<String, String>,
}

impl EnvSource {
    /// 读取真实进程环境。
    fn process() -> Self {
        Self {
            vars: std::env::vars().collect(),
        }
    }

    /// 构造一个假的环境（测试用）。
    #[cfg(test)]
    fn from_pairs(pairs: &[(&str, &str)]) -> Self {
        Self {
            vars: pairs
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
        }
    }

    fn keys(&self) -> impl Iterator<Item = &str> {
        self.vars.keys().map(String::as_str)
    }

    /// 已设置**且非空** → `Some`。空串一律视为「未设置」。
    fn get(&self, key: &str) -> Option<&str> {
        self.vars
            .get(key)
            .map(String::as_str)
            .filter(|v| !v.trim().is_empty())
    }

    /// 只要「设置过」就是 `Some`（可能是空串）。
    ///
    /// 用于空串**有特殊含义**的键（`QQBOT_DB_PATH=""` 表示关闭持久化）。
    fn get_raw(&self, key: &str) -> Option<&str> {
        self.vars.get(key).map(String::as_str)
    }

    /// 解析成 `T`：缺失 → `None`；存在但非法 → **报错**（不静默回退）。
    fn parsed<T>(&self, key: &str) -> Result<Option<T>>
    where
        T: std::str::FromStr,
        T::Err: std::fmt::Display,
    {
        match self.get(key) {
            None => Ok(None),
            Some(raw) => raw
                .trim()
                .parse::<T>()
                .map(Some)
                .map_err(|err| anyhow!("环境变量 {key} 的值 {raw:?} 无法解析：{err}")),
        }
    }
}

/// `config.toml` 的结构。
///
/// **全部字段可选**：没写的键落到默认值，所以升级新增键不会让旧配置文件失效。
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    app_id: Option<String>,
    client_secret: Option<String>,
    api_base: Option<String>,
    gateway_url: Option<String>,
    /// 显式 `""` 表示**关闭持久化**（与 `QQBOT_DB_PATH=""` 同义）。
    db_path: Option<String>,
    retention_days: Option<u64>,
    wordcloud_window_days: Option<u64>,
    log_level: Option<String>,
    session_shards: Option<usize>,
    dispatch_concurrency: Option<usize>,
    #[serde(default)]
    render: RenderSection,
    #[serde(default)]
    daily: DailySection,
    #[serde(default)]
    resources: ResourcesSection,
    #[serde(default)]
    tarkov: TarkovSection,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RenderSection {
    timeout_secs: Option<u64>,
}

/// `[daily]` 段。`token` 缺失或为空 → 不注册日报插件。
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct DailySection {
    api_url: Option<String>,
    token: Option<String>,
    cache_secs: Option<u64>,
}

/// `[tarkov]` 段。
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct TarkovSection {
    /// 静态图目录（B9–B15）。留空则该插件不注册。
    images_dir: Option<String>,
    /// 数据刷新周期（小时）。`0` 关闭自动刷新。
    refresh_hours: Option<u64>,
}

/// `[resources]` 段。
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ResourcesSection {
    /// 从消息收录的素材落盘根目录。
    basepath: Option<String>,
    /// 系统控制者。显式设置时覆盖数据库。
    system_controllers: Option<Vec<String>>,
}

/// 按逗号或空白切分列表，丢掉空项。
///
/// 环境变量里写列表只能用字符串，所以逗号与空白都当分隔符 ——
/// 手写配置时多打一个空格不该变成「多了一个空控制者」。
fn split_list(raw: &str) -> Vec<String> {
    raw.split([',', ';'])
        .flat_map(str::split_whitespace)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// 配置文件发现结果。
#[derive(Debug)]
struct Discovered {
    /// 查找过的路径。**即使文件不存在也填**，用于报错时告诉用户该往哪写。
    path: PathBuf,
    config: Option<FileConfig>,
}

/// 定位并解析 `config.toml`。
///
/// 查找顺序：`QQBOT_CONFIG` 指定 → `cwd` 及其父目录。
///
/// `cwd` 是**参数**而不是就地读 `std::env::current_dir()`：否则「查找顺序」与
/// 「`QQBOT_CONFIG` 指向不存在的文件必须报错」这两条规则根本没有测试面
/// （和 `resolve` 注入环境变量是同一个理由）。
fn discover(env: &EnvSource, cwd: &Path) -> Result<Discovered> {
    // 显式指定路径时**必须存在**：静默回退到默认路径会让「配置没生效」
    // 变成一件完全无法察觉的事。
    if let Some(raw) = env.get("QQBOT_CONFIG") {
        let path = PathBuf::from(raw);
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("读取 QQBOT_CONFIG 指定的 {} 失败", path.display()))?;
        let config = parse_file(&path, &text)?;
        return Ok(Discovered {
            path,
            config: Some(config),
        });
    }

    // 向上找，这样在子目录里 `cargo run` 也能找到仓库根的配置。
    let mut dir: Option<&Path> = Some(cwd);
    while let Some(d) = dir {
        let candidate = d.join(CONFIG_FILE);
        if candidate.is_file() {
            let text = std::fs::read_to_string(&candidate)
                .with_context(|| format!("读取 {} 失败", candidate.display()))?;
            let config = parse_file(&candidate, &text)?;
            return Ok(Discovered {
                path: candidate,
                config: Some(config),
            });
        }
        dir = d.parent();
    }

    Ok(Discovered {
        path: cwd.join(CONFIG_FILE),
        config: None,
    })
}

fn parse_file(path: &Path, text: &str) -> Result<FileConfig> {
    toml::from_str(text).with_context(|| format!("解析 {} 失败", path.display()))
}

/// 空串与纯空白视为「未设置」，避免 `app_id = ""` 这种占位被当成真凭据。
///
/// 收 `Option<&str>` 而不是 `Option<String>`：调用点一边是环境变量的 `&str`，
/// 一边是配置文件里 `Option<String>` 的字段，收借用能让两边都不分配。
fn non_empty(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 入库的配置模板必须能被解析 —— 键名写错、类型写错、或出现代码里
    /// 不存在的键（`deny_unknown_fields`），这个测试都会红。
    const EXAMPLE: &str = include_str!("../config.example.toml");

    fn env(pairs: &[(&str, &str)]) -> EnvSource {
        EnvSource::from_pairs(pairs)
    }

    fn found(toml_text: Option<&str>) -> Discovered {
        Discovered {
            path: PathBuf::from("config.toml"),
            config: toml_text.map(|t| toml::from_str(t).expect("测试用 TOML 必须合法")),
        }
    }

    /// 建一个干净的测试目录（相对 `target/`，落在 gitignore 范围内）。
    ///
    /// 每个用例一个独立目录：`discover` 会**逐级向上**找 `config.toml`，
    /// 共用目录会让「更近的那份赢」这类断言互相干扰。
    fn test_dir(name: &str) -> PathBuf {
        let dir = PathBuf::from("target/config-test").join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("创建测试目录失败");
        dir
    }

    fn resolve(pairs: &[(&str, &str)], toml_text: Option<&str>) -> Result<Config> {
        Config::resolve(&env(pairs), &found(toml_text))
    }

    /// 带凭据的最小环境，方便测其他键。
    fn creds<'a>(pairs: &'a [(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
        let mut v = vec![("QQBOT_APP_ID", "id"), ("QQBOT_APP_SECRET", "sec")];
        v.extend_from_slice(pairs);
        v
    }

    /// 塔科夫刷新周期：默认 1 小时，环境变量优先，上界 168（一周）。
    #[test]
    fn tarkov_refresh_hours_defaults_to_one_hour_and_is_capped() {
        let base = resolve(&creds(&[]), None).unwrap();
        assert_eq!(base.tarkov_refresh_hours, 1, "默认每小时刷新");

        let off = resolve(&creds(&[("QQBOT_TARKOV_REFRESH_HOURS", "0")]), None).unwrap();
        assert_eq!(off.tarkov_refresh_hours, 0, "0 表示关闭自动刷新");

        // 上界是功能性代码：没有它，极端值会把 `* 3600` 推到溢出边缘。
        let huge = resolve(&creds(&[("QQBOT_TARKOV_REFRESH_HOURS", "100000")]), None).unwrap();
        assert_eq!(huge.tarkov_refresh_hours, MAX_TARKOV_REFRESH_HOURS);

        // 写了但解析不了必须报错，不能静默回退（与其它数值键一致）。
        let bad = resolve(&creds(&[("QQBOT_TARKOV_REFRESH_HOURS", "abc")]), None);
        assert!(bad.is_err(), "非法值要报错: {bad:?}");

        // config.toml 的 [tarkov] refresh_hours 也认。
        let from_file = resolve(
            &creds(&[]),
            Some("app_id = \"a\"\nclient_secret = \"s\"\n[tarkov]\nrefresh_hours = 6\n"),
        )
        .unwrap();
        assert_eq!(from_file.tarkov_refresh_hours, 6);
    }

    #[test]
    fn example_template_parses() {
        let parsed: FileConfig = toml::from_str(EXAMPLE).expect("config.example.toml 必须可解析");
        // 模板里的凭据是空占位，必须被当成「未设置」。
        assert_eq!(non_empty(parsed.app_id.as_deref()), None);
        assert_eq!(non_empty(parsed.client_secret.as_deref()), None);
    }

    #[test]
    fn all_keys_are_accepted() {
        // 这个字面量同时是「schema 清单」：改字段名会让它失败。
        let text = r#"
            app_id = "a"
            client_secret = "s"
            api_base = "https://example.invalid"
            gateway_url = "wss://example.invalid"
            db_path = "x.db"
            retention_days = 1
            wordcloud_window_days = 1
            log_level = "warn"
            session_shards = 1
            dispatch_concurrency = 1
            [render]
            timeout_secs = 1
            [daily]
            api_url = "https://example.invalid/api"
            token = "t"
            cache_secs = 1
            [resources]
            basepath = "data/x"
            system_controllers = ["abc"]
            [tarkov]
            images_dir = "D:/img/tarkov_map"
        "#;
        let parsed: FileConfig = toml::from_str(text).expect("所有已暴露的键都必须被接受");
        assert_eq!(parsed.retention_days, Some(1));
        assert_eq!(parsed.render.timeout_secs, Some(1));
        assert_eq!(parsed.daily.cache_secs, Some(1));
        assert_eq!(parsed.resources.basepath.as_deref(), Some("data/x"));
        assert_eq!(parsed.tarkov.images_dir.as_deref(), Some("D:/img/tarkov_map"));
    }

    /// 两个「可选路径」键：塔科夫静态图目录（默认不注册，没配就不注册那个插件）
    /// 与资源落盘根目录。空串一律与「未设置」同义。
    #[test]
    fn optional_paths_default_and_env_wins() {
        let cfg = resolve(&creds(&[]), None).unwrap();
        assert!(cfg.tarkov_images_dir.is_none(), "没配就不该注册那个插件");
        assert_eq!(cfg.resources_basepath, PathBuf::from(DEFAULT_RESOURCES_BASEPATH));
        assert!(cfg.system_controllers.is_none(), "未显式配置时应沿用数据库");

        let cfg = resolve(&creds(&[("QQBOT_TARKOV_IMAGES_DIR", "D:/maps")]), None).unwrap();
        assert_eq!(cfg.tarkov_images_dir, Some(PathBuf::from("D:/maps")));

        // 显式空串与未设置同义 —— 否则用户没法用环境变量关掉文件里的配置。
        let cfg = resolve(&creds(&[("QQBOT_TARKOV_IMAGES_DIR", "  ")]), None).unwrap();
        assert!(cfg.tarkov_images_dir.is_none());

        let cfg = resolve(&creds(&[("QQBOT_RESOURCES_BASEPATH", "D:/img")]), None).unwrap();
        assert_eq!(cfg.resources_basepath, PathBuf::from("D:/img"));
    }

    /// 控制者列表：逗号与空白都算分隔符（多打一个空格不该变成「多了一个空控制者」），
    /// 并且环境变量优先于文件。
    #[test]
    fn system_controllers_parsing_and_precedence() {
        let cfg = resolve(&creds(&[("QQBOT_SYSTEM_CONTROLLERS", "a,b")]), None).unwrap();
        assert_eq!(cfg.system_controllers, Some(vec!["a".into(), "b".into()]));

        // 多打一个空格不该变成「多了一个空控制者」。
        let cfg = resolve(&creds(&[("QQBOT_SYSTEM_CONTROLLERS", "a, b  c")]), None).unwrap();
        assert_eq!(
            cfg.system_controllers,
            Some(vec!["a".into(), "b".into(), "c".into()])
        );

        // 同一个切分函数：分号也算分隔符，空项要丢掉。
        assert_eq!(split_list("a,,b"), vec!["a", "b"]);
        assert_eq!(split_list("  a   b  "), vec!["a", "b"]);
        assert_eq!(split_list("a;b"), vec!["a", "b"]);
        assert!(split_list("  ").is_empty());

        // 环境变量 > 文件。
        let toml = "[resources]\nsystem_controllers = [\"from-file\"]";
        let cfg = resolve(&creds(&[]), Some(toml)).unwrap();
        assert_eq!(cfg.system_controllers, Some(vec!["from-file".into()]));

        let cfg = resolve(&creds(&[("QQBOT_SYSTEM_CONTROLLERS", "from-env")]), Some(toml)).unwrap();
        assert_eq!(cfg.system_controllers, Some(vec!["from-env".into()]));
    }

    /// 日报的典型配置片段，多个用例共用。
    const DAILY_TOML: &str = r#"
[daily]
token = "ft"
api_url = "https://f.invalid"
cache_secs = 60
"#;

    /// token 为空串的日报片段 —— 应与「未设置」等价。
    const EMPTY_DAILY_TOML: &str = r#"
[daily]
token = ""
"#;

    #[test]
    fn daily_is_disabled_without_token() {
        // 没配 token 就不该注册这个命令 —— 宁可没有，也不要一个必然失败的插件。
        assert!(resolve(&creds(&[]), None).unwrap().daily.is_none());
        // 空串与「未设置」等价，这点与 app_id 的处理保持一致。
        assert!(resolve(&creds(&[("QQBOT_DAILY_TOKEN", "")]), None).unwrap().daily.is_none());
        let blank = resolve(&creds(&[]), Some(EMPTY_DAILY_TOML)).unwrap();
        assert!(blank.daily.is_none());
    }

    /// 日报配置：默认值 → 文件 → 环境变量（环境变量只覆盖它自己那一个键），
    /// 外加缓存时长的上下界，以及「非法就报错、但没启用时不拦启动」。
    #[test]
    fn daily_sources_bounds_and_loud_errors() {
        let file = resolve(&creds(&[]), Some(DAILY_TOML)).unwrap();
        let d = file.daily.expect("配了 token 就应当启用");
        assert_eq!(d.token, "ft");
        assert_eq!(d.api_url, "https://f.invalid");
        assert_eq!(d.cache, Duration::from_secs(60));

        // 环境变量优先，且只覆盖它自己那一个键。
        let from_env = resolve(
            &creds(&[("QQBOT_DAILY_TOKEN", "et"), ("QQBOT_DAILY_CACHE_SECS", "5")]),
            Some(DAILY_TOML),
        )
        .unwrap();
        let d = from_env.daily.expect("应当启用");
        assert_eq!(d.token, "et");
        assert_eq!(d.cache, Duration::from_secs(5));
        assert_eq!(d.api_url, "https://f.invalid", "未覆盖的键应当保留文件里的值");

        // 只给 token 时，其余走默认值。
        let d = resolve(&creds(&[("QQBOT_DAILY_TOKEN", "t")]), None).unwrap().daily.unwrap();
        assert_eq!(d.api_url, DEFAULT_DAILY_API_URL);
        assert_eq!(d.cache, Duration::from_secs(DEFAULT_DAILY_CACHE_SECS));

        // 上界：缓存超过一天会让「日报」永远停在同一天。
        let d = resolve(
            &creds(&[("QQBOT_DAILY_TOKEN", "t"), ("QQBOT_DAILY_CACHE_SECS", "99999999")]),
            None,
        )
        .unwrap()
        .daily
        .unwrap();
        assert_eq!(d.cache, Duration::from_secs(MAX_DAILY_CACHE_SECS));

        // 0 秒缓存等于没有缓存，钳到 1 秒。
        let d = resolve(
            &creds(&[("QQBOT_DAILY_TOKEN", "t"), ("QQBOT_DAILY_CACHE_SECS", "0")]),
            None,
        )
        .unwrap()
        .daily
        .unwrap();
        assert_eq!(d.cache, Duration::from_secs(1));

        // 「缺失」用默认，「非法」直接报错 —— 与其它键一致。
        let err = resolve(
            &creds(&[("QQBOT_DAILY_TOKEN", "t"), ("QQBOT_DAILY_CACHE_SECS", "abc")]),
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("QQBOT_DAILY_CACHE_SECS"), "{err}");

        // 但功能没启用时不该因为它而拒绝启动。
        assert!(resolve(&creds(&[("QQBOT_DAILY_CACHE_SECS", "abc")]), None).is_ok());
    }

    #[test]
    fn unknown_key_is_rejected() {
        let err = toml::from_str::<FileConfig>("nope = 1").unwrap_err();
        assert!(err.to_string().contains("nope"), "报错应点名未知的键：{err}");
    }

    /// 优先级：环境变量 > `config.toml` > 内置默认值（用 retention 作代表），
    /// 并顺带盯住「什么都没设」时的那一组默认值。
    #[test]
    fn precedence_env_over_file_over_default() {
        // 只有默认值。
        let cfg = resolve(&creds(&[]), None).unwrap();
        let store = cfg.store.as_ref().unwrap();
        assert_eq!(store.path, PathBuf::from(DEFAULT_DB_PATH));
        assert_eq!(store.retention, Duration::from_secs(DEFAULT_RETENTION_DAYS * DAY_SECS));
        assert_eq!(cfg.log_level, DEFAULT_LOG_LEVEL);
        assert_eq!(cfg.dispatch_concurrency, DEFAULT_DISPATCH_CONCURRENCY);
        assert_eq!(cfg.render.timeout, Duration::from_secs(DEFAULT_RENDER_TIMEOUT_SECS));
        // 只有凭据是环境变量给的，所以来源摘要里只应出现环境变量。
        assert_eq!(cfg.sources, "环境变量(QQBOT_APP_ID, QQBOT_APP_SECRET)");

        // 文件压过默认值。
        let cfg = resolve(&creds(&[]), Some("retention_days = 20")).unwrap();
        assert_eq!(cfg.store.unwrap().retention, Duration::from_secs(20 * DAY_SECS));

        // 环境变量压过文件。
        let cfg = resolve(&creds(&[("QQBOT_RETENTION_DAYS", "10")]), Some("retention_days = 20")).unwrap();
        assert_eq!(cfg.store.unwrap().retention, Duration::from_secs(10 * DAY_SECS));
    }

    /// 各种上界都是功能性代码：`retention_days * DAY_SECS` 是不检查的乘法，
    /// release 下回绕会把整张表清掉。而「写了但解析不了」必须报错，不能静默回退。
    #[test]
    fn bounds_are_clamped_and_malformed_values_are_loud() {
        let cfg = resolve(&creds(&[("QQBOT_RETENTION_DAYS", "99999999")]), None).unwrap();
        assert_eq!(
            cfg.store.unwrap().retention,
            Duration::from_secs(MAX_RETENTION_DAYS * DAY_SECS)
        );

        // 分片数决定 `SessionRegistry` 内部 Vec 的长度，同样有上界。
        let cfg = resolve(&creds(&[("QQBOT_SESSION_SHARDS", "99999999")]), None).unwrap();
        assert_eq!(cfg.session_shards, MAX_SESSION_SHARDS);

        // 非法值要点名那个环境变量。
        let err = resolve(&creds(&[("QQBOT_RETENTION_DAYS", "abc")]), None).unwrap_err();
        assert!(err.to_string().contains("QQBOT_RETENTION_DAYS"), "{err}");
    }

    #[test]
    fn empty_env_var_is_treated_as_unset() {
        // 空串不是「非法值」，而是「没设置」：应当让 config.toml 接管。
        let cfg = resolve(
            &[("QQBOT_APP_ID", ""), ("QQBOT_APP_SECRET", "")],
            Some("app_id = \"file-id\"\nclient_secret = \"file-sec\""),
        )
        .unwrap();
        assert_eq!(cfg.app_id, "file-id");
        assert_eq!(cfg.client_secret, "file-sec");
    }

    /// 停用持久化：环境变量置空（并压过文件里的路径）与文件里显式 `db_path = ""` 同义。
    #[test]
    fn empty_db_path_disables_persistence() {
        let cfg = resolve(&creds(&[("QQBOT_DB_PATH", "")]), Some("db_path = \"from-file.db\"")).unwrap();
        assert!(cfg.store.is_none(), "环境变量置空应关闭持久化，并压过文件里的路径");

        let cfg = resolve(&creds(&[]), Some("db_path = \"\"")).unwrap();
        assert!(cfg.store.is_none());
    }

    #[test]
    fn missing_credentials_points_at_the_template() {
        let err = resolve(&[], None).unwrap_err().to_string();
        assert!(err.contains("config.example.toml"), "报错要给出下一步动作：{err}");
        assert!(err.contains("QQBOT_APP_ID"), "{err}");
    }

    #[test]
    fn sources_do_not_leak_secrets() {
        let cfg = resolve(
            &creds(&[("QQBOT_DB_PATH", "x.db")]),
            Some("retention_days = 7"),
        )
        .unwrap();
        assert!(!cfg.sources.contains("sec"), "{}", cfg.sources);
        assert!(cfg.sources.contains("QQBOT_APP_ID"), "{}", cfg.sources);
        assert!(cfg.sources.contains("配置文件"), "{}", cfg.sources);
    }

    /// `discover` 的查找顺序：`QQBOT_CONFIG` 指定（**必须存在**）→
    /// 从 `cwd` 逐级向上找 `config.toml`，最近的那份赢。
    #[test]
    fn discover_honours_the_explicit_path_and_walks_up() {
        let src = env(&[("QQBOT_CONFIG", "C:\\tmp\\qqbot.toml")]);
        assert_eq!(src.get("QQBOT_CONFIG"), Some("C:\\tmp\\qqbot.toml"));
        // 空串视为未设置，会退回默认查找路径。
        assert_eq!(env(&[("QQBOT_CONFIG", "  ")]).get("QQBOT_CONFIG"), None);

        let dir = test_dir("explicit");
        // 默认名字的那份也在：显式指定的必须赢。
        std::fs::write(dir.join(CONFIG_FILE), "app_id = \"from-default\"").unwrap();
        let explicit = dir.join("custom.toml");
        std::fs::write(&explicit, "app_id = \"from-explicit\"").unwrap();

        let discovered = discover(&env(&[("QQBOT_CONFIG", explicit.to_str().unwrap())]), &dir).unwrap();
        assert_eq!(discovered.path, explicit, "显式指定的路径应当压过默认查找");
        assert_eq!(
            discovered.config.and_then(|f| f.app_id).as_deref(),
            Some("from-explicit")
        );

        // 指向不存在的文件必须**报错**：静默回退到默认路径会让「配置没生效」
        // 变成一件完全无法察觉的事。
        let missing = dir.join("nope.toml");
        let err = discover(&env(&[("QQBOT_CONFIG", missing.to_str().unwrap())]), &dir)
            .unwrap_err()
            .to_string();
        assert!(err.contains("QQBOT_CONFIG"), "{err}");

        // 未设 `QQBOT_CONFIG` 时：从 `cwd` 逐级向上找 `config.toml`，最近的那份赢。
        let dir = test_dir("walk-up");
        let sub = dir.join("a").join("b");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(dir.join(CONFIG_FILE), "app_id = \"outer\"").unwrap();

        // 在子目录里也能找到上层那份 —— 这就是「在子目录里 cargo run」的场景。
        let discovered = discover(&env(&[]), &sub).unwrap();
        assert_eq!(discovered.path, dir.join(CONFIG_FILE));
        assert_eq!(discovered.config.and_then(|f| f.app_id).as_deref(), Some("outer"));

        // 更近的那份赢。
        std::fs::write(sub.join(CONFIG_FILE), "app_id = \"inner\"").unwrap();
        let discovered = discover(&env(&[]), &sub).unwrap();
        assert_eq!(discovered.path, sub.join(CONFIG_FILE));
        assert_eq!(discovered.config.and_then(|f| f.app_id).as_deref(), Some("inner"));
    }
}
