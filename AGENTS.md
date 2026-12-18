# AGENTS.md

> 给 AI 编码代理（以及人类贡献者）的项目约束。
> 与 [README.md](README.md) 冲突时，**以本文件为准**；
> 协议要点速查见 [docs/qq-bot-api-v2-protocol.md](docs/qq-bot-api-v2-protocol.md)。

本文件只写「不看就会犯错」的东西。能靠读代码或 cargo 得到的信息一律不重复。

---

## 0. 项目速览

Rust workspace 实现的 QQ 官方 API v2 机器人（群聊 / 单聊，不含频道）。

| 项 | 值 |
|---|---|
| edition / resolver | `2024` / `3` |
| MSRV | **1.100**，项目通过 `rust-toolchain.toml` 固定 Rust **1.100.0** 并安装 Clippy |
| 结构 | 7 个 crate（`crates/*`）+ 根 package（**lib + bin**，`src/`）—— 装配在 lib 里，e2e 才引用得到 |
| lint 策略 | `unsafe_code = "deny"`、clippy `correctness = "deny"`，**零警告** |
| 测试基线 | 离线 441 项通过，另有 6 项忽略（含文档示例） |
| 运行时依赖 | 无。单静态二进制，不需要 Redis / 外部数据库 / Node / Chromium |

---

## 1. 命令

| 目的 | 命令 |
|---|---|
| 编译检查（迭代首选） | `cargo check --workspace` |
| lint | `cargo clippy --workspace --all-targets` |
| 测试 | `cargo test --workspace` |
| release 构建 | `cargo build --release --workspace` |
| 渲染自检（离线，无需网络与凭据） | `cargo run -- self-test`（逐个渲染**所有**内置模板 + 一张 `Card` + 一张长文卡 + 词云，产物在 `target/selftest/`） |
| 凭据与网关连通性 | `cargo run -- check` |
| 启动机器人（发布） | `.\deploy.ps1`（见下面「两个运行环境」） |
| 启动机器人（测试） | `.\dev.ps1` |
| 消息库统计 | `cargo run -p qqbot-store --example seed -- data/qqbot.db` |

日志级别用 `RUST_LOG`（如 `RUST_LOG=debug`）。

### 两个运行环境：发布 `run\`，测试 `target\devrun\`

同一份代码、同一个 AppID，但**运行时状态互不相干**：

| | 发布 | 测试 |
|---|---|---|
| 目录 | `E:\qqbot\run\`（**独立目录，不入库**） | `E:\qqbot\target\devrun\`（在 `/target` 里） |
| 二进制 | `cargo build --release` | `cargo build`（debug） |
| 配置 | `run\config.toml`（自带一份） | 项目根 `config.toml` |
| 数据 / 日志 | `run\data\`、`run\logs\` | `data\`、`target\live.log` |
| 一条命令 | `.\deploy.ps1` | `.\dev.ps1` |

`run\` 是**独立目录**：二进制静态链接、模板编译期嵌入，运行时只认自己的
`config.toml` 与 `data\`，不读项目里的任何文件。⚠️ 所以它**必须**自带 `config.toml` ——
`discover` 会从 cwd **向上**找配置，缺了就静默用上项目根那份，「独立」当场变成假的，
而启动照样成功。唯一能看出来的地方是启动日志第一行：
`配置已加载 sources=... 配置文件(E:\qqbot\run\config.toml)`。
两份配置**各改各的**：它是独立的一份拷贝，不会跟着仓库的 `config.toml` 走 ——
所以加插件配置 / 换 token 时，要用的那份得手动同步。两边的 `data\` 同理，
从发布那一刻起各记各的消息（发布那份是仓库 `data\` 的快照）。

**同一 AppID 只能有一个实例在线**：发布与测试同时跑，同一条消息会被回两遍。
两个脚本都会先停掉**所有** `qqbot` 进程再启动 —— 所以**测试期间线上是停着的**，
这是刻意的；要一边测一边正常服务，得用第二个 AppID（另建 `run-test\` 与它自己的配置）。

两边都从**副本 / 独立目录**启动的原因：Windows 会锁住正在运行的那个 exe。发布跑
`run\qqbot.exe`（不是 `target\release\qqbot.exe`）、测试跑 `target\devrun\qqbot.exe`
（不是 `target\debug\qqbot.exe`），cargo 才能随时重链。`cargo check` / `test` / `clippy`
走 debug profile，只写 `target/debug/deps/`，**永远不受影响**。
万一直接跑了 `target\release\qqbot.exe`，症状是 `failed to remove file ... 拒绝访问 (os error 5)`；
**不要**为了构建去杀进程或改锁，停掉机器人再编即可。

### 为什么发布必须 release（实测）

`render.timeout_secs` 的 5 秒是照 release 的预算定的，而 debug 构建的渲染慢 **20~30 倍**：

| 场景 | debug | release |
|---|---|---|
| 卡片（3 行） | 1184ms | 47ms |
| 词云 | 2727ms | 88ms |
| 番剧卡片（20 行，2000×2312） | 3530ms | 152ms |
| 8 张番剧卡片并发 | 5900ms | 330ms |

2026-10 就有一段时间拿 debug 副本对外跑：番剧那张 20 行卡 3.5 秒，并发几张就顶破 5 秒，
于是随机降级成文字 —— 群里的话是「又渲染超时了，这毛病比我摸鱼还稳定」
（`target/live.log` 里的 `渲染错误: 渲染超时`）。**这不是超时预算太小，是跑错了构建**：
release 下余量 20 倍以上，不用动 `render.timeout_secs`。

代价是 release 有 `lto = "thin"` + `codegen-units = 1`，全量构建慢、改一个 crate 也要重新
LTO 链接。所以**迭代用 debug**（`cargo check` / `test` / `clippy`），只有**要上线的那一次**
才 `cargo build --release`。也不要为了「让 debug 也快」去调
`[profile.dev.package."*"]` —— 那会让本机跑起来的样子和线上不一样，CPU 密集的渲染路径
尤其经不起这种偏差。

debug 唯一比 release 强的地方是整数溢出检查：`retention_days * DAY_SECS` 这类乘法
回绕会直接 panic，release 下则静默算出错误结果。所以**配置上界**（`MAX_RETENTION_DAYS`
等）是功能性代码，不是洁癖 —— 线上没有那层网。

**测试与 `self-test` 里仍把渲染超时放宽到 120 秒**（产品是 5 秒）：
几十个测试并行会把渲染服务挤爆，断言图片的测试随机失败没人受得了；
`self-test` 是诊断工具，失败应当意味着「渲染不出来」而不是「机器忙」。

---

## 2. 硬性禁令

1. **绝不运行 `cargo fmt` / `cargo fmt --all`。**
   本项目**不使用 rustfmt**：风格与默认配置不同（单行结构体字面量、存在超过 100 列的行）。
   `cargo fmt --check` 会标记几乎每个文件；跑一次 `--all` 会产生上千行无意义 diff，
   淹没真正的改动。要调整格式，**手工**改，只动你正在改的那几行。

2. **绝不给 `qqbot` 传 `main.rs` 未列出的子命令。**
   只接受 `run` / `check` / `self-test` / `help`。
   当前版本遇到其它值或多余参数会在加载配置前报错退出。历史版本会回退到 `run()`，
   两个实例同时在线会导致**同一群消息被回复两次**。只用纯参数解析单测验证错误输入。

3. **绝不同时运行两个实例。** 重启前先确认旧进程已退出。
   排查时用 `Get-Process qqbot`（注意：进程多于一个时它返回**数组**，不要直接做算术）。

4. **绝不把凭据 / 运行时数据 / 真实样例入库。**
   `config.toml`（含 AppSecret）、`.env`、`/data`、`/docs/samples/` 都在 `.gitignore` 里，
   而**本仓库是公开的**。`docs/samples/` 含真实 AppID、真实群 openid、真实群聊渲染出的词云截图，
   只留本地。提交前扫一眼 `git status`。

5. **不引入 `unsafe`**（`unsafe_code = "deny"`）。vendored 依赖里的不算。
   clippy 的 `correctness` 是 error 级别，不要用 `#[allow]` 压过去。

6. **不新增全局 `Mutex<HashMap<..>>` 之类的共享会话状态。** 会话状态一律走 `SessionShard`。

7. **渲染不引入外部进程 / 网络字体。** 纯 Rust `resvg` 光栅化是刻意的硬约束
   （无 Chromium、无 Node、单二进制）；别为了一个效果把它换掉。

8. **不引入 `actix-*` 系列。**

9. **不要用 `Select-String` / `grep` 过滤构建输出后只看匹配行。**
   这会把编译错误一起过滤掉，制造「测试全绿」的假象。判断成败**只看退出码**
   （PowerShell 里是 `$LASTEXITCODE`），再看完整输出。

---

## 3. 排障：陈旧构建产物

**症状**：源码里明明有这个函数，`cargo check` 却报
`no associated function or constant named ... found for struct ...`，
而 `git diff` 是空的。

**原因**：cargo fingerprint 过期 —— 它认为 crate 是最新的，但 `.rmeta` 早于那次改动。

**处理**：清掉**那一个** crate，然后重新检查：

```powershell
cargo clean -p qqbot-store   # 只清出问题的那一个
cargo check -p qqbot
```

注意 `cargo check` 的输出行本身也是线索：如果只打印了 `Checking qqbot` 而没有
`Checking qqbot-store`，就说明后者被判为「无需重编」，问题多半出在指纹而不是代码。

---

## 4. 架构边界（actor 不得扩大）

**只允许三类 actor**，判定准则：

> 有**独占的、跨消息保持的、必须串行访问**的状态 → Actor；
> 无状态的纯计算或 IO → 普通 `async fn`。

| Actor | 粒度 | 数量 | 独占状态 |
|---|---|---|---|
| `GatewayActor` | 每分片一个 | = 分片数 | `session_id` / `seq` / 心跳 / Resume 状态机 |
| `SessionShard` | **按 key 分片** | CPU 核数 × 2 | `msg_seq` 递增、被动窗口、主动配额、顺序 |
| `RenderService` | 有界队列 + 并发上限 | 1 | CPU 密集渲染的隔离、背压、超时降级 |

其余（发送层、路由表、插件、分发）全部是普通 `async fn` + 责任链。

约束：

- 禁止 `Box<dyn Any>` 消息；actor 的消息必须是**具体 enum**。
- 禁止在 actor 内部 `await` **无超时**的外部 IO。
- `SessionShard` 是「按 key 分片」，**不是一群一 actor** —— 群数量会无界增长。
- **定时任务不是 actor**：塔科夫数据每小时的刷新（`tarkov_data::spawn_hourly`）是一个普通
  `tokio::spawn` 循环 + 一把 `Mutex` 串行化，没有跨消息独占状态，因此不进上表。
- 扩大 actor 边界（新增第四类、或把无状态逻辑塞进 actor）属于架构变更：
  必须更新本节上面的边界表，并在提交说明里论证为什么现有三类不够用。
- actor 内部的 IO 边缘可以用**单方法 trait** 替换（如 `SessionShard` 的 `SendApi`），
  便于进程内测试；这只是给已有 actor 加一个可替换点，**不算**扩大 actor 边界。

事件流（改分发逻辑前先对照）：

```
网关 WS ──try_send(不阻塞)──▶ 事件通道 ──▶ Dispatcher
                                            ├─ 幂等去重（msg_id）
                                            ├─ 登记被动回复窗口
                                            └─ 责任链 → 插件 → Reply
                                                              │
                                              SessionShard ───┘ 分配 msg_seq / 校验配额
                                                              │
                                                          OpenAPI 发送
```

`src/runtime.rs` 的事件循环里，`dispatcher.handle_received()` **必须派生（spawn）出去**，不能在
`select!` 分支里直接 `await` —— 否则并发信号量只能拿到 1 个许可，一条慢命令
（如词云）会阻塞所有消息处理。这个注释在代码里，改之前先读。

---

## 5. 协议不变量（改发送链路前必读）

| 不变量 | 说明 |
|---|---|
| **只依据 `err_code` 判成败** | 失败时 HTTP 仍可能是 **200**，响应体里带 `err_code`。绝不能只看状态码 |
| **token 接口的 envelope 是 `code`，不是 `err_code`** | `POST /app/getAppAccessToken` 用响应体的 `code` 判成败（其余 OpenAPI 端点用 `err_code`）；两者别混，见 `client.rs::parse_token_response` |
| **`msg_seq` 必须由 `SessionShard` 分配** | 同一 `msg_id + msg_seq` 重复发送会被拒；不能在各处自行拼发送请求 |
| **Identify / Resume 的 `token` 必须带 `QQBot ` 前缀** | 漏掉前缀服务端立刻回 op 9 InvalidSession，表现为「连上了但收不到 READY」 |
| **被动窗口不同** | 单聊 60 分钟 / 4 次；群聊 5 分钟 / 5 次。**从收到消息开始计时**，不是从回复开始 |
| **事件会重推** | 相同 `msg_id` 可能推送多次，必须幂等去重 |
| **`file_info` 不能跨场景** | 单聊 / 群聊上传接口隔离，缓存 key 必须带 scene |
| **预签名 URL 不带 `Authorization`** | 对象存储直接校验签名 |
| **所有对外请求必须有超时** | 无超时的 `await` 是缺陷，不是风格问题 |

---

## 6. 代码规范

- **注释与文档用中文**，与现有代码保持一致。公共项写 `///`。
  踩过的坑要在代码里留下「为什么」，不要只写「做了什么」。
- **edition 2024**：let-chains 可用（`if let Some(x) = a && cond`）。
  这类写法会让 clippy 的 `collapsible_if` 更敏感 —— 按提示合并，**不要**用 `#[allow]`。
- **依赖只在根 `Cargo.toml` 的 `[workspace.dependencies]` 声明一次**，
  成员一律 `{ workspace = true }`，需要额外 feature 时在成员里追加（feature 是叠加的）。
  这样升版本只有一处要改，也不会出现版本漂移。
- **每个成员带 `[lints] workspace = true`**，不要写局部 lint 配置。
- **错误处理**：库用 `thiserror` 定义类型化错误，组合根（`main.rs` / `config.rs`）用 `anyhow`。
- **发到群里的错误文案不得包含 URL**：插件的接口地址常把 token 放在 query 上
  （日报就是 `…&format=json&token=…`），而 `reqwest::Error` 的 `Display` / `Debug`
  默认带着整条地址。`FetchError` 因此在**构造时**就 `without_url()`，只把中文原因
  交给用户（见 `qqbot-plugins/src/http.rs`）—— 2026-12 线上把 `token=` 跟着
  「请求失败」发进过群。新增错误文案时同样不许拼地址。
- **`qqbot-api` 的 `types` / `event` / `message` / `payload` 模块禁止出现 IO**；
  HTTP 只能写在 `client.rs`。协议类型要能离线单测。
- **最小化 diff**：不做与任务无关的重命名、重排、格式化。
- **改完 Markdown 必须回读校验**：Markdown 没有编译器，占位符残留、代码块围栏错位、
  路径里的反斜杠丢失，都不会被 clippy / 测试 / 构建发现。用脚本生成 Markdown 时，
  内容里的反引号与反斜杠**一律走占位符替换**（先写 `@@` 再整体换掉），不要直接写进
  模板字面量 —— 单级替换会把 ``` 变成 `@，而反斜杠会被静默吃掉。
- Rust 代码评审可加载 `rust-skills` 规则集（265 条 / 26 类）；
  已知误报：`#[async_trait]`（`Arc<dyn Handler>` 必需）、测试里的 `unwrap()`。

---

## 7. 目录导航：改哪里

| 要做的事 | 位置 |
|---|---|
| 新增 / 修改 HTTP 端点 | `crates/qqbot-api/src/client.rs` + 对应的 `bot.rs` / `group.rs` / `message.rs` |
| 新增协议类型 | 同上的类型模块，并**从 `lib.rs` 显式 re-export** |
| 网关状态机（Identify / 心跳 / Resume / 分片 / 重连） | `crates/qqbot-gateway/src/actor.rs` |
| 发送链路、`msg_seq`、被动窗口、配额 | `crates/qqbot-core/src/session.rs`。发送边缘是单方法 trait `SendApi`（`ApiClient` 是唯一生产实现），所以「被动过期 → 主动重试一次」这段策略有**进程内**测试（脚本化 adapter 直接驱动 `handle_send`），不必起 mock HTTP |
| 事件分发、去重、并发 | `crates/qqbot-core/src/dispatch.rs` |
| 路由表与插件 trait | `crates/qqbot-core/src/plugin.rs` |
| 业务插件 | `crates/qqbot-plugins/src/{help,dice,wordcloud,daily,resource,tarkov,ba,bili,bangumi,caption,ammo,task,market,delta,tarkov_image,timewin}.rs`，注册在 `lib.rs::register`。跳蚤与弹药的 Markdown 版式助手（零宽空格、价格段、图片/链接/页脚）在 `md.rs`，**别在插件里再抄一遍** |
| 资源管理（关键词→素材） | `crates/qqbot-plugins/src/resource.rs` + `crates/qqbot-store/src/resource.rs` |
| 数据库表结构 / schema 版本 | `crates/qqbot-store/src/schema.rs`。**两级版本管理**：不可再生表（`messages` / `resources` / `settings` / `bili_subscriptions` …）由 `SCHEMA_VERSION` 严格把关，版本不等**明确报错并要求删掉 `data/qqbot.db`**（报错发生在建表之前）；可再生表（`ammo` / `tarkov_item` / `tarkov_task*`）由 `TARKOV_SCHEMA_VERSION` 按**组**管理，版本不等就 `DROP` 这十张表并按最新 DDL 重建 + 触发回填，**不动消息历史**。加表 / 加列只改 `DDL` 并提对应版本号，不必写跨版本 `ALTER`（[ADR 0001](docs/adr/0001-plugin-outbound-refactor.md) 第 11 条） |
| 塔科夫数据刷新（7 个静态 JSON → 三张表） | `crates/qqbot-plugins/src/tarkov_data.rs`。**唯一写入者**：每小时自动（`[tarkov] refresh_hours`，0 = 关）+ 启动时按时间戳回填 + 系统控制者的 `塔科夫更新数据` / `tkf更新数据`。先全部下载再全部解析，最后写库；失败保留旧数据。批量下载用 `http::build_bulk_client`（300s），别和交互命令的 20s client 混用 |
| 插件对外 HTTP | `crates/qqbot-plugins/src/http.rs`（**插件唯一的对外 HTTP 入口**：统一 20s 超时与 UA，客户端带 `Accept-Encoding: gzip`——**别关**，alapi 按这个头判爬虫直接回 `code=429`；非 2xx / 空体 / 大小上限 / 传输失败归一成 `FetchError`；调用点只用 `fetch_text` / `fetch_json` / `fetch_bytes` / `send` / `send_raw`（后者**不过**状态码闸门，只给「状态码不重要、只要响应头」的 delta 握手预热用），**不要在插件里自建 `reqwest::Client`，也不要再逐个手写 `User-Agent`**；刻意覆盖 UA 的只有 `delta`（kkrb 按 UA 拦）与 `bili` 的搜索/匿名 Cookie 请求（B 站搜索风控不稳定）） |
| 插件配置 | 各插件自带 `XxxConfig`（如 `DailyConfig`），由 `PluginsConfig` 汇总传入 `register` |
| 富媒体分片上传 / 秒传缓存 | `crates/qqbot-media/src/uploader.rs` |
| 渲染服务、模板、词云布局 | `crates/qqbot-render/src/`。**卡片一律走 `Card`**（`card.rs`：几何常量 + 自动选 `card.svg` / `sections.svg` / `lines.svg`），插件面只有 `Reply::card`；通用的按名渲染 `RenderService::render_template` 留给 self-test 与未来模板。模板在 `templates/`，新增要加进 `BUILTIN_TEMPLATES`。**SVG 模板必须转义**（`&` 不转义会让 XML 解析失败，整张卡片渲染不出来）。长文卡（`lines.svg`：`.paragraph()` 自动折行 + `.note()` 灰底框）的 y 坐标由 `card.rs` 算好写进数据（`lines[].y` / `note.lines[].y`），**模板不重算几何**；折行用字宽估算（`wrap_text`，中文 1.0 / ASCII 0.55），因为高度要能在测试里断言，真实字宽会让同一份数据在不同机器上折出不同行数。`MAX_DIMENSION = 4096` 限的是**输出像素**，长文卡倍率由 `Card::fit_scale` 在 `2.0 / 1.5 / 1.0` 三档里自适应（30 行早报在 2.0 下会 `BadSize`） |
| 存储 schema / 读写线程 / 保留期 | `crates/qqbot-store/src/` |
| 配置项与环境变量 | `src/config.rs`（新增键要同步 `config.example.toml`） |
| 装配（服务栈：存储 / 资源库 / 插件 / 分发器） | `src/assembly.rs`。产品（`assemble`）与 e2e（`assemble_with`）**共用这一份** —— 不要再在别处拼一遍装配 |
| CLI、网关连接与事件主循环 | `src/main.rs` 负责模式与连接，`src/runtime.rs` 负责接收、派发、统计和退出（e2e 直接喂 `Dispatcher`） |

配置优先级：**环境变量 > `config.toml` > 内置默认值**。
`config.toml` 已 gitignore，模板是 `config.example.toml`；`QQBOT_CONFIG` 可指定路径。
配置解析是**纯函数**（`Config::resolve(env, file)`，见 `src/config.rs`）：
edition 2024 起 `env::set_var` 是 unsafe，而本 workspace 禁 unsafe，
所以**必须注入环境变量才能测试** —— 不要在 `resolve` 里直接读 `std::env`。
`discover(env, cwd)` 同理：`cwd` 也是参数，`Config::load` 里只取一次
`std::env::current_dir()` 传下去（否则「查找顺序」没有测试面）。
日志级别（`RUST_LOG` > `config.toml` > 默认值）同样在 `resolve` 里算完，
连**来源名**一起带出；`init_tracing` 只做校验与回退，不再自己读 `RUST_LOG`。

---

## 8. 文档同步义务

代码改了，对应文档必须一起改 —— 否则宁可不动文档，也别留下过期的说法：

| 改了什么 | 同步哪里 |
|---|---|
| 协议行为 / 端点 / 频控 | `docs/qq-bot-api-v2-protocol.md`（端点表在 §11，约束要点在 §12） |
| Markdown 消息排版 | `docs/qq-bot-api-v2-protocol.md` §13（官方语法：图片必须公网 URL、分割线用 `***`、群聊只有 `qqbot-cmd-input` 可点） |
| 测试数量、命令、部署要求 | `README.md` |
| actor 边界、硬性禁令、命令清单 | 本文件自身 |
| 新增接口 | 协议文档 §11 表格 + `client.rs` + 类型模块 + `lib.rs` re-export |

---

## 9. 完成前的自检清单

声称「做完了」之前，逐条确认：

- [ ] `cargo clippy --workspace --all-targets` **退出码 0**，零警告
- [ ] `cargo test --workspace` 全绿，**退出码 0**（不是「过滤后的输出里没有 failed」）
- [ ] 涉及运行时行为的改动，在**真实环境**验证过（机器人实例 + 群消息），而不只是单测
- [ ] 新增协议类型有对应的 serde / 构造器单测
- [ ] 相关文档已同步（见第 8 节）
- [ ] `git status` 干净，且**没有**凭据、`data/`、`docs/samples/`
- [ ] **没有**运行过 `cargo fmt`
- [ ] 没有留下第二个机器人实例在跑
