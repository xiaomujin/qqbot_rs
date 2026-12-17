# qqbot

基于 **QQ 开放平台官方 API v2** 的群聊 / 单聊机器人，Rust 实现。

- **收发消息**：群聊（@机器人 / 全量）、单聊；文本 / Markdown / 富媒体
- **图片渲染**：纯 Rust `resvg` 光栅化，**无 Chromium、无 Node**，单二进制部署
- **协议正确性**：被动回复窗口、`msg_seq` 递增、主动消息配额全部按官方文档实现
- **可扩展**：显式路由表 + 责任链插件模型，加一条指令只需实现一个 trait
- **零外部依赖**：会话状态、去重、缓存在进程内，不需要 Redis / 数据库服务

> 给 AI 编码代理的项目约束见 [AGENTS.md](AGENTS.md)；
> 协议要点速查见 [docs/qq-bot-api-v2-protocol.md](docs/qq-bot-api-v2-protocol.md)。

---

## 快速开始

工作区最低支持 **Rust 1.100**。使用 rustup 时，在仓库内运行 `cargo` 会按 [rust-toolchain.toml](rust-toolchain.toml) 选择 **1.100.0** 和 Clippy。首次使用需要下载工具链，也可提前运行 `rustup toolchain install 1.100.0 --profile minimal --component clippy`。

### 1. 配置

任选一种（优先级从高到低）：

```bash
# 方式一：配置文件（推荐）—— 模板带注释，config.toml 已加入 .gitignore
cp config.example.toml config.toml
# 然后填 app_id / client_secret

# 方式二：环境变量（容器 / CI 用这个）
export QQBOT_APP_ID=你的AppID
export QQBOT_APP_SECRET=你的AppSecret
```

### 2. 运行

```bash
cargo run --release        # 连接网关并开始服务
cargo run -- check         # 只校验凭据与网关信息，不建立长连接
cargo run -- self-test     # 离线渲染自检（无需网络与凭据）
```

**对外跑一律 release**：渲染慢 20~30 倍的 debug 构建会把大卡片顶破
`render.timeout_secs`（默认 5 秒）而降级成文字；debug 只用来 `cargo check` /
`test` / `clippy`。长期部署用独立的 `run\` 目录（`.\deploy.ps1`），见[部署](#部署)。

无参数和显式 `run` 才会启动在线实例。未知模式或多余参数会在读取配置前报错退出。

日志级别用 `RUST_LOG` 控制，例如 `RUST_LOG=debug`。每分钟的「运行统计」汇总在途数、
派发丢弃、网关排队与插件耗时峰值、渲染超时、消息库积压及写入失败。入站消息日志用正文长度和附件数量代替正文与附件地址。
任务容量、过载策略、关停行为及离线验收方法见[五轮重构计划](docs/refactor-plan.md)。

### 3. 群里 @ 机器人

| 指令 | 说明 |
|---|---|
| `ping` | 存活探测 |
| `骰子` / `roll` / `r` / `.r` / `。r` | 掷骰。**每个入口都认两种记法**：`骰子 3d6` 是 NdM（会列出每一颗骰子，数量可省：`d6` = `1d6`），`骰子 100` / `.r 5 10` 是区间（取 `[a,b]` 内的一个整数，两数自动排序）。无参数 = 1d100，结果走 Markdown |
| `塔科夫时间` | 游戏内时刻（现实 × 7），按莫斯科时区取，回两行（左 / 右相差 12 小时） |
| （无需命令） | 消息里出现 `bilibili.com/video/...` 或 `b23.tv/...` 时自动展开视频卡片（封面 + 标题 + 数据），同会话 5 分钟内不重复 |
| `哔哩订阅 <UID>` / `哔哩退订 <UID>` | 按群订阅 UP 主（**群管理员**）。订阅前会校验 UID 是否存在 |
| `今日番剧` / `每日番剧` / `最新番剧` | 番剧一周更新（抓 `agedm.io/update`，自绘卡片，最多 20 部） |
| `图语 <文字>` | 之后发的**下一张图**会被配上这段文字重发（一次性，5 分钟内有效） |
| `服务器` / `服务器状态` | 塔科夫各服务与总体状态（前缀 `塔科夫` / `tkf` 可选，共 6 种写法），缓存 20 分钟 |
| `跳蚤 <片段>` | 跳蚤市场：回一条 **Markdown 列表**，最多 10 件，每件两行（名称 / 商人收购价 + 跳蚤均价 + **可点「详情」**）。空格分隔多个关键词是 AND；`跳蚤m4a1` 不带空格也认 |
| `跳蚤 <24位id>` | 同一命令，参数是物品 id 时给**详情**：图片 / 商人基准价与最高收购（带商人名）/ 跳蚤均价与 24h 区间 / 48h 涨跌（含百分比）/ 挂单数 / 占格与每格价值 / 跳蚤准入等级 / wiki 与 tarkov.dev 链接 |
| `塔科夫更新数据` / `tkf更新数据` | 立刻刷新塔科夫全部数据（**系统控制者**）：跳蚤物品 + 弹药 + 任务，一次下载 7 个静态 JSON（约 21 MB）。平时**每小时自动刷新**，此命令用于「刚改完想马上看到」 |
| `查子弹 <片段>` | 弹药：回一条 **Markdown 列表**，最多 10 发，每发两行（名称 / 伤害·穿透·甲伤 + **可点「详情」**）。中英文都能查，空格分隔多个关键词是 AND，`查子弹m855` 不带空格也认 |
| `查子弹 <24位id>` | 同一命令，参数是物品 id 时给**详情**：图片 / 弹道与飞行特性（初速、碎弹率、弹丸数、曳光）/ 商人基准价与最高收购 / 跳蚤均价与 24h 区间 / 48h 涨跌 / 占格与每格价值 / wiki 与 tarkov.dev 链接 |
| `查任务 <片段>` | 塔科夫任务，回一条 **Markdown 卡片**：名称 / 概要 / 目标 / 奖励 / 起始奖励 / 前置 / 后续 / 失败条件 / 需要钥匙 / 商人要求。前置与后续任务是**可点击文本**（点一下把 `查任务 <名>` 插进输入框，群聊不支持点击直接发送）。目标超过 3 条时整段包进**代码块**，客户端里可折叠 |
| `boss刷` / `boss概` / `boss刷新率` | 各地图 BOSS 刷新率**实时数据**（静态 JSON，缓存 10 分钟）。名称是 slug，如 `bossReshala` |
| `地图 <名>` | 塔科夫地图，12 张：`储备站` `灯塔` `工厂` `海岸线` `海关` `街区` `立交桥` `森林` `实验室` `疗养院` `中心区` `迷宫`。也认 `地图海关` / `海关地图` |
| `任务流程图` 等 | 6 张速查图：`任务流程图` `任务物品图` `信誉栏位图` `boss丢包时间` `3x4道具` `耳机强度` |
| `集市` | 三角洲集市：活动物品的当前价与建议价（数据源 `kkrb.net`，缓存 5 分钟） |
| `脑机` | 三角洲脑机：各容器消耗能量 |
| `密码` | 三角洲密码门：零号大坝 / 长弓溪谷 / 巴克什 / 航天基地 / 潮汐监狱 |
| `一图流` | 上面三块合成**一张**分段卡片（密码门 / 集市 / 脑机） |
| （可选前缀） | 上面四条都认 `三角洲` 前缀：`三角洲集市` / `三角洲脑机` / `三角洲密码` / `三角洲一图流`，用于避开与其它插件的撞词；带前缀的写法不进帮助 |
| `ba <名>` | 蔚蓝档案角色图（arona 接口）。查不到时列出候选名；一次最多发 3 张 |
| `词云` | 用最近 `wordcloud_window_days` 天的群聊语料渲染词云图片（字号与透明度按词频映射）。**机器人指令也计入统计**，包括 `骰子 3d6` 这类带参数的指令和历史词云查询；本次查询本身不计入本次结果，从下一次统计起才计入语料 |
| `我的\|本群` + `今日\|本周\|本月\|本年` + `词云` | 指定范围与时间窗，共 8 种组合，如 `本群本周词云`、`我的今日词云`。时间按**北京时间**切（周一为一周起点）。仍保留 3 个不同词的门槛、时间窗与「我的」个人隔离；未启用持久化时同样统计内存语料（包括指令） |
| `日报` | 当日早报长图（接口直接返图；图床不可达时本地渲染同版式的长文卡）。需在配置里填 `daily.token`，否则该指令不注册 |
| `<关键词>` | 发送收录的素材。**本群优先，其次系统资源** |
| `资源列表` | 本群资源 + 系统资源清单（含别名与说明） |
| `收录 <关键词>` | **群管理员**：把本条消息的图片收进本群；或 `收录 <关键词> <路径>` 从服务器本地导入（保真） |
| `别名 <关键词> <新词>` | **群管理员**：给本群资源加触发词 |
| `删除资源 <关键词>` | **群管理员**：删除本群资源（删不到系统资源） |
| `系统收录` / `系统别名` / `系统删除` / `系统列表` | **系统控制者**：管理全局资源 |
| `系统控制者 添加/移除 <openid>` | **系统控制者**：管理控制者名单 |
| `帮助` | 自动生成的指令表 |

---

## 配置

优先级（从高到低）：

1. **环境变量** `QQBOT_*` / `RUST_LOG` —— 部署期覆盖（容器 / CI / systemd）
2. **`config.toml`** —— 本机基线，允许只写一部分
3. 内置默认值

`config.toml` 默认从当前目录向上查找；也可以用 `QQBOT_CONFIG` 指定路径（此时文件必须存在）。
仓库里的 [config.example.toml](config.example.toml) 是带注释的模板：

```bash
cp config.example.toml config.toml
```

**没写进 `config.toml` 的键一律退回默认值**，所以以后新增键不会让旧配置失效；
但键名**拼错会直接报错**，不会被静默忽略。

| 键 | 环境变量 | 默认值 | 说明 |
|---|---|---|---|
| `app_id` | `QQBOT_APP_ID` | 无（必填） | 机器人 AppID |
| `client_secret` | `QQBOT_APP_SECRET` | 无（必填） | 机器人 AppSecret |
| `api_base` | `QQBOT_API_BASE` | 官方地址 | API 基址（调试 / 私有化部署） |
| `gateway_url` | `QQBOT_GATEWAY_URL` | 自动探测 | 网关地址（调试用） |
| `db_path` | `QQBOT_DB_PATH` | `data/qqbot.db` | 消息库路径。**置为空串即关闭持久化**（词云退回内存语料） |
| `retention_days` | `QQBOT_RETENTION_DAYS` | `365` | 消息保留天数（1 ~ 36500），超期由定时任务清理 |
| `wordcloud_window_days` | `QQBOT_WORDCLOUD_WINDOW_DAYS` | `30` | 词云统计窗口 |
| `log_level` | `RUST_LOG` | `info` | 日志级别 |
| `session_shards` | `QQBOT_SESSION_SHARDS` | CPU 核数 × 2 | 会话分片数 |
| `dispatch_concurrency` | `QQBOT_DISPATCH_CONCURRENCY` | `16` | 同时执行的普通消息插件链上限。互动回执使用独立任务容量 |
| `render.timeout_secs` | `QQBOT_RENDER_TIMEOUT_SECS` | `5` | 渲染总预算（秒），含排队及等待执行。过期且未启动的工作跳过 |
| `daily.token` | `QQBOT_DAILY_TOKEN` | 空 | 早报接口令牌。**留空则不注册 `日报` 指令** |
| `daily.api_url` | `QQBOT_DAILY_API_URL` | alapi 早报 | 早报接口地址（任何返回 `data.image` 的接口都能换） |
| `daily.cache_secs` | `QQBOT_DAILY_CACHE_SECS` | `1800` | 早报缓存时长（1 ~ 86400） |
| `resources.basepath` | `QQBOT_RESOURCES_BASEPATH` | `data/resources` | 从消息收录的素材落盘目录 |
| `resources.system_controllers` | `QQBOT_SYSTEM_CONTROLLERS` | 数据库 | 系统控制者 openid（逗号或空格分隔）。**显式设置时覆盖数据库** |

> 「缺失」与「非法」是两回事：**没写** → 用默认值；**写了但解析不了**
> （例如 `QQBOT_RETENTION_DAYS=abc`）→ 启动直接报错，不会静默回退成 365 天。
>
> 启动日志会打一行 `配置已加载 sources=...`，说明这次生效的来源，
> 便于排查「我改的到底是哪个文件」。

---

## 编写插件

实现 `qqbot_core::Handler`，然后注册到路由表：

```rust
use async_trait::async_trait;
use qqbot_core::{Ctx, Handled, Handler, Matcher};

pub struct SignInPlugin;

#[async_trait]
impl Handler for SignInPlugin {
    async fn handle(&self, ctx: &Ctx) -> Handled {
        // ctx.arg(0) / ctx.content() / ctx.sender_name() / ctx.is_admin()
        ctx.reply.text("签到成功 +1 天").await.ok();
        Handled::Consumed   // 终止责任链；返回 Next 则继续交给下一个插件
    }

    fn name(&self) -> &str { "签到" }
}

// 注册（放在 qqbot_plugins::register 里）
router.on_group(Matcher::Command("签到".into()), SignInPlugin);
```

回复卡片只需给内容 —— 用哪个模板、高度多少都由 `Card` 算，
渲染 → 上传 → 发送由 `Reply` 一次完成：

```rust
use qqbot_render::Card;

let card = Card::new("签到成功")
    .row("小明", "+1 天")
    .footer("数据来自签到表");   // 不调用则用模板默认页脚
ctx.reply.card(&card).await?;
```

`Card` 的几何是**唯一一处**定义（首行 y=156、行距 48、页脚余量 40，见
`crates/qqbot-render/src/card.rs`）：加一行就自己长高，调用方不需要算。
`.section("小标题")` 会插入分段行，整张卡自动换成 `sections.svg`；
`.paragraph("长文")` / `.note("附注")` 会自动折行并换成 `lines.svg`（长文卡：
橙色横幅 + 标题行 + 正文 + 灰底注释框，早报走的就是它）——
调用方不必知道有哪三个模板。

长文卡的 y 坐标由 `Card` 算好塞进数据（`lines[].y` / `note.lines[].y`），
模板只负责画。渲染有硬上限 `MAX_DIMENSION = 4096` **输出像素**，而 15 条早报
折完约 2000 用户坐标、2.0 倍率会超过它（渲染器直接报 `BadSize`），所以倍率由
`Card::fit_scale` 在 `2.0 / 1.5 / 1.0` 三档里自适应；极端长的一期只缩倍率、
不丢内容。插件面只调 `Reply::card`，几何与倍率一概不碰。

需要完全自定义布局时才直接给 SVG（词云走的就是这条）：

```rust
let svg = qqbot_render::build_wordcloud_svg(&words, 900, 640, "群聊词云");
ctx.reply.svg(svg).await?;
```

**为什么用显式路由表而不是过程宏注解**：路由表是数据，可打印、可单测、
可自动生成 `帮助`（见 `HelpPlugin`）；而 Rust 过程宏的编译错误定位差，会显著拖慢迭代。

---

## 测试与自检

```bash
cargo test --workspace        # 离线基线 426 项通过（含端到端），另有 6 项忽略
cargo test --test end_to_end  # 只跑收发链路端到端
cargo test -p qqbot-gateway --test gateway_protocol  # 只跑网关协议（Identify/Resume/分片/op9）
cargo test -p qqbot-store     # 只跑存储：幂等 / 隔离 / 保留期边界 / 不阻塞
cargo run -- self-test        # 渲染链路离线自检（无需网络与凭据）
cargo run -- check            # 凭据与网关连通性
```

### 端到端测试（`tests/end_to_end.rs`）

不依赖真实凭据、不触碰线上：测试内起一个**本地 mock HTTP 服务器**，
真实跑 `ApiClient` + `SessionRegistry` + `Dispatcher` + 插件 + `RenderService`，
只把网络出口指向 127.0.0.1，然后断言 mock **实际收到的 HTTP 请求**。

装配本身走**产品那条路**（`qqbot::assembly::assemble_with`）：插件、存储、
资源库、分发器与生产完全同源，测试不再自己拼一份 —— 手抄的那份已经漂移过
（渲染超时、分片数各写各的，保留期清理一次都没被走到）。

覆盖：鉴权头格式、`msg_id`/`msg_seq` 语义、事件去重幂等、群聊/单聊端点选择、
「收到词云 → 渲染 PNG → 分片上传 → 合并 → 以 `msg_type=7` 发送图片」全链路、
纯指令语料（含参数与历史词云查询）出图、内存语料同样计入指令、
本次查询只从下一次统计起算、秒传缓存命中、未知事件无副作用。

### 运维小工具

```bash
# 查看消息库统计（行数、入队/写入/丢弃数、保留期）
cargo run -p qqbot-store --example seed -- data/qqbot.db

# 塞一条 400 天前的消息，然后重启机器人，验证保留期清理是否生效
cargo run -p qqbot-store --example seed -- data/qqbot.db 400 "旧消息"
```

---

## 部署

构建环境使用项目固定的 **Rust 1.100.0**，运行已编译的机器人无需安装 Rust。
SQLite 走 `rusqlite` 的 `bundled` 特性，源码随依赖一起编译，**无需预装 SQLite**。

发布与测试用**两个互不相干的运行目录**，同一份代码、各自一份配置与数据：

| | 发布 | 测试 |
|---|---|---|
| 目录 | `run\`（**独立目录，不入库**） | `target\devrun\`（在 `/target` 里） |
| 构建 | `cargo build --release` | `cargo build`（debug） |
| 配置 | `run\config.toml` | 仓库根 `config.toml` |
| 数据 / 日志 | `run\data\`、`run\logs\` | `data\`、`target\live.log` |
| 一条命令 | `.\deploy.ps1` | `.\dev.ps1` |

```powershell
copy config.toml run\config.toml   # 首次：发布目录自带一份配置
.\deploy.ps1                       # 构建 release → 部署到 run\ → 重启
.\deploy.ps1 -NoRestart            # 仍会停旧实例、替换文件，保持停止状态
.\dev.ps1                          # 测试：构建 debug → 从 target\devrun 重启
# Windows PowerShell 5.1 也能跑：脚本会自己切到 pwsh（有的话），哈希走 .NET 不依赖模块
pwsh -File .\deploy.ps1            # 想显式指定解释器就这么写
```

`deploy.ps1` 的顺序是**先构建 → 再把新二进制拷成 `qqbot.exe.new` 并校验哈希 → 最后才停实例**：
任何一步出错都还在「线上没动」的状态。它不依赖 `Get-FileHash`（走 `[System.Security.Cryptography.SHA256]`）——
2026-11 有一次在某个宿主里那个 cmdlet 加载不到，脚本在**已经停掉实例之后**才报错，白停了一次。
`run\` 只依赖自己：二进制静态链接、模板编译期嵌入，运行时只读自己的
`config.toml` 与 `data\`，不读仓库里的任何文件（`.gitignore` 已忽略 `/run`）。
发布脚本在停机前检查配置是否存在，启动时显式指定发布目录的配置路径。手动启动时仍须注意程序会从工作目录向上查找配置。

**同一 AppID 只能有一个实例在线**，否则同一条消息会被回两遍 —— 所以两个脚本都会先停掉
所有 `qqbot` 进程：**测试期间发布实例是停着的**，这是刻意的（要一边测一边正常服务，
得用第二个 AppID）。

单一静态二进制，无运行时依赖。运行期不需要 Redis / 数据库
（会话状态、去重、缓存在进程内）；需要横向扩容时再引入外部存储。

需要多分片时，`/gateway/bot` 会返回建议分片数，`spawn_gateway` 会自动为每个分片
建立独立连接与独立 actor。

---

## 目录结构

```
crates/
├─ qqbot-api/       协议类型 + HTTP 客户端 + access_token 管理（唯一含 IO 的协议层）
├─ qqbot-gateway/   WebSocket 网关：Identify / 心跳 / Resume / 重连 / 分片
├─ qqbot-core/      会话 actor、发送层、路由表、插件 trait、事件分发
├─ qqbot-media/     富媒体分片上传、md5_10m 秒传、file_info 缓存
├─ qqbot-render/    SVG → PNG 渲染服务（resvg）与词云布局
├─ qqbot-store/     消息持久化（嵌入式 SQLite）：写线程批量提交 + 读线程 + 保留期清理
└─ qqbot-plugins/   业务插件（帮助 / 骰子 / 词云 / 日报 / 资源 / 塔科夫 / BA）
src/
├─ lib.rs           库入口：re-export 装配与配置（集成测试走的就是这条路）
├─ runtime.rs       有界任务派发、周期统计与退出收尾
├─ assembly.rs      装配：Config + PluginsConfig → App（产品与 e2e 共用一份）
├─ main.rs          组合根：CLI、网关连接、事件循环
└─ config.rs        配置加载（环境变量 > config.toml > 默认值）
```

---

## 设计要点

只有三处 actor，其余全部是普通 `async fn` + 责任链：

| Actor | 粒度 | 解决什么 |
|---|---|---|
| `GatewayActor` | 每分片一个 | `session_id` / `seq` / 心跳 / Resume 状态机 |
| `SessionShard` | 按 key 分片（CPU 核数 × 2） | `msg_seq` 递增、被动窗口、主动配额、顺序保证 |
| `RenderService` | 有界队列 + 并发上限 | CPU 密集渲染隔离、背压、超时降级 |

`SessionShard` 是最关键的一环：官方协议的三条硬约束都是「按键串行的状态机」，
放进固定数量的 shard actor 后**零锁、不可能死锁、天然有序**。

踩过的协议坑与接口清单见 [docs/qq-bot-api-v2-protocol.md](docs/qq-bot-api-v2-protocol.md)；
动代码之前请先读 [AGENTS.md](AGENTS.md)。
