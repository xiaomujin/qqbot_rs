//! 资源映射的持久化。
//!
//! 数据库只存**路径**，素材本身留在磁盘上 —— 换图时直接替换文件即可，
//! 数据库不用动，也不需要任何缓存失效逻辑。
//!
//! 资源分两种作用域：群自建的只在该群可见，系统级的全局可见。
//! 触发时**群优先、系统兜底**（见 `qqbot-plugins` 的 `ResourcePlugin`）。

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Context, Result};
use rusqlite::{Connection, OptionalExtension, Transaction};

use crate::model::now_unix;

/// 首次建库时播种的系统控制者。
pub const DEFAULT_SYSTEM_CONTROLLER: &str = "5CF47107AFE2275EE0173D298F6FF07E";

/// 系统控制者列表在 `settings` 表里的键名。
///
/// **store 私有**：名单是 store 的领域概念，插件不该自己拼键名或解 JSON。
const SYSTEM_CONTROLLERS_KEY: &str = "system_controllers";

/// 系统资源的 `owner_id` 哨兵值。
///
/// **必须是空串而不是 NULL**：SQLite 的 UNIQUE 索引把 NULL 视为互不相等，
/// 用 NULL 会让 `PRIMARY KEY (keyword, scope, owner_id)` 拦不住重复 ——
/// 而「同一作用域内关键词唯一」正是靠它保证的。
pub const SYSTEM_OWNER: &str = "";

/// 上一次**成功**刷新塔科夫数据的时刻（unix 秒，存在 `settings` 表里）。
///
/// 刷新器用它判断「启动时该不该立刻回填」，`ensure_tarkov_tables` 重建表时删它。
/// 放在 `settings` 而不是 `meta`：它是运维可见的运行状态，与系统控制者名单同类；
/// `meta` 只放结构性的版本号。
pub const REFRESH_SETTING_KEY: &str = "tarkov_refreshed_at";

/// 同一份塔科夫快照的三类数据行数。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TarkovCounts {
    pub items: i64,
    pub ammo: i64,
    pub tasks: i64,
}

fn snapshot_counts(conn: &Connection) -> Result<TarkovCounts> {
    Ok(conn.query_row(
        "SELECT (SELECT COUNT(*) FROM tarkov_item), (SELECT COUNT(*) FROM ammo), \
                (SELECT COUNT(*) FROM tarkov_task)",
        [],
        |r| Ok(TarkovCounts { items: r.get(0)?, ammo: r.get(1)?, tasks: r.get(2)? }),
    )?)
}

/// 资源作用域。
///
/// 与消息的 [`crate::Scope`] 名字相近但语义无关，所以刻意分开命名。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceScope {
    /// 某个群自建，只在该群可见。
    Group,
    /// 全局可见。
    System,
}

impl ResourceScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Group => "group",
            Self::System => "system",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "group" => Some(Self::Group),
            "system" => Some(Self::System),
            _ => None,
        }
    }
}

fn parse_scope(raw: &str) -> Result<ResourceScope> {
    ResourceScope::parse(raw).with_context(|| format!("未知的资源作用域 {raw:?}"))
}

/// 一条资源的元数据（不含文件内容）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resource {
    pub id: i64,
    pub scope: ResourceScope,
    pub owner_id: String,
    pub name: String,
    pub path: PathBuf,
    pub file_name: String,
    /// 官方富媒体的 FileType：1 图片 / 2 视频 / 3 语音 / 4 文件。
    pub file_type: u8,
    pub description: Option<String>,
}

/// 关键词索引项。启动时整表读出来建内存索引。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeywordEntry {
    pub keyword: String,
    pub scope: ResourceScope,
    pub owner_id: String,
    pub resource_id: i64,
}

/// 新增 / 覆盖资源时的输入。
#[derive(Debug, Clone)]
pub struct ResourceSpec {
    pub scope: ResourceScope,
    pub owner_id: String,
    pub name: String,
    pub path: PathBuf,
    pub file_name: String,
    pub file_type: u8,
    pub description: Option<String>,
}

const RESOURCE_COLUMNS: &str =
    "id, scope, owner_id, name, path, file_name, file_type, description";

/// 一条 B 站订阅。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BiliSubscription {
    /// UP 主的 UID。
    pub uid: String,
    /// UP 主昵称（订阅时抓的快照）。
    pub name: String,
    pub created_at: i64,
}

/// 一发弹药。
///
/// 字段对齐 cq-bot 的 `bullet` 表（MIT），但只保留静态 JSON 里真实存在、
/// 且玩家真正会看的那几项。
#[derive(Debug, Clone, PartialEq)]
pub struct Ammo {
    /// 游戏内物品 id。
    pub id: String,
    /// 可读 slug，如 `556x45mm-m855`。检索与显示都用它。
    pub normalized_name: String,
    /// 中文名，来自 `regular/items_zh` 的 `<id> Name`。解析不到时为 `None`。
    pub name_zh: Option<String>,
    pub caliber: String,
    pub damage: i64,
    pub penetration_power: i64,
    pub armor_damage: i64,
    /// 0.0 ~ 1.0 的比例。
    pub fragmentation_chance: f64,
    pub initial_speed: i64,
    pub projectile_count: i64,
    pub tracer: bool,
    pub base_price: i64,
}
impl Ammo {
    /// 显示名：中文名 → slug。
    ///
    /// 语言包缺条目时（上游偶发）退回 slug，不显示空字符串 ——
    /// 列表第一行空着比显示 slug 更像坏了。
    pub fn display_name(&self) -> &str {
        self.name_zh.as_deref().unwrap_or(&self.normalized_name)
    }
}


/// 一个塔科夫任务。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TarkovTask {
    pub id: String,
    /// 可读 slug，如 `gunsmith-part-1`。
    pub normalized_name: String,
    /// 中文名，来自 `regular/tasks_zh` 语言包。实测 515/515 命中。
    ///
    /// 类型上仍可空：列要兼容旧库，导入器则**强制非空**（缺了就不写库）。
    pub name_zh: Option<String>,
    /// 英文名，由 `normalizedName` 反推（`the-punisher-part-1` → `The Punisher Part 1`）。
    pub name_en: Option<String>,
    /// 商人的可读 slug，如 `prapor`。
    pub trader: String,
    /// 商人的中文名与头像。
    pub trader_name_zh: Option<String>,
    pub trader_image: String,
    /// 任务图标。
    pub task_image: String,
    /// 任务发生的地图 slug，空串表示不限地图。
    pub map: String,
    /// 地图中文名，来自 `regular/maps_zh`。
    pub map_name_zh: Option<String>,
    pub min_level: i64,
    pub is_kappa: bool,
    pub is_lightkeeper: bool,
    pub experience: i64,
    pub wiki_link: String,
    /// 阵营（`USEC` / `BEAR`）。上游的 `Any` 在导入时就被过滤掉，空串表示不限。
    pub faction: Option<String>,
    /// 是否可重复接取。
    pub restartable: bool,
    /// 本次导入的 unix 秒。
    pub updated_at: i64,
}

/// 任务目标。
///
/// 这里**故意没有** `count` / `is_optional` / `is_raid` / `time` 这些字段：
/// 它们在导入时就已经折进 `display_text` 与 `marks` 了。
/// 再存一份原始字段看着无害，实际是「两处真相」——
/// 渲染层早晚会挑一处读，于是「×1 要不要显示」这种判断要在两个地方各写一遍。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TarkovObjective {
    /// 上游的 `type`：`visit` / `shoot` / `giveItem` / `findItem` …
    ///
    /// **兜底的关键** —— 它是个稳定的枚举，万一新目标还没进语言包，
    /// 导入时靠它拼出「击杀」这类通用文案。渲染已经不用它，留着是排障。
    pub objective_type: String,
    /// 静态 JSON 里的 `description`。实测它就是**目标自己的 id**，
    /// 一个翻译键 —— 直接显示给用户等于显示一串 hex。
    pub description_key: String,
    /// **导入时拼好的正文**：「在海关使用 AKS-74U 消灭 Scav ×25」。
    ///
    /// 数量并进正文、×1 省掉、语言包缺失时退回通用文案 —— 都在导入时做完一次。
    /// 渲染层拿到什么印什么。
    pub display_text: String,
    /// **导入时拼好的附加标记**（可选 / 战局内 / 时间窗口），`|` 分隔，空串表示没有。
    ///
    /// 存 `|` 而不是 ` · `：标记怎么呈现是排版的事，由渲染层按版式决定 ——
    /// 目标少时走块引用，目标多时整段塞进代码块、标记只能写在行内。
    pub marks: String,
}

/// 任务奖励的一行。
#[derive(Debug, Clone, PartialEq)]
pub struct TarkovReward {
    /// `standing`（商人声望）/ `item`（物品）/ `skill`（技能）/ `unlock`（解锁）。
    pub kind: String,
    /// 商人或物品的上游 id。
    pub ref_id: String,
    pub name_zh: Option<String>,
    /// 声望是小数（0.1），物品是整数，用 f64 通吃。
    pub amount: f64,
    /// 结构化补充的 JSON：工艺解锁的 `{station, level}` 等。
    pub extra: Option<String>,
}

/// 前置任务的一行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TarkovPrereq {
    pub prereq_id: String,
    /// 上游给的是数组（如 `["complete"]`），这里拍平成逗号分隔。
    pub status: String,
}

/// 后续任务的一行。
///
/// 上游没有这个方向的数据，由 `taskRequirements` 反转得到。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TarkovSuccessor {
    pub successor_id: String,
    /// 与前置一样是 `complete` / `active` / `failed`，逗号分隔。
    pub status: String,
}

/// 任务需要的一组钥匙：一张地图 + 这张地图上要的钥匙。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TarkovTaskKey {
    /// 地图中文名，空串表示上游没给地图。
    pub map_name: String,
    /// 该地图上的钥匙名，`、` 连接 —— 导入时已用语言包解析。
    pub keys: String,
}

/// 失败条件的一行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TarkovTaskFail {
    /// 会把本任务判失败的任务名（导入时已解析成中文）。
    pub task_name: String,
    /// `complete` / `active` / `failed`，逗号分隔。
    pub status: String,
}

/// 一个任务的完整内容：任务本身 + 六张子表。
#[derive(Debug, Clone, PartialEq)]
pub struct TarkovTaskDetail {
    pub task: TarkovTask,
    pub objectives: Vec<TarkovObjective>,
    pub rewards: Vec<TarkovReward>,
    pub prereqs: Vec<TarkovPrereq>,
    pub successors: Vec<TarkovSuccessor>,
    /// 需要钥匙，一行一张地图。
    pub keys: Vec<TarkovTaskKey>,
    /// 商人的接取门槛，每行一句人话（导入时拼好，渲染层只管加 `- `）。
    pub requirements: Vec<String>,
    /// 失败条件。
    pub fails: Vec<TarkovTaskFail>,
}

/// 一件塔科夫物品（含跳蚤价格）。
///
/// 字段口径逐条说明见 `schema.rs` 的 `tarkov_item` DDL —— 这里只强调两件事：
/// 价格类字段**可以为 None**（5148 件里近 2000 件没有跳蚤数据），
/// 而 `None` 与 0 是两种完全不同的意思，渲染层必须区分。
///
/// 派生 `Default` 只为测试与占位（全是 0 / 空）：生产路径一律来自 `read_item`。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TarkovItem {
    pub id: String,
    /// 可读 slug，如 `colt-m4a1-556x45-assault-rifle`。
    pub normalized_name: String,
    /// 中文名，来自 `regular/items_zh`。
    pub name_zh: Option<String>,
    /// 商人基础价。
    pub base_price: i64,
    /// 跳蚤市场价。`None` 表示这件物品没有跳蚤数据（实测 5498 件里 3550 件有）。
    pub last_low_price: Option<i64>,
    pub avg24h_price: Option<i64>,
    pub low24h_price: Option<i64>,
    pub high24h_price: Option<i64>,
    /// 48 小时绝对变化（RUB，可负）。
    pub change_48h: Option<i64>,
    /// 48 小时百分比变化（`-27.38` 表示 −27.38%），上游算好的。
    pub change_48h_percent: Option<f64>,
    /// 当前挂单数。
    pub offer_count: Option<i64>,
    /// 卖给商人最赚的那一家的昵称与 RUB 报价。
    pub sell_trader_name: Option<String>,
    pub sell_trader_price: Option<i64>,
    /// 跳蚤市场准入等级（0 表示未给）。
    pub min_level_flea: i64,
    pub grid_w: i64,
    pub grid_h: i64,
    pub weight: f64,
    pub icon_url: Option<String>,
    pub image_url: Option<String>,
    pub wiki_link: Option<String>,
    pub dev_link: Option<String>,
    /// 上游价格扫描时刻（unix 秒）。
    pub last_scan: Option<i64>,
}

impl TarkovItem {
    /// 显示名：中文名 → slug。
    pub fn display_name(&self) -> &str {
        self.name_zh.as_deref().unwrap_or(&self.normalized_name)
    }

    /// 跳蚤参考价：24 小时均价优先，其次最低挂牌。
    ///
    /// 两者都没有就是 `None` —— 绝不能回退成 0，那会被读成「不值钱」。
    pub fn flea_price(&self) -> Option<i64> {
        self.avg24h_price.or(self.last_low_price)
    }

    /// 每格价值：跳蚤参考价 ÷ 占格数。占格为 0（上游没给）或没有跳蚤价时为 `None`。
    ///
    /// 塔科夫玩家的核心指标：同样 10 万，占 1 格与占 6 格不是一回事。
    pub fn value_per_slot(&self) -> Option<i64> {
        let slots = self.grid_w * self.grid_h;
        if slots <= 0 {
            return None;
        }
        self.flea_price().map(|price| price / slots)
    }
}

/// 拼出「按 slug 片段检索」的 SQL 与参数。
///
/// 弹药 / 任务 / 物品三个检索方法本来各抄了一遍同样的拼装逻辑，
/// 连 `for i in 0..tokens.len()` 都一模一样。抽出来之后，
/// 加一个新的可检索表只需要写它自己的列映射。
///
/// `select` 必须是**本文件里的常量**，绝不能来自外部输入 ——
/// 它会被直接拼进 SQL。
///
/// `columns` 里多个列之间是 **OR** —— 任务既有英文 slug 又有中文名，
/// 用户打哪个都该查到。多个 token 之间仍然是 AND。
///
/// 同一个 token 的多个列**复用同一个占位符**，所以参数个数还是每个 token 一个。
fn like_query(
    select: &str,
    columns: &[&str],
    tokens: &[String],
    limit: usize,
) -> (String, Vec<rusqlite::types::Value>) {
    let mut sql = format!("{select} WHERE 1 = 1");
    for (i, _) in tokens.iter().enumerate() {
        let clause: Vec<String> = columns
            .iter()
            .map(|c| format!("{c} LIKE ?{}", i + 1))
            .collect();
        let _ = write!(sql, " AND ({})", clause.join(" OR "));
    }
    let _ = write!(sql, " ORDER BY normalized_name LIMIT ?{}", tokens.len() + 1);

    let mut params: Vec<rusqlite::types::Value> = tokens
        .iter()
        .map(|t| rusqlite::types::Value::Text(format!("%{t}%")))
        .collect();
    params.push(rusqlite::types::Value::Integer(limit as i64));
    (sql, params)
}

/// 「按名称片段检索」的 WHERE 子句（含前导空格）与参数。弹药表列名一致，`count_ammo` 也用它。
///
/// 与 `like_query` 分开只为一点：物品要按**相关性**排序，而 `like_query` 把
/// `ORDER BY` 写死成 slug 字母序。把 WHERE 单独抽出来，排序与计数就能共用同一段条件
/// —— 否则「列表里的条数」与「顶部的命中总数」迟早不一致。
fn item_where(tokens: &[String]) -> (String, Vec<rusqlite::types::Value>) {
    let mut sql = String::from(" WHERE 1 = 1");
    let mut params = Vec::with_capacity(tokens.len());
    for (i, token) in tokens.iter().enumerate() {
        let n = i + 1;
        let _ = write!(sql, " AND (normalized_name LIKE ?{n} OR name_zh LIKE ?{n})");
        params.push(rusqlite::types::Value::Text(format!("%{token}%")));
    }
    (sql, params)
}

const SELECT_AMMO: &str = "SELECT id, normalized_name, name_zh, caliber, damage, \
     penetration_power, armor_damage, fragmentation_chance, initial_speed, projectile_count, \
     tracer, base_price FROM ammo";
/// 从一行读出一发弹药。列顺序必须与 `SELECT_AMMO` 一致。
fn read_ammo(row: &rusqlite::Row<'_>) -> rusqlite::Result<Ammo> {
    Ok(Ammo {
        id: row.get(0)?,
        normalized_name: row.get(1)?,
        name_zh: row.get(2)?,
        caliber: row.get(3)?,
        damage: row.get(4)?,
        penetration_power: row.get(5)?,
        armor_damage: row.get(6)?,
        fragmentation_chance: row.get(7)?,
        initial_speed: row.get(8)?,
        projectile_count: row.get(9)?,
        tracer: row.get(10)?,
        base_price: row.get(11)?,
    })
}


const SELECT_TASKS: &str = "SELECT id, normalized_name, name_zh, name_en, trader, trader_name_zh, \
     trader_image, task_image, map, map_name_zh, min_level, is_kappa, is_lightkeeper, experience, \
     wiki_link, faction, restartable, updated_at FROM tarkov_task";

const SELECT_ITEMS: &str = "SELECT id, normalized_name, name_zh, base_price, \
     last_low_price, avg24h_price, low24h_price, high24h_price, change_48h, \
     change_48h_percent, offer_count, sell_trader_name, sell_trader_price, min_level_flea, \
     grid_w, grid_h, weight, icon_url, image_url, wiki_link, dev_link, last_scan FROM tarkov_item";

/// 从一行读出物品。三个查询共用同一段列映射，列顺序必须与 `SELECT_ITEMS` 一致。
fn read_item(row: &rusqlite::Row<'_>) -> rusqlite::Result<TarkovItem> {
    Ok(TarkovItem {
        id: row.get(0)?,
        normalized_name: row.get(1)?,
        name_zh: row.get(2)?,
        base_price: row.get(3)?,
        last_low_price: row.get(4)?,
        avg24h_price: row.get(5)?,
        low24h_price: row.get(6)?,
        high24h_price: row.get(7)?,
        change_48h: row.get(8)?,
        change_48h_percent: row.get(9)?,
        offer_count: row.get(10)?,
        sell_trader_name: row.get(11)?,
        sell_trader_price: row.get(12)?,
        min_level_flea: row.get(13)?,
        grid_w: row.get(14)?,
        grid_h: row.get(15)?,
        weight: row.get(16)?,
        icon_url: row.get(17)?,
        image_url: row.get(18)?,
        wiki_link: row.get(19)?,
        dev_link: row.get(20)?,
        last_scan: row.get(21)?,
    })
}

/// 资源库句柄。
#[derive(Clone)]
pub struct ResourceStore {
    conn: Arc<Mutex<Connection>>,
}

impl ResourceStore {
    /// 用一条已建好表的连接构造。
    pub fn new(conn: Connection) -> Self {
        Self { conn: Arc::new(Mutex::new(conn)) }
    }

    /// 在阻塞线程池上跑一次数据库操作。
    ///
    /// 资源操作全部由管理命令触发，频率是人手级别，所以不做连接池，
    /// 一条连接加锁就够。消息热路径走的是 `MessageStore` 的批量写线程，
    /// 与这里互不影响。
    async fn with<T, F>(&self, op: F) -> Result<T>
    where
        F: FnOnce(&Connection) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let guard = conn.lock().map_err(|_| anyhow!("资源库连接已中毒"))?;
            op(&guard)
        })
        .await
        .context("资源库操作任务 panic")?
    }

    /// 读出全部关键词，供启动时建内存索引。
    pub async fn keywords(&self) -> Result<Vec<KeywordEntry>> {
        self.with(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT keyword, scope, owner_id, resource_id FROM resource_keywords",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })?;
            let mut out = Vec::new();
            for row in rows {
                let (keyword, scope, owner_id, resource_id) = row?;
                // 作用域受 CHECK 约束，正常到不了这里；真到了就跳过并告警，
                // 不要让一行坏数据把整个索引拖垮。
                let Some(scope) = ResourceScope::parse(&scope) else {
                    tracing::warn!(scope, keyword, "资源作用域无法识别，已跳过该关键词");
                    continue;
                };
                out.push(KeywordEntry { keyword, scope, owner_id, resource_id });
            }
            Ok(out)
        })
        .await
    }

    /// 按 id 取资源。
    pub async fn get(&self, id: i64) -> Result<Option<Resource>> {
        self.with(move |conn| load(conn, id)).await
    }

    /// 列出某作用域下的全部资源（按名称排序）。
    pub async fn list(&self, scope: ResourceScope, owner_id: &str) -> Result<Vec<Resource>> {
        let owner = owner_id.to_string();
        self.with(move |conn| {
            let sql = format!(
                "SELECT {RESOURCE_COLUMNS} FROM resources \
                 WHERE scope = ?1 AND owner_id = ?2 ORDER BY name"
            );
            let mut stmt = conn.prepare_cached(&sql)?;
            let rows = stmt.query_map(rusqlite::params![scope.as_str(), owner], read_row)?;
            let mut out = Vec::new();
            for row in rows {
                // 双层 Result：外层是 rusqlite，内层是作用域解析。
                out.push(row??);
            }
            Ok(out)
        })
        .await
    }

    /// 新增或覆盖一条资源，并把 `name` 登记为主关键词。
    ///
    /// 两步在**同一个事务**里 —— 否则中途失败会留下一个没有任何触发词的孤儿资源。
    pub async fn upsert(&self, spec: ResourceSpec) -> Result<i64> {
        self.with(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let now = now_unix();
            tx.execute(
                "INSERT INTO resources(scope, owner_id, name, path, file_name, file_type, description, created_at, updated_at) \
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8) \
                 ON CONFLICT(scope, owner_id, name) DO UPDATE SET \
                   path = excluded.path, \
                   file_name = excluded.file_name, \
                   file_type = excluded.file_type, \
                   description = excluded.description, \
                   updated_at = excluded.updated_at",
                rusqlite::params![
                    spec.scope.as_str(),
                    spec.owner_id,
                    spec.name,
                    spec.path.to_string_lossy(),
                    spec.file_name,
                    spec.file_type,
                    spec.description,
                    now,
                ],
            )?;

            let id: i64 = tx.query_row(
                "SELECT id FROM resources WHERE scope = ?1 AND owner_id = ?2 AND name = ?3",
                rusqlite::params![spec.scope.as_str(), spec.owner_id, spec.name],
                |r| r.get(0),
            )?;

            // 主名也登记成关键词，让「同一作用域内关键词唯一」这条约束覆盖它。
            tx.execute(
                "INSERT INTO resource_keywords(keyword, scope, owner_id, resource_id) \
                 VALUES(?1, ?2, ?3, ?4) \
                 ON CONFLICT(keyword, scope, owner_id) DO UPDATE SET resource_id = excluded.resource_id",
                rusqlite::params![spec.name, spec.scope.as_str(), spec.owner_id, id],
            )?;
            tx.commit()?;
            Ok(id)
        })
        .await
    }

    /// 给已有资源加一个触发词。
    ///
    /// 关键词在该作用域内已被占用时返回错误 —— 这正是我们要的：
    /// 与其让两个资源抢一个词、行为取决于查询顺序，不如直接拒绝。
    pub async fn add_keyword(
        &self,
        keyword: &str,
        scope: ResourceScope,
        owner_id: &str,
        resource_id: i64,
    ) -> Result<()> {
        let (keyword, owner) = (keyword.to_string(), owner_id.to_string());
        self.with(move |conn| {
            conn.execute(
                "INSERT INTO resource_keywords(keyword, scope, owner_id, resource_id) VALUES(?1, ?2, ?3, ?4)",
                rusqlite::params![keyword, scope.as_str(), owner, resource_id],
            )
            .with_context(|| format!("关键词 {keyword:?} 已被占用"))?;
            Ok(())
        })
        .await
    }

    /// 删除一个关键词，返回是否真的删掉了。
    pub async fn remove_keyword(
        &self,
        keyword: &str,
        scope: ResourceScope,
        owner_id: &str,
    ) -> Result<bool> {
        let (keyword, owner) = (keyword.to_string(), owner_id.to_string());
        self.with(move |conn| {
            let n = conn.execute(
                "DELETE FROM resource_keywords WHERE keyword = ?1 AND scope = ?2 AND owner_id = ?3",
                rusqlite::params![keyword, scope.as_str(), owner],
            )?;
            Ok(n > 0)
        })
        .await
    }

    /// 删除资源及其全部关键词（关键词靠外键级联）。
    pub async fn delete(
        &self,
        scope: ResourceScope,
        owner_id: &str,
        name: &str,
    ) -> Result<bool> {
        let (owner, name) = (owner_id.to_string(), name.to_string());
        self.with(move |conn| {
            let n = conn.execute(
                "DELETE FROM resources WHERE scope = ?1 AND owner_id = ?2 AND name = ?3",
                rusqlite::params![scope.as_str(), owner, name],
            )?;
            Ok(n > 0)
        })
        .await
    }

    // ---- B 站订阅 ----
    //
    // 放在这个 store 而不是另开一条连接：订阅和 `settings` 一样属于
    // 「业务配置」，同一个 SQLite 文件再开第三条连接没有收益。

    /// 新增或更新一条订阅。返回**是否新增**（已存在时只刷新昵称）。
    ///
    /// 重复点订阅是很自然的操作，不该报错。
    pub async fn bili_subscribe(&self, uid: &str, group_id: &str, name: &str) -> Result<bool> {
        let uid = uid.to_string();
        let group_id = group_id.to_string();
        let name = name.to_string();
        self.with(move |conn| {
            let existed = conn
                .query_row(
                    "SELECT 1 FROM bili_subscriptions WHERE uid = ?1 AND group_id = ?2",
                    rusqlite::params![uid, group_id],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            conn.execute(
                "INSERT INTO bili_subscriptions(uid, group_id, name, created_at) \
                 VALUES(?1, ?2, ?3, ?4) \
                 ON CONFLICT(uid, group_id) DO UPDATE SET name = excluded.name",
                rusqlite::params![uid, group_id, name, now_unix()],
            )?;
            Ok(!existed)
        })
        .await
    }

    /// 删除一条订阅。返回**是否确实删掉了**（用来区分「退订成功」与「本来就没订」）。
    pub async fn bili_unsubscribe(&self, uid: &str, group_id: &str) -> Result<bool> {
        let uid = uid.to_string();
        let group_id = group_id.to_string();
        self.with(move |conn| {
            let removed = conn.execute(
                "DELETE FROM bili_subscriptions WHERE uid = ?1 AND group_id = ?2",
                rusqlite::params![uid, group_id],
            )?;
            Ok(removed > 0)
        })
        .await
    }

    /// 某个群的订阅列表，按订阅时间排序。
    pub async fn bili_subscriptions(&self, group_id: &str) -> Result<Vec<BiliSubscription>> {
        let group_id = group_id.to_string();
        self.with(move |conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT uid, name, created_at FROM bili_subscriptions \
                 WHERE group_id = ?1 ORDER BY created_at, uid",
            )?;
            let rows = stmt.query_map(rusqlite::params![group_id], |r| {
                Ok(BiliSubscription { uid: r.get(0)?, name: r.get(1)?, created_at: r.get(2)? })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
        .await
    }

    /// 全部订阅（供将来的推送任务遍历）。
    pub async fn all_bili_subscriptions(&self) -> Result<Vec<(String, BiliSubscription)>> {
        self.with(move |conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT group_id, uid, name, created_at FROM bili_subscriptions \
                 ORDER BY group_id, created_at, uid",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    BiliSubscription { uid: r.get(1)?, name: r.get(2)?, created_at: r.get(3)? },
                ))
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
        .await
    }

    /// 整组发布塔科夫数据和成功时间。下载和解析全部完成后才进入这个事务，
    /// 任一表（包括任务子表与时间戳）失败时，所有读者继续看到上一次完整快照。
    pub async fn publish_tarkov(
        &self,
        ammo: Vec<Ammo>,
        items: Vec<TarkovItem>,
        tasks: Vec<TarkovTaskDetail>,
    ) -> Result<TarkovCounts> {
        anyhow::ensure!(!items.is_empty(), "物品数据解析出 0 件，上游格式可能变了");
        anyhow::ensure!(!ammo.is_empty(), "弹药数据解析出 0 条，上游格式可能变了");
        anyhow::ensure!(!tasks.is_empty(), "任务数据解析出 0 条，上游格式可能变了");
        self.with(move |conn| {
            let started = std::time::Instant::now();
            let tx = conn.unchecked_transaction()?;
            Self::write_ammo(&tx, &ammo)?;
            Self::write_items(&tx, &items)?;
            Self::write_tasks(&tx, &tasks)?;
            let counts = snapshot_counts(&tx)?;
            Self::write_setting(&tx, REFRESH_SETTING_KEY, &now_unix().to_string())?;
            tx.commit()?;
            tracing::debug!(elapsed = ?started.elapsed(), "塔科夫整组事务已提交");
            Ok(counts)
        }).await
    }

    /// 用同一条查询统计当前快照，避免读取过程中被新版本替换。
    pub async fn tarkov_counts(&self) -> Result<TarkovCounts> {
        self.with(snapshot_counts).await
    }

    // ---- 塔科夫物品与跳蚤价格 ----

    /// 整表替换物品数据。返回写入行数。理由同 `replace_ammo`。
    pub async fn replace_items(&self, items: Vec<TarkovItem>) -> Result<usize> {
        self.with(move |conn| {
            let tx = conn.unchecked_transaction()?;
            Self::write_items(&tx, &items)?;
            tx.commit()?;
            Ok(items.len())
        })
        .await
    }

    fn write_items(tx: &Transaction<'_>, items: &[TarkovItem]) -> Result<()> {
        tx.execute("DELETE FROM tarkov_item", [])?;
        let mut stmt = tx.prepare_cached(
            "INSERT OR REPLACE INTO tarkov_item(id, normalized_name, name_zh, base_price, \
             last_low_price, avg24h_price, low24h_price, high24h_price, change_48h, \
             change_48h_percent, offer_count, sell_trader_name, sell_trader_price, \
             min_level_flea, grid_w, grid_h, weight, icon_url, image_url, wiki_link, \
             dev_link, last_scan) \
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, \
                    ?16, ?17, ?18, ?19, ?20, ?21, ?22)",
        )?;
        for it in items {
            stmt.execute(rusqlite::params![
                it.id, it.normalized_name, it.name_zh, it.base_price, it.last_low_price,
                it.avg24h_price, it.low24h_price, it.high24h_price, it.change_48h,
                it.change_48h_percent, it.offer_count, it.sell_trader_name, it.sell_trader_price,
                it.min_level_flea, it.grid_w, it.grid_h, it.weight, it.icon_url, it.image_url,
                it.wiki_link, it.dev_link, it.last_scan,
            ])?;
        }
        Ok(())
    }

    /// 按关键词检索物品，**按相关性排序**。
    ///
    /// `tokens` 的语义同 `search_ammo`：全部命中（token 间 AND）、列间 OR。
    /// `hint` 是用户输入的原样片段（已归一化），**只用于排序**：
    /// 完全匹配 > 前缀 > 中文名包含 > 其它，同档再按 slug（保证输出稳定）。
    ///
    /// 为什么不能只按 slug 排：`跳蚤 弹匣` 这类高频词会命中几十件，
    /// 字母序会把用户真正想要的那件挤到十条之外，而列表只显示十条。
    pub async fn search_items(
        &self,
        tokens: Vec<String>,
        hint: String,
        limit: usize,
    ) -> Result<Vec<TarkovItem>> {
        self.with(move |conn| {
            let (mut sql, mut params) = item_where(&tokens);
            let n = tokens.len();
            let _ = write!(
                sql,
                " ORDER BY CASE \
                   WHEN name_zh LIKE ?{exact} OR normalized_name LIKE ?{exact} THEN 0 \
                   WHEN name_zh LIKE ?{prefix} OR normalized_name LIKE ?{prefix} THEN 1 \
                   WHEN name_zh LIKE ?{contains} THEN 2 \
                   ELSE 3 END, normalized_name LIMIT ?{limit}",
                exact = n + 1,
                prefix = n + 2,
                contains = n + 3,
                limit = n + 4,
            );
            params.push(rusqlite::types::Value::Text(hint.clone()));
            params.push(rusqlite::types::Value::Text(format!("{hint}%")));
            params.push(rusqlite::types::Value::Text(format!("%{hint}%")));
            params.push(rusqlite::types::Value::Integer(
                i64::try_from(limit).unwrap_or(i64::MAX),
            ));
            let sql = format!("{SELECT_ITEMS}{sql}");
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(params), read_item)?;
            // 必须先 collect 成 `rusqlite::Result` 再 `?`（理由见 `search_ammo`）。
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
        })
        .await
    }

    /// 命中的总条数 —— 列表顶部「匹配 N 件，显示前 M」用它。
    ///
    /// 与 [`Self::search_items`] 共用 `item_where`，所以两者条件永远一致。
    pub async fn count_items(&self, tokens: Vec<String>) -> Result<i64> {
        self.with(move |conn| {
            let (sql, params) = item_where(&tokens);
            let sql = format!("SELECT COUNT(*) FROM tarkov_item{sql}");
            Ok(conn.query_row(&sql, rusqlite::params_from_iter(params), |r| r.get(0))?)
        })
        .await
    }

    /// 按游戏内 id 精确取一件物品。
    pub async fn get_item(&self, id: &str) -> Result<Option<TarkovItem>> {
        let id = id.to_string();
        self.with(move |conn| Self::load_item(conn, &id)).await
    }

    fn load_item(conn: &Connection, id: &str) -> Result<Option<TarkovItem>> {
        Ok(conn.query_row(&format!("{SELECT_ITEMS} WHERE id = ?1"), [id], read_item).optional()?)
    }

    /// 物品表当前行数。为 0 表示还没导入过。
    pub async fn item_count(&self) -> Result<i64> {
        self.with(|conn| {
            let n: i64 = conn.query_row("SELECT COUNT(*) FROM tarkov_item", [], |r| r.get(0))?;
            Ok(n)
        })
        .await
    }

    // ---- 塔科夫任务 ----

    /// 从数据库行读一个任务。列顺序必须与 `SELECT_TASKS` 一致。
    fn read_task(r: &rusqlite::Row<'_>) -> rusqlite::Result<TarkovTask> {
        Ok(TarkovTask {
            id: r.get(0)?,
            normalized_name: r.get(1)?,
            name_zh: r.get(2)?,
            name_en: r.get(3)?,
            trader: r.get(4)?,
            trader_name_zh: r.get(5)?,
            trader_image: r.get(6)?,
            task_image: r.get(7)?,
            map: r.get(8)?,
            map_name_zh: r.get(9)?,
            min_level: r.get(10)?,
            is_kappa: r.get(11)?,
            is_lightkeeper: r.get(12)?,
            experience: r.get(13)?,
            wiki_link: r.get(14)?,
            faction: r.get(15)?,
            restartable: r.get(16)?,
            updated_at: r.get(17)?,
        })
    }

    /// 在同一个事务内整表替换任务及其七张子表，返回任务条数。
    pub async fn replace_tasks(&self, items: Vec<TarkovTaskDetail>) -> Result<usize> {
        self.with(move |conn| {
            let tx = conn.unchecked_transaction()?;
            Self::write_tasks(&tx, &items)?;
            tx.commit()?;
            Ok(items.len())
        })
        .await
    }

    fn write_tasks(tx: &Transaction<'_>, items: &[TarkovTaskDetail]) -> Result<()> {
        // 先删子表再删主表，为将来的外键约束保留顺序。
        for table in [
            "tarkov_task_objective",
            "tarkov_task_reward",
            "tarkov_task_prereq",
            "tarkov_task_successor",
            "tarkov_task_key",
            "tarkov_task_requirement",
            "tarkov_task_fail",
            "tarkov_task",
        ] {
            tx.execute(&format!("DELETE FROM {table}"), [])?;
        }
        let mut task_stmt = tx.prepare_cached(
            "INSERT OR REPLACE INTO tarkov_task(id, normalized_name, name_zh, name_en, \
             trader, trader_name_zh, trader_image, task_image, map, map_name_zh, \
             min_level, is_kappa, is_lightkeeper, experience, wiki_link, faction, \
             restartable, updated_at) \
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, \
                     ?16, ?17, ?18)",
        )?;
        let mut obj_stmt = tx.prepare_cached(
            "INSERT OR REPLACE INTO tarkov_task_objective(task_id, ordinal, \
             objective_type, description_key, display_text, marks) \
             VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
        )?;
        let mut key_stmt = tx.prepare_cached(
            "INSERT OR REPLACE INTO tarkov_task_key(task_id, ordinal, map_name, keys) \
             VALUES(?1, ?2, ?3, ?4)",
        )?;
        let mut req_stmt = tx.prepare_cached(
            "INSERT OR REPLACE INTO tarkov_task_requirement(task_id, ordinal, text) \
             VALUES(?1, ?2, ?3)",
        )?;
        let mut fail_stmt = tx.prepare_cached(
            "INSERT OR REPLACE INTO tarkov_task_fail(task_id, ordinal, task_name, status) \
             VALUES(?1, ?2, ?3, ?4)",
        )?;
        let mut reward_stmt = tx.prepare_cached(
            "INSERT OR REPLACE INTO tarkov_task_reward(task_id, ordinal, kind, ref_id, \
             name_zh, amount, extra) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?;
        let mut prereq_stmt = tx.prepare_cached(
            "INSERT OR REPLACE INTO tarkov_task_prereq(task_id, ordinal, prereq_id, status) \
             VALUES(?1, ?2, ?3, ?4)",
        )?;
        let mut succ_stmt = tx.prepare_cached(
            "INSERT OR REPLACE INTO tarkov_task_successor(task_id, ordinal, successor_id, \
             status) VALUES(?1, ?2, ?3, ?4)",
        )?;

        for detail in items {
            let t = &detail.task;
            task_stmt.execute(rusqlite::params![
                t.id, t.normalized_name, t.name_zh, t.name_en, t.trader, t.trader_name_zh,
                t.trader_image, t.task_image, t.map, t.map_name_zh, t.min_level, t.is_kappa,
                t.is_lightkeeper, t.experience, t.wiki_link, t.faction, t.restartable, t.updated_at,
            ])?;
            for (i, o) in detail.objectives.iter().enumerate() {
                obj_stmt.execute(rusqlite::params![
                    t.id, i as i64, o.objective_type, o.description_key, o.display_text, o.marks,
                ])?;
            }
            for (i, r) in detail.rewards.iter().enumerate() {
                reward_stmt.execute(rusqlite::params![
                    t.id, i as i64, r.kind, r.ref_id, r.name_zh, r.amount, r.extra,
                ])?;
            }
            for (i, p) in detail.prereqs.iter().enumerate() {
                prereq_stmt.execute(rusqlite::params![t.id, i as i64, p.prereq_id, p.status])?;
            }
            for (i, s) in detail.successors.iter().enumerate() {
                succ_stmt.execute(rusqlite::params![t.id, i as i64, s.successor_id, s.status])?;
            }
            for (i, k) in detail.keys.iter().enumerate() {
                key_stmt.execute(rusqlite::params![t.id, i as i64, k.map_name, k.keys])?;
            }
            for (i, text) in detail.requirements.iter().enumerate() {
                req_stmt.execute(rusqlite::params![t.id, i as i64, text])?;
            }
            for (i, f) in detail.fails.iter().enumerate() {
                fail_stmt.execute(rusqlite::params![t.id, i as i64, f.task_name, f.status])?;
            }
        }
        Ok(())
    }

    /// 按关键词检索任务。`tokens` 的语义同 `search_ammo`。
    ///
    /// 同时匹配 slug 与中文名 —— 上游有语言包时用户打中文，没有时打 slug。
    pub async fn search_tasks(
        &self,
        tokens: Vec<String>,
        limit: usize,
    ) -> Result<Vec<TarkovTask>> {
        self.with(move |conn| {
            let (sql, params) =
                like_query(SELECT_TASKS, &["normalized_name", "name_zh"], &tokens, limit);
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(params), Self::read_task)?;
            // 必须先 collect 成 `rusqlite::Result` 再 `?`：
            // `FromIterator<Result<T, E>>` 要求 E 与目标**完全一致**，
            // 不会替我们把 rusqlite::Error 转成 anyhow::Error。
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
        })
        .await
    }

    /// 取一个任务的完整内容（任务 + 目标 + 奖励 + 前置/后续 + 钥匙/门槛/失败条件）。
    ///
    /// 找不到返回 `None` 而不是空壳 —— 「这个 id 不存在」与
    /// 「这个任务没有目标」是两回事。
    pub async fn task_detail(&self, id: String) -> Result<Option<TarkovTaskDetail>> {
        self.with(move |conn| {
            // 即便另一个连接正发布新版本，主表和所有子表也要读到同一份快照。
            let conn = conn.unchecked_transaction()?;
            let sql = format!("{SELECT_TASKS} WHERE id = ?1");
            let task = conn
                .query_row(&sql, [&id], Self::read_task)
                .optional()?;
            let Some(task) = task else {
                return Ok(None);
            };

            let mut obj_stmt = conn.prepare_cached(
                "SELECT objective_type, description_key, display_text, marks \
                 FROM tarkov_task_objective WHERE task_id = ?1 ORDER BY ordinal",
            )?;
            let objectives = obj_stmt
                .query_map([&id], |r| {
                    Ok(TarkovObjective {
                        objective_type: r.get(0)?,
                        description_key: r.get(1)?,
                        display_text: r.get(2)?,
                        marks: r.get(3)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;

            let mut reward_stmt = conn.prepare_cached(
                "SELECT kind, ref_id, name_zh, amount, extra FROM tarkov_task_reward \
                 WHERE task_id = ?1 ORDER BY ordinal",
            )?;
            let rewards = reward_stmt
                .query_map([&id], |r| {
                    Ok(TarkovReward {
                        kind: r.get(0)?,
                        ref_id: r.get(1)?,
                        name_zh: r.get(2)?,
                        amount: r.get(3)?,
                        extra: r.get(4)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;

            let mut prereq_stmt = conn.prepare_cached(
                "SELECT prereq_id, status FROM tarkov_task_prereq \
                 WHERE task_id = ?1 ORDER BY ordinal",
            )?;
            let prereqs = prereq_stmt
                .query_map([&id], |r| {
                    Ok(TarkovPrereq {
                        prereq_id: r.get(0)?,
                        status: r.get(1)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;

            let mut succ_stmt = conn.prepare_cached(
                "SELECT successor_id, status FROM tarkov_task_successor \
                 WHERE task_id = ?1 ORDER BY ordinal",
            )?;
            let successors = succ_stmt
                .query_map([&id], |r| {
                    Ok(TarkovSuccessor {
                        successor_id: r.get(0)?,
                        status: r.get(1)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;

            let mut key_stmt = conn.prepare_cached(
                "SELECT map_name, keys FROM tarkov_task_key \
                 WHERE task_id = ?1 ORDER BY ordinal",
            )?;
            let keys = key_stmt
                .query_map([&id], |r| {
                    Ok(TarkovTaskKey {
                        map_name: r.get(0)?,
                        keys: r.get(1)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;

            let mut req_stmt = conn.prepare_cached(
                "SELECT text FROM tarkov_task_requirement \
                 WHERE task_id = ?1 ORDER BY ordinal",
            )?;
            let requirements = req_stmt
                .query_map([&id], |r| r.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;

            let mut fail_stmt = conn.prepare_cached(
                "SELECT task_name, status FROM tarkov_task_fail \
                 WHERE task_id = ?1 ORDER BY ordinal",
            )?;
            let fails = fail_stmt
                .query_map([&id], |r| {
                    Ok(TarkovTaskFail {
                        task_name: r.get(0)?,
                        status: r.get(1)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;

            Ok(Some(TarkovTaskDetail {
                task,
                objectives,
                rewards,
                prereqs,
                successors,
                keys,
                requirements,
                fails,
            }))
        })
        .await
    }

    /// 按 id 批量取显示名（中文名优先，退回 slug）。
    ///
    /// 用来把前置任务 id 变成人看得懂的名字。查不到的 id 不出现在结果里，
    /// 调用方退回显示 id —— 至少能对上号。
    pub async fn task_names(&self, ids: Vec<String>) -> Result<std::collections::HashMap<String, String>> {
        if ids.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        self.with(move |conn| {
            // 占位符要按个数拼：SQLite 不接受把数组当参数传。
            let placeholders = (1..=ids.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT id, COALESCE(name_zh, normalized_name) FROM tarkov_task \
                 WHERE id IN ({placeholders})"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(ids.iter()), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            rows.collect::<rusqlite::Result<std::collections::HashMap<_, _>>>()
                .map_err(Into::into)
        })
        .await
    }

    /// 按中文名或 slug **精确**取任务 id。
    ///
    /// 卡片上的按钮发出去的是 `任务 <完整中文名>`，点进来时查询是完整名字 ——
    /// 走 LIKE 会退化成模糊匹配（`惩罚者 - 1` 也能命中 `惩罚者 - 10`），
    /// 所以先精确匹配一次，匹配不到再退回关键词检索。
    pub async fn task_id_by_name(&self, name: String) -> Result<Option<String>> {
        self.with(move |conn| {
            conn.query_row(
                "SELECT id FROM tarkov_task WHERE name_zh = ?1 OR normalized_name = ?1 LIMIT 1",
                [&name],
                |r| r.get(0),
            )
            .optional()
            .map_err(Into::into)
        })
        .await
    }

    /// 任务表当前行数。为 0 表示还没导入过。
    pub async fn task_count(&self) -> Result<i64> {
        self.with(|conn| {
            let n: i64 = conn.query_row("SELECT COUNT(*) FROM tarkov_task", [], |r| r.get(0))?;
            Ok(n)
        })
        .await
    }
    // ---- 塔科夫弹药 ----

    /// 整表替换弹药数据。返回写入行数。
    ///
    /// 用「先清空再写入」而不是增量合并：上游是一份完整快照，
    /// 增量合并会留下一批上游已经删掉的条目。整表替换在**同一个事务**里，
    /// 中途失败不会留下空表。
    pub async fn replace_ammo(&self, items: Vec<Ammo>) -> Result<usize> {
        self.with(move |conn| {
            let tx = conn.unchecked_transaction()?;
            Self::write_ammo(&tx, &items)?;
            tx.commit()?;
            Ok(items.len())
        })
        .await
    }

    fn write_ammo(tx: &Transaction<'_>, items: &[Ammo]) -> Result<()> {
        tx.execute("DELETE FROM ammo", [])?;
        let mut stmt = tx.prepare_cached(
            "INSERT OR REPLACE INTO ammo(id, normalized_name, name_zh, caliber, damage, \
             penetration_power, armor_damage, fragmentation_chance, initial_speed, \
             projectile_count, tracer, base_price) \
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        )?;
        for a in items {
            stmt.execute(rusqlite::params![
                a.id, a.normalized_name, a.name_zh, a.caliber, a.damage, a.penetration_power,
                a.armor_damage, a.fragmentation_chance, a.initial_speed, a.projectile_count,
                a.tracer, a.base_price,
            ])?;
        }
        Ok(())
    }

    /// 按关键词检索弹药。
    ///
    /// `tokens` 是**已经归一化**的片段（小写、去点、去空格），
    /// 要求全部命中 `normalized_name` —— 于是 `5.45 bp` 会变成
    /// `["545", "bp"]`，而 `545x39mm-bp` 两个都含。
    pub async fn search_ammo(&self, tokens: Vec<String>, limit: usize) -> Result<Vec<Ammo>> {
        self.with(move |conn| {
            let (sql, params) =
                like_query(SELECT_AMMO, &["normalized_name", "name_zh"], &tokens, limit);
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(params), read_ammo)?;
            // 必须先 collect 成 `rusqlite::Result` 再 `?`：
            // `FromIterator<Result<T, E>>` 要求 E 与目标**完全一致**，
            // 不会替我们把 rusqlite::Error 转成 anyhow::Error。
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
        })
        .await
    }

    /// 按游戏内 id 精确取一发弹药。
    pub async fn get_ammo(&self, id: &str) -> Result<Option<Ammo>> {
        let id = id.to_string();
        self.with(move |conn| Self::load_ammo(conn, &id)).await
    }

    fn load_ammo(conn: &Connection, id: &str) -> Result<Option<Ammo>> {
        Ok(conn.query_row(&format!("{SELECT_AMMO} WHERE id = ?1"), [id], read_ammo).optional()?)
    }

    /// 在同一个读事务里取弹道和物品信息。物品缺失时仍可展示弹道。
    pub async fn ammo_detail(&self, id: &str) -> Result<Option<(Ammo, Option<TarkovItem>)>> {
        let id = id.to_string();
        self.with(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let Some(ammo) = Self::load_ammo(&tx, &id)? else { return Ok(None) };
            let item = Self::load_item(&tx, &id)?;
            Ok(Some((ammo, item)))
        }).await
    }

    /// 命中的总条数 —— 列表顶部「匹配 N 发，显示前 M」用它。
    ///
    /// 与 [`Self::search_ammo`] 共用 `item_where`（两张表列名一致），
    /// 所以「列表里的条数」与「顶部的命中总数」永远一致。
    pub async fn count_ammo(&self, tokens: Vec<String>) -> Result<i64> {
        self.with(move |conn| {
            let (sql, params) = item_where(&tokens);
            let sql = format!("SELECT COUNT(*) FROM ammo{sql}");
            Ok(conn.query_row(&sql, rusqlite::params_from_iter(params), |r| r.get(0))?)
        })
        .await
    }

    /// 弹药表当前行数。为 0 表示还没导入过。
    pub async fn ammo_count(&self) -> Result<i64> {
        self.with(|conn| {
            let n: i64 = conn.query_row("SELECT COUNT(*) FROM ammo", [], |r| r.get(0))?;
            Ok(n)
        })
        .await
    }

    // ---- 图语 ----

    /// 记下待用的图语。同一个人重复设置时覆盖上一条。
    pub async fn set_caption(&self, target_id: &str, sender_id: &str, text: &str) -> Result<()> {
        let target_id = target_id.to_string();
        let sender_id = sender_id.to_string();
        let text = text.to_string();
        self.with(move |conn| {
            conn.execute(
                "INSERT INTO pending_captions(target_id, sender_id, text, created_at) \
                 VALUES(?1, ?2, ?3, ?4) \
                 ON CONFLICT(target_id, sender_id) DO UPDATE SET \
                   text = excluded.text, created_at = excluded.created_at",
                rusqlite::params![target_id, sender_id, text, now_unix()],
            )?;
            Ok(())
        })
        .await
    }

    /// 取出并**删除**待用图语。
    ///
    /// 无论是否过期都会删掉：这是一次性状态，留着只会让下一张图莫名其妙被配字。
    /// 返回 `None` 表示没有，或已经超过 `ttl_secs`。
    pub async fn take_caption(
        &self,
        target_id: &str,
        sender_id: &str,
        ttl_secs: i64,
    ) -> Result<Option<String>> {
        let target_id = target_id.to_string();
        let sender_id = sender_id.to_string();
        self.with(move |conn| {
            let row: Option<(String, i64)> = conn
                .query_row(
                    "SELECT text, created_at FROM pending_captions \
                     WHERE target_id = ?1 AND sender_id = ?2",
                    rusqlite::params![target_id, sender_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            conn.execute(
                "DELETE FROM pending_captions WHERE target_id = ?1 AND sender_id = ?2",
                rusqlite::params![target_id, sender_id],
            )?;
            Ok(row.filter(|(_, at)| now_unix() - at < ttl_secs).map(|(text, _)| text))
        })
        .await
    }

    /// 清掉过期条目，供将来的清理任务使用。
    pub async fn purge_captions(&self, ttl_secs: i64) -> Result<usize> {
        self.with(move |conn| {
            let cutoff = now_unix() - ttl_secs;
            let removed = conn.execute(
                "DELETE FROM pending_captions WHERE created_at < ?1",
                rusqlite::params![cutoff],
            )?;
            Ok(removed)
        })
        .await
    }

    /// 系统控制者名单。
    ///
    /// 值坏了不该让机器人起不来：**退回空列表并告警**（恢复通道是
    /// `QQBOT_SYSTEM_CONTROLLERS` 环境变量）。容错只有这一处，
    /// 调用方拿到的永远是一份能用的列表。
    pub async fn system_controllers(&self) -> Result<Vec<String>> {
        let Some(raw) = self.get_setting(SYSTEM_CONTROLLERS_KEY).await? else {
            return Ok(Vec::new());
        };
        match serde_json::from_str::<Vec<String>>(&raw) {
            Ok(list) => Ok(list),
            Err(err) => {
                tracing::warn!(error = %err, "系统控制者列表解析失败，按空列表处理");
                Ok(Vec::new())
            }
        }
    }

    /// 覆盖系统控制者名单。
    pub async fn set_system_controllers(&self, list: &[String]) -> Result<()> {
        let raw = serde_json::to_string(list).context("序列化系统控制者失败")?;
        self.set_setting(SYSTEM_CONTROLLERS_KEY, &raw).await
    }

    /// `openid` 是否在名单里。
    pub async fn is_system_controller(&self, openid: &str) -> Result<bool> {
        Ok(self.system_controllers().await?.iter().any(|c| c == openid))
    }

    /// 读一条系统设置。
    pub async fn get_setting(&self, key: &str) -> Result<Option<String>> {
        let key = key.to_string();
        self.with(move |conn| {
            conn.query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| r.get(0))
                .optional()
                .context("读取系统设置失败")
        })
        .await
    }

    /// 写一条系统设置。
    pub async fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        let (key, value) = (key.to_string(), value.to_string());
        self.with(move |conn| Self::write_setting(conn, &key, &value)).await
    }

    fn write_setting(conn: &Connection, key: &str, value: &str) -> Result<()> {
        conn.execute(
            "INSERT INTO settings(key, value, updated_at) VALUES(?1, ?2, ?3) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            rusqlite::params![key, value, now_unix()],
        )?;
        Ok(())
    }
}

fn load(conn: &Connection, id: i64) -> Result<Option<Resource>> {
    let sql = format!("SELECT {RESOURCE_COLUMNS} FROM resources WHERE id = ?1");
    let row = conn
        .query_row(&sql, [id], read_row)
        .optional()
        .context("读取资源失败")?;
    row.transpose()
}

fn read_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Result<Resource>> {
    let scope: String = r.get(1)?;
    let file_type: i64 = r.get(6)?;
    Ok((|| {
        Ok(Resource {
            id: r.get(0)?,
            scope: parse_scope(&scope)?,
            owner_id: r.get(2)?,
            name: r.get(3)?,
            path: PathBuf::from(r.get::<_, String>(4)?),
            file_name: r.get(5)?,
            file_type: u8::try_from(file_type).context("file_type 超出 u8 范围")?,
            description: r.get(7)?,
        })
    })())
}

/// 首次到达 v2 时播种默认系统控制者。
///
/// 用 `DO NOTHING` 而不是 `DO UPDATE`：**只在设置不存在时写入**。
/// 否则控制者把列表清空后，下次启动默认值会复活，
/// 「删掉最后一个控制者」就成了一个无法完成的动作。
pub fn seed_defaults(conn: &Connection) -> Result<()> {
    let value = format!("[\"{DEFAULT_SYSTEM_CONTROLLER}\"]");
    conn.execute(
        "INSERT INTO settings(key, value, updated_at) VALUES(?1, ?2, ?3) ON CONFLICT(key) DO NOTHING",
        rusqlite::params![SYSTEM_CONTROLLERS_KEY, value, now_unix()],
    )
    .context("播种默认系统控制者失败")?;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> ResourceStore {
        let conn = Connection::open_in_memory().unwrap();
        // migrate 只管建表，PRAGMA 在 schema::open 里设；内存库要自己补上，
        // 否则外键级联不生效，删除资源的测试会假绿。
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        crate::schema::migrate(&conn).unwrap();
        ResourceStore::new(conn)
    }

    fn spec(scope: ResourceScope, owner: &str, name: &str, path: &str) -> ResourceSpec {
        ResourceSpec {
            scope,
            owner_id: owner.to_string(),
            name: name.to_string(),
            path: PathBuf::from(path),
            file_name: "a.png".to_string(),
            file_type: 1,
            description: None,
        }
    }

    /// 订阅幂等（重复订阅不算新增，但会刷新昵称），退订如实报告有没有删到行。
    #[tokio::test]
    async fn bili_subscribe_is_idempotent_and_unsubscribe_reports_removal() {
        let s = store();
        assert!(s.bili_subscribe("123", "G1", "旧名字").await.unwrap(), "首次订阅应当是新增");
        assert!(!s.bili_subscribe("123", "G1", "新名字").await.unwrap(), "重复订阅不该算新增");

        let list = s.bili_subscriptions("G1").await.unwrap();
        assert_eq!(list.len(), 1, "重复订阅不该产生第二行: {list:?}");
        assert_eq!(list[0].name, "新名字", "昵称应当被刷新");

        assert!(s.bili_unsubscribe("123", "G1").await.unwrap(), "删掉了一条应当返回 true");
        assert!(!s.bili_unsubscribe("123", "G1").await.unwrap(), "本来就没有应当返回 false");
        assert!(s.bili_subscriptions("G1").await.unwrap().is_empty());
    }

    /// 订阅按群隔离；`all_bili_subscriptions` 每行都带群 id 并按群排序。
    #[tokio::test]
    async fn bili_subscriptions_are_scoped_to_the_group() {
        let s = store();
        s.bili_subscribe("123", "G1", "甲").await.unwrap();
        s.bili_subscribe("123", "G2", "甲").await.unwrap();
        s.bili_subscribe("456", "G1", "乙").await.unwrap();

        // 同一个 UP 可以被多个群订阅；同一个群可以订阅多个 UP。
        assert_eq!(s.bili_subscriptions("G1").await.unwrap().len(), 2);
        assert_eq!(s.bili_subscriptions("G2").await.unwrap().len(), 1);
        assert!(s.bili_subscriptions("G3").await.unwrap().is_empty());

        let all = s.all_bili_subscriptions().await.unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].0, "G1", "应当按群排序，供推送任务按群聚合");
        assert_eq!(all[2].0, "G2");

        // 退订只影响本群。
        s.bili_unsubscribe("123", "G1").await.unwrap();
        assert_eq!(s.bili_subscriptions("G1").await.unwrap().len(), 1);
        assert_eq!(s.bili_subscriptions("G2").await.unwrap().len(), 1, "别的群不该被影响");
    }

    /// 配字只能被本会话的本人取一次：取过即删，跨目标 / 跨发送者都拿不到。
    #[tokio::test]
    async fn caption_roundtrips_is_consumed_once_and_is_scoped() {
        let s = store();
        assert!(s.take_caption("G1", "U1", 300).await.unwrap().is_none(), "没设过就是 None");

        s.set_caption("G1", "U1", "甲的话").await.unwrap();
        assert!(s.take_caption("G2", "U1", 300).await.unwrap().is_none(), "会话之间不能串");
        assert!(s.take_caption("G1", "U2", 300).await.unwrap().is_none(), "不能拿别人的");
        assert_eq!(s.take_caption("G1", "U1", 300).await.unwrap().as_deref(), Some("甲的话"));
        assert!(
            s.take_caption("G1", "U1", 300).await.unwrap().is_none(),
            "取过一次之后就该没了"
        );
    }

    /// 过期的配字既不能返回、也要顺手删掉；purge 只清比 cutoff 更旧的条目。
    #[tokio::test]
    async fn expired_captions_are_dropped_and_purged_on_the_boundary() {
        let s = store();
        s.set_caption("G1", "U1", "过期了").await.unwrap();
        // ttl 为 0：写入时刻已经「过期」。
        assert!(s.take_caption("G1", "U1", 0).await.unwrap().is_none(), "过期的不该返回");
        assert!(
            s.take_caption("G1", "U1", 300).await.unwrap().is_none(),
            "过期的也要删掉，否则下一张图会莫名被配字"
        );

        s.set_caption("G1", "U1", "新的").await.unwrap();
        // cutoff = now - 300，刚写入的条目比它新，不该被清。
        assert_eq!(s.purge_captions(300).await.unwrap(), 0, "没过期的不该被清");
        assert_eq!(
            s.take_caption("G1", "U1", 300).await.unwrap().as_deref(),
            Some("新的"),
            "清理不该动到还能用的条目"
        );

        // 时间戳是秒级，所以要跨过一个整秒才能构造出「更旧」的条目。
        s.set_caption("G1", "U1", "旧的").await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        assert_eq!(s.purge_captions(0).await.unwrap(), 1);
        assert!(s.take_caption("G1", "U1", 300).await.unwrap().is_none());
    }

    fn ammo(id: &str, slug: &str, pen: i64) -> Ammo {
        Ammo {
            id: id.into(),
            normalized_name: slug.into(),
            name_zh: None,
            caliber: "Caliber545x39".into(),
            damage: 50,
            penetration_power: pen,
            armor_damage: 40,
            fragmentation_chance: 0.16,
            initial_speed: 890,
            projectile_count: 1,
            tracer: false,
            base_price: 110,
        }
    }

    /// 整表替换是快照语义（上游删掉的条目不能留），另加按 id 取详情。
    #[tokio::test]
    async fn ammo_replace_is_a_snapshot_and_lookup_by_id() {
        let s = store();
        assert_eq!(s.ammo_count().await.unwrap(), 0, "一开始是空的");

        s.replace_ammo(vec![ammo("a1", "545x39mm-bp", 37), ammo("a2", "556x45mm-m855", 31)])
            .await
            .unwrap();
        assert_eq!(s.ammo_count().await.unwrap(), 2);

        let bp = s.get_ammo("a1").await.unwrap().expect("按 id 应当查得到");
        assert_eq!(bp.normalized_name, "545x39mm-bp");
        assert_eq!(bp.penetration_power, 37, "数值字段要完整取回");
        assert!(s.get_ammo("不存在").await.unwrap().is_none(), "查不到是 None，不是错误");

        // 第二次导入只有一条：旧的两条必须消失，不能留下上游已删的条目。
        s.replace_ammo(vec![ammo("a3", "762x39mm-ps", 26)]).await.unwrap();
        assert_eq!(s.ammo_count().await.unwrap(), 1);
        let all = s.search_ammo(vec![], 10).await.unwrap();
        assert_eq!(all[0].normalized_name, "762x39mm-ps");
    }

    /// 多个片段必须**全部**命中；顶部「匹配 N 发」与列表条数同源。
    #[tokio::test]
    async fn ammo_search_requires_every_token_and_count_matches() {
        let s = store();
        s.replace_ammo(vec![
            ammo("a1", "545x39mm-bp", 37),
            ammo("a2", "545x39mm-ps", 20),
            ammo("a3", "556x45mm-m855", 31),
        ])
        .await
        .unwrap();

        // 单片段命中两条
        assert_eq!(s.search_ammo(vec!["545".into()], 10).await.unwrap().len(), 2);
        // 加一个片段就精确到一条 —— 这正是「全部命中」的意义
        let bp = s.search_ammo(vec!["545".into(), "bp".into()], 10).await.unwrap();
        assert_eq!(bp.len(), 1, "{bp:?}");
        assert_eq!(bp[0].normalized_name, "545x39mm-bp");
        assert_eq!(bp[0].penetration_power, 37, "数值字段要完整取回");

        // 查不到就是空，不是全表
        assert!(s.search_ammo(vec!["不存在".into()], 10).await.unwrap().is_empty());

        // 计数与列表必须来自同一段条件。
        assert_eq!(s.count_ammo(vec!["545".into()]).await.unwrap(), 2);
        assert_eq!(s.count_ammo(vec!["545".into(), "bp".into()]).await.unwrap(), 1);
        assert_eq!(s.count_ammo(vec!["不存在".into()]).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn ammo_search_honours_the_limit() {
        let s = store();
        let items: Vec<Ammo> = (0..20).map(|i| ammo(&format!("a{i}"), &format!("545x39mm-{i:02}"), i)).collect();
        s.replace_ammo(items).await.unwrap();
        assert_eq!(s.search_ammo(vec!["545".into()], 5).await.unwrap().len(), 5);
    }

    fn task(id: &str, slug: &str, trader: &str, level: i64) -> TarkovTaskDetail {
        TarkovTaskDetail {
            task: TarkovTask {
                id: id.into(),
                normalized_name: slug.into(),
                name_zh: Some(format!("{slug} 中文")),
                name_en: None,
                trader: trader.into(),
                trader_name_zh: None,
                trader_image: format!("https://img/{trader}.png"),
                task_image: format!("https://img/{slug}.png"),
                map: "customs".into(),
                map_name_zh: None,
                min_level: level,
                is_kappa: level > 40,
                is_lightkeeper: false,
                experience: 1000,
                wiki_link: "https://x".into(),
                faction: None,
                restartable: false,
                updated_at: 0,
            },
            objectives: vec![TarkovObjective {
                objective_type: "shoot".into(),
                description_key: "6575a64d3fc09bdfb38b713d".into(),
                display_text: "击杀 5 个 Scav ×5".into(),
                marks: String::new(),
            }],
            rewards: vec![TarkovReward {
                kind: "standing".into(),
                ref_id: "5a7c2eca46aef81a7ca2145d".into(),
                name_zh: None,
                amount: 0.1,
                extra: None,
            }],
            prereqs: vec![TarkovPrereq {
                prereq_id: "p1".into(),
                status: "complete".into(),
            }],
            successors: vec![],
            keys: vec![],
            requirements: vec![],
            fails: vec![],
        }
    }

    /// 整表替换 + 中文名与英文 slug 都要能查到（用户打哪个取决于上游有没有语言包）。
    #[tokio::test]
    async fn task_replace_search_matches_slug_and_chinese_name() {
        let s = store();
        assert_eq!(s.task_count().await.unwrap(), 0);

        let mut first = task("k3", "first-in-line", "prapor", 1);
        first.task.name_zh = Some("彻夜难眠".into());
        s.replace_tasks(vec![
            task("k1", "gunsmith-part-1", "mechanic", 5),
            task("k2", "gunsmith-part-2", "mechanic", 10),
            first,
        ])
        .await
        .unwrap();
        assert_eq!(s.task_count().await.unwrap(), 3);

        assert_eq!(s.search_tasks(vec!["gunsmith".into()], 10).await.unwrap().len(), 2);
        let one = s.search_tasks(vec!["gunsmith".into(), "part-2".into()], 10).await.unwrap();
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].normalized_name, "gunsmith-part-2");
        assert_eq!(one[0].trader, "mechanic");
        assert_eq!(one[0].min_level, 10);

        // 中文名与 slug 都能命中同一条。
        assert_eq!(s.search_tasks(vec!["first".into()], 10).await.unwrap().len(), 1);
        let zh = s.search_tasks(vec!["彻夜".into()], 10).await.unwrap();
        assert_eq!(zh.len(), 1, "中文名也要能查到: {zh:?}");
        assert_eq!(zh[0].normalized_name, "first-in-line");

        // 查不到就是空，不是全表。
        assert!(s.search_tasks(vec!["不存在".into()], 10).await.unwrap().is_empty());

        // 整表替换：第二次只剩一条。
        s.replace_tasks(vec![task("k9", "only-one", "prapor", 1)]).await.unwrap();
        assert_eq!(s.task_count().await.unwrap(), 1);
    }

    /// 子表要跟着主表一起进出、顺序必须保住；替换时旧任务的子表也要清掉。
    #[tokio::test]
    async fn task_detail_roundtrips_children_and_replaces_them() {
        let s = store();
        let mut detail = task("k1", "first-in-line", "prapor", 1);
        // 顺序是渲染的序号来源，插进去乱序取出来必须还是原序。
        detail.objectives = vec![
            TarkovObjective {
                objective_type: "visit".into(),
                description_key: "o1".into(),
                display_text: "去海关看看".into(),
                marks: "可选".into(),
            },
            TarkovObjective {
                objective_type: "shoot".into(),
                description_key: "o2".into(),
                display_text: "击杀 3 个 Scav ×3".into(),
                marks: "战局内".into(),
            },
        ];
        // v12 新增的三张子表也要能进出。
        detail.keys = vec![TarkovTaskKey {
            map_name: "海关".into(),
            keys: "宿舍206房间钥匙".into(),
        }];
        detail.requirements = vec!["大老板 忠诚等级 >= 2".into()];
        detail.fails = vec![TarkovTaskFail {
            task_name: "第三只眼".into(),
            status: "complete".into(),
        }];
        // 后续任务也要能进出：它是导入时反转前置得到的。
        detail.successors = vec![TarkovSuccessor {
            successor_id: "k9".into(),
            status: "complete".into(),
        }];
        s.replace_tasks(vec![detail]).await.unwrap();

        let got = s.task_detail("k1".into()).await.unwrap().expect("应当能取回");
        assert_eq!(got.task.normalized_name, "first-in-line");
        assert_eq!(got.task.trader_image, "https://img/prapor.png");
        assert_eq!(got.objectives.len(), 2);
        assert_eq!(got.objectives[0].objective_type, "visit", "顺序要保住");
        assert_eq!(got.objectives[0].display_text, "去海关看看");
        assert_eq!(got.objectives[0].marks, "可选");
        assert_eq!(got.objectives[1].display_text, "击杀 3 个 Scav ×3");
        assert_eq!(got.objectives[1].marks, "战局内");
        assert_eq!(got.rewards.len(), 1);
        assert!((got.rewards[0].amount - 0.1).abs() < 1e-9, "声望是小数");
        assert_eq!(got.prereqs[0].prereq_id, "p1");
        assert_eq!(got.successors.len(), 1);
        assert_eq!(got.successors[0].successor_id, "k9");
        assert_eq!(got.keys.len(), 1, "钥匙要跟着任务一起回来");
        assert_eq!(got.keys[0].map_name, "海关");
        assert_eq!(got.keys[0].keys, "宿舍206房间钥匙");
        assert_eq!(got.requirements, vec!["大老板 忠诚等级 >= 2".to_string()]);
        assert_eq!(got.fails[0].task_name, "第三只眼");
        assert_eq!(got.fails[0].status, "complete");

        // 整表替换要连子表一起清掉 —— 否则删掉的任务会留下孤儿目标。
        s.replace_tasks(vec![task("k2", "b", "prapor", 1)]).await.unwrap();
        assert!(s.task_detail("k1".into()).await.unwrap().is_none(), "旧任务要没了");
        assert_eq!(s.task_detail("k2".into()).await.unwrap().unwrap().objectives.len(), 1);

        // 不存在的 id 是 None，而不是空壳。
        assert!(s.task_detail("nope".into()).await.unwrap().is_none());
    }

    fn item(id: &str, slug: &str, avg: Option<i64>) -> TarkovItem {
        TarkovItem {
            id: id.into(),
            normalized_name: slug.into(),
            name_zh: None,
            base_price: 1000,
            last_low_price: avg.map(|v| v - 10),
            avg24h_price: avg,
            low24h_price: avg.map(|v| v - 100),
            high24h_price: avg.map(|v| v + 100),
            change_48h: Some(215),
            change_48h_percent: Some(0.4),
            offer_count: Some(20),
            sell_trader_name: Some("Prapor".into()),
            sell_trader_price: Some(8278),
            min_level_flea: 25,
            grid_w: 1,
            grid_h: 1,
            weight: 1.5,
            icon_url: Some(format!("https://assets/{id}-icon.webp")),
            image_url: Some(format!("https://assets/{id}-grid.webp")),
            wiki_link: Some("https://wiki/x".into()),
            dev_link: Some("https://tarkov.dev/item/x".into()),
            last_scan: Some(1_700_000_000),
        }
    }

    async fn publish(s: &ResourceStore, version: &str) -> Result<TarkovCounts> {
        s.publish_tarkov(
            vec![ammo("a", version, 20)],
            vec![item("a", version, Some(123))],
            vec![task(version, version, "prapor", 1)],
        ).await
    }

    #[tokio::test]
    async fn tarkov_snapshot_rolls_back_items_tasks_children_and_timestamp_together() {
        let s = store();
        let counts = publish(&s, "old").await.unwrap();
        assert_eq!(counts, TarkovCounts { ammo: 1, items: 1, tasks: 1 });
        // 固定旧时间戳，避免两次发布在同一秒完成导致误判。
        s.set_setting(REFRESH_SETTING_KEY, "123").await.unwrap();
        for table in ["tarkov_item", "tarkov_task", "tarkov_task_reward", "settings"] {
            s.conn.lock().unwrap().execute_batch(&format!(
                "CREATE TRIGGER fail_publish BEFORE INSERT ON {table}
                 BEGIN SELECT RAISE(ABORT, 'mock failure'); END;"
            )).unwrap();
            let err = publish(&s, "new").await.unwrap_err();
            assert!(err.to_string().contains("mock failure"), "{table}: {err:#}");
            s.conn.lock().unwrap().execute_batch("DROP TRIGGER fail_publish").unwrap();
            assert_eq!(s.tarkov_counts().await.unwrap(), counts);
            let (a, it) = s.ammo_detail("a").await.unwrap().unwrap();
            assert_eq!(a.normalized_name, "old");
            assert_eq!(it.unwrap().normalized_name, "old");
            assert_eq!(s.task_detail("old".into()).await.unwrap().unwrap().rewards.len(), 1);
            assert!(s.task_detail("new".into()).await.unwrap().is_none());
            assert_eq!(s.get_setting(REFRESH_SETTING_KEY).await.unwrap().as_deref(), Some("123"));
        }
        publish(&s, "new").await.unwrap();
        assert_ne!(s.get_setting(REFRESH_SETTING_KEY).await.unwrap().as_deref(), Some("123"));
        let (a, it) = s.ammo_detail("a").await.unwrap().unwrap();
        assert_eq!(a.normalized_name, "new");
        assert_eq!(it.unwrap().normalized_name, "new");
        assert!(s.task_detail("old".into()).await.unwrap().is_none());
        assert!(s.task_detail("new".into()).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn tarkov_snapshot_rejects_empty_groups_and_allows_missing_item_details() {
        let s = store();
        publish(&s, "old").await.unwrap();
        assert!(s.publish_tarkov(vec![ammo("b", "bad", 20)], vec![], vec![]).await.is_err());
        assert!(s.ammo_detail("b").await.unwrap().is_none());
        s.replace_items(vec![]).await.unwrap();
        let (a, it) = s.ammo_detail("a").await.unwrap().unwrap();
        assert_eq!(a.normalized_name, "old");
        assert!(it.is_none());
    }

    /// 用两条资源连接和一条消息写线程模拟发布期间的读写，避免单连接锁掩盖跨表读问题。
    #[tokio::test]
    async fn tarkov_snapshot_is_consistent_during_concurrent_message_writes() {
        use crate::{MessageStore, NewMessage, Scope, StoreConfig, open_resource_store};
        use std::time::Instant;

        let dir = std::env::temp_dir().join(format!("qqbot-snapshot-{}-{:?}", std::process::id(), std::thread::current().id()));
        let path = dir.join("snapshot.db");
        let publisher = open_resource_store(path.clone()).await.unwrap();
        let reader = open_resource_store(path.clone()).await.unwrap();
        let messages = MessageStore::open(StoreConfig { path, ..StoreConfig::default() }).unwrap();
        let make = |version: &str| {
            let ammo = (0..200).map(|i| ammo(&format!("id{i}"), version, 10)).collect();
            let items = (0..5500).map(|i| item(&format!("id{i}"), version, Some(150))).collect();
            let tasks = (0..500).map(|i| task(&format!("t{i}"), version, "trader", 1)).collect();
            (ammo, items, tasks)
        };
        let (a, i, t) = make("old");
        publisher.publish_tarkov(a, i, t).await.unwrap();
        let (a, i, t) = make("new");
        let publication = async {
            let started = Instant::now();
            publisher.publish_tarkov(a, i, t).await.unwrap();
            started.elapsed()
        };
        let reads = async {
            for _ in 0..30 {
                let (ammo, item) = reader.ammo_detail("id0").await.unwrap().unwrap();
                assert_eq!(ammo.normalized_name, item.unwrap().normalized_name);
            }
        };
        let message_write = async {
            // 先让发布取得写锁。只记录时延，不对硬件性能或调度顺序作断言。
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            let started = Instant::now();
            messages.record(NewMessage {
                id: "M".into(), scope: Scope::Group, target_id: "G".into(),
                sender_id: None, sender_name: None, event_name: "test".into(),
                content: "测试".into(), raw: None, created_at: 0,
            });
            messages.flush().await.unwrap();
            started.elapsed()
        };
        let (elapsed, (), latency) = tokio::join!(publication, reads, message_write);
        eprintln!("整组发布时间 {elapsed:?}，并发消息提交耗时 {latency:?}");
        assert_eq!(messages.write_counts(), (1, 1, 0, 0));
        assert_eq!(reader.ammo_detail("id0").await.unwrap().unwrap().0.normalized_name, "new");
    }

    /// 相关性排序：完全匹配 > 前缀 > 其它；`count_items` 与检索条件必须一致。
    #[tokio::test]
    async fn item_replace_ranks_matches_and_gets_by_id() {
        let s = store();
        assert_eq!(s.item_count().await.unwrap(), 0);

        s.replace_items(vec![
            item("5447a9cd4bdc2dbd208b4567", "colt-m4a1-556x45-assault-rifle", Some(93642)),
            item("5c0e53c886f7744a13f54933", "slick-body-armor", None),
        ])
        .await
        .unwrap();
        assert_eq!(s.item_count().await.unwrap(), 2);

        let found = s.search_items(vec!["m4a1".into()], "m4a1".into(), 10).await.unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].avg24h_price, Some(93642), "数值字段要完整取回");

        // 按 id 精确取：这是 B3 详情视图走的路。
        let by_id = s.get_item("5447a9cd4bdc2dbd208b4567").await.unwrap();
        assert_eq!(by_id.unwrap().normalized_name, "colt-m4a1-556x45-assault-rifle");
        assert!(s.get_item("不存在的id").await.unwrap().is_none());

        // 缺价要真的存成 NULL，不能变成 0。
        let slick = s.search_items(vec!["slick".into()], "slick".into(), 10).await.unwrap();
        assert_eq!(slick[0].avg24h_price, None);
        assert_eq!(slick[0].base_price, 1000, "商人价仍在");

        let mut exact = item("i1", "aaa-magazine", Some(1000));
        exact.name_zh = Some("弹匣".into());
        let mut prefix = item("i2", "bbb-magazine-60", Some(2000));
        prefix.name_zh = Some("弹匣 60 发".into());
        let mut other = item("i3", "ccc-thing", Some(3000));
        other.name_zh = Some("别的东西".into());
        // 刻意乱序插入：排序只能来自 SQL，不能来自插入顺序。
        s.replace_items(vec![prefix, other, exact]).await.unwrap();

        let found = s.search_items(vec!["弹匣".into()], "弹匣".into(), 10).await.unwrap();
        assert_eq!(found.len(), 2, "只有两件带「弹匣」: {found:?}");
        assert_eq!(found[0].name_zh.as_deref(), Some("弹匣"), "完全匹配要排第一");
        assert_eq!(s.count_items(vec!["弹匣".into()]).await.unwrap(), 2);
        assert_eq!(s.count_items(vec!["没有这个".into()]).await.unwrap(), 0);
    }

    /// 写入后按 id 读回；同名再写是覆盖（同一行、关键词不重复登记）。
    #[tokio::test]
    async fn upsert_roundtrips_and_updates_in_place() {
        let s = store();
        let id = s
            .upsert(spec(ResourceScope::Group, "G1", "地图", "/img/map.png"))
            .await
            .unwrap();
        let got = s.get(id).await.unwrap().expect("应当能取回");
        assert_eq!(got.name, "地图");
        assert_eq!(got.scope, ResourceScope::Group);
        assert_eq!(got.owner_id, "G1");
        assert_eq!(got.path, PathBuf::from("/img/map.png"));
        assert_eq!(got.file_type, 1);

        let second = s.upsert(spec(ResourceScope::Group, "G1", "地图", "/b.png")).await.unwrap();
        assert_eq!(id, second, "同名应当覆盖而不是新增");
        assert_eq!(s.get(second).await.unwrap().unwrap().path, PathBuf::from("/b.png"));
        assert_eq!(s.keywords().await.unwrap().len(), 1, "关键词不应重复登记");
    }

    /// 同名关键词可以并存于不同归属（各群各一份、群与系统各一份）。
    #[tokio::test]
    async fn same_keyword_coexists_across_owners() {
        let s = store();
        s.upsert(spec(ResourceScope::Group, "G1", "地图", "/g1.png")).await.unwrap();
        s.upsert(spec(ResourceScope::Group, "G2", "地图", "/g2.png")).await.unwrap();
        assert_eq!(s.keywords().await.unwrap().len(), 2, "两个群各自持有一份同名关键词");

        s.upsert(spec(ResourceScope::System, SYSTEM_OWNER, "地图", "/s.png"))
            .await
            .unwrap();
        // 群与系统各持一份，触发时由插件决定优先级。
        assert_eq!(s.keywords().await.unwrap().len(), 3);
    }

    /// 同一归属内重复登记关键词必须被拒绝；系统归属也要走同一套判定。
    #[tokio::test]
    async fn duplicate_keyword_is_rejected_per_scope() {
        let s = store();
        s.upsert(spec(ResourceScope::Group, "G1", "地图", "/a.png")).await.unwrap();
        let other = s.upsert(spec(ResourceScope::Group, "G1", "别的", "/b.png")).await.unwrap();

        let err = s
            .add_keyword("地图", ResourceScope::Group, "G1", other)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("已被占用"), "应拒绝同群内重复关键词: {err:#}");

        s.upsert(spec(ResourceScope::System, SYSTEM_OWNER, "地图", "/sys.png"))
            .await
            .unwrap();
        let sys_other = s
            .upsert(spec(ResourceScope::System, SYSTEM_OWNER, "别的", "/sys2.png"))
            .await
            .unwrap();

        // 这条断言是 NULL 陷阱的回归：owner_id 若用 NULL，
        // 三列主键会失效，下面这次插入就会悄悄成功。
        let err = s
            .add_keyword("地图", ResourceScope::System, SYSTEM_OWNER, sys_other)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("已被占用"), "{err:#}");
    }

    #[tokio::test]
    async fn delete_removes_keywords_too() {
        let s = store();
        let id = s.upsert(spec(ResourceScope::Group, "G1", "地图", "/a.png")).await.unwrap();
        s.add_keyword("海关", ResourceScope::Group, "G1", id).await.unwrap();
        assert_eq!(s.keywords().await.unwrap().len(), 2);

        assert!(s.delete(ResourceScope::Group, "G1", "地图").await.unwrap());
        assert!(s.keywords().await.unwrap().is_empty(), "关键词应当随资源级联删除");
        assert!(s.get(id).await.unwrap().is_none());
        assert!(!s.delete(ResourceScope::Group, "G1", "地图").await.unwrap(), "重复删除应返回 false");
    }

    #[tokio::test]
    async fn list_is_scoped_and_sorted() {
        let s = store();
        // 排序用 ASCII 名验证：SQLite 默认 BINARY 排序，中文按 UTF-8 字节序，
        // 不是拼音序 —— 对「列表稳定可复现」够用，但别指望它符合中文语感。
        s.upsert(spec(ResourceScope::Group, "G1", "b", "/b.png")).await.unwrap();
        s.upsert(spec(ResourceScope::Group, "G1", "a", "/a.png")).await.unwrap();
        s.upsert(spec(ResourceScope::Group, "G2", "c", "/c.png")).await.unwrap();
        s.upsert(spec(ResourceScope::System, SYSTEM_OWNER, "d", "/d.png")).await.unwrap();

        let g1 = s.list(ResourceScope::Group, "G1").await.unwrap();
        let names: Vec<&str> = g1.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["a", "b"], "只应包含本群资源，且按名称排序");
        assert_eq!(s.list(ResourceScope::System, SYSTEM_OWNER).await.unwrap().len(), 1);
    }

    /// 设置键值与控制者名单的读写；坏名单退回空表（不让启动失败），空名单是合法状态。
    #[tokio::test]
    async fn settings_and_system_controllers_roundtrip() {
        let s = store();
        // 建库会播种默认控制者，先确认这份默认值能被解出来。
        assert_eq!(
            s.system_controllers().await.unwrap(),
            vec![DEFAULT_SYSTEM_CONTROLLER.to_string()]
        );
        s.set_setting(SYSTEM_CONTROLLERS_KEY, "{ 不是数组 }").await.unwrap();
        assert!(
            s.system_controllers().await.unwrap().is_empty(),
            "解析失败应当退回空表，而不是把错误抛给调用方"
        );

        let list = vec!["a".to_string(), "b".to_string()];
        s.set_system_controllers(&list).await.unwrap();
        assert_eq!(s.system_controllers().await.unwrap(), list);
        assert!(s.is_system_controller("a").await.unwrap(), "名单里的应当命中");
        assert!(!s.is_system_controller("c").await.unwrap(), "名单外的不该命中");

        // 空列表是合法状态（「删掉最后一个控制者」），不该被默认值顶回来。
        s.set_system_controllers(&[]).await.unwrap();
        assert!(s.system_controllers().await.unwrap().is_empty());

        assert!(s.get_setting("nope").await.unwrap().is_none());
        s.set_setting("k", "v1").await.unwrap();
        assert_eq!(s.get_setting("k").await.unwrap().as_deref(), Some("v1"));
        s.set_setting("k", "v2").await.unwrap();
        assert_eq!(s.get_setting("k").await.unwrap().as_deref(), Some("v2"));
    }

    #[tokio::test]
    async fn seed_writes_default_only_once() {
        let conn = Connection::open_in_memory().unwrap();
        crate::schema::migrate(&conn).unwrap();
        let seeded: String = conn
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                [SYSTEM_CONTROLLERS_KEY],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(seeded, format!("[\"{DEFAULT_SYSTEM_CONTROLLER}\"]"));

        // 清空后再次 migrate 不应把默认值写回来 ——
        // 否则「删掉最后一个控制者」会是一个无法完成的动作。
        conn.execute("DELETE FROM settings WHERE key = ?1", [SYSTEM_CONTROLLERS_KEY])
            .unwrap();
        crate::schema::migrate(&conn).unwrap();
        let left: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM settings WHERE key = ?1",
                [SYSTEM_CONTROLLERS_KEY],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(left, 0, "已清空的控制者列表不该被重新播种");
    }
}
