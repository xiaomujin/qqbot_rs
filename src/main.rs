//! QQ 机器人（官方 API v2）。
//!
//! 运行模式：
//! - `cargo run`（默认）   连接网关并开始服务
//! - `cargo run -- check`  只校验凭据与网关信息，不建立长连接
//! - `cargo run -- self-test` 离线渲染自检（不需要网络，不需要凭据）
//!
//! 服务栈的装配在 `qqbot::assembly`（lib target）：产品与 e2e 走同一条路，
//! 这里只剩 CLI、日志、网关与事件主循环。

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use qqbot_api::ApiClient;
use qqbot_gateway::{spawn_gateway, GatewayConfig};
use qqbot_render::{build_wordcloud_svg, Card, RenderConfig, RenderService, WordItem};
use tracing_subscriber::EnvFilter;

use qqbot::{assemble, App, Config};

/// 高并发场景下 mimalloc 明显优于系统分配器。
#[global_allocator]
static ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[tokio::main]
async fn main() -> Result<()> {
    let mode = std::env::args().nth(1).unwrap_or_else(|| "run".to_string());

    match mode.as_str() {
        // 离线自检**不读配置**：没有 config.toml、没有任何凭据也必须能跑。
        "self-test" | "--self-test" => {
            init_tracing("self-test", "debug");
            self_test().await
        }
        "help" | "--help" | "-h" => {
            println!("用法: qqbot [run|check|self-test]");
            Ok(())
        }
        // 其余两种模式都要先读配置，见 `boot()`。
        "check" | "--check" => check(boot()?).await,
        other => {
            if other != "run" {
                eprintln!("未知模式 {other:?}，回退到 run");
            }
            run(boot()?).await
        }
    }
}

/// 读配置 → 按配置里的级别初始化日志 → 记录配置来源。
///
/// `run` 与 `check` 共用，避免两条路径各自漂移。
/// 顺序不能反：日志级别本身来自配置，所以 `init_tracing` 必须排在 `load` 之后。
fn boot() -> Result<Config> {
    let cfg = Config::load()?;
    init_tracing(cfg.log_level_source, &cfg.log_level);
    tracing::info!(sources = %cfg.sources, "配置已加载");
    Ok(cfg)
}

/// 初始化日志。
///
/// `value` 与它的 `source` 都由 `Config::resolve` 算好传进来
/// （优先级 `RUST_LOG` > `config.toml` > 默认值），这里**不再读进程环境** ——
/// 否则同一个优先级会有两份实现，而真正生效的那份没有单测。
///
/// 非法指令**不静默生效**：回退到 info，并往 stderr 说清楚是哪个来源的值坏了。
fn init_tracing(source: &str, value: &str) {
    let filter = EnvFilter::try_new(value).unwrap_or_else(|err| {
        eprintln!("{source}={value:?} 不是合法的日志指令（{err}），回退到 info");
        EnvFilter::new("info")
    });
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .init();
}

/// 离线渲染自检：验证 resvg 链路、中文字体与缓存是否正常。
async fn self_test() -> Result<()> {
    let out_dir = std::path::Path::new("target/selftest");
    std::fs::create_dir_all(out_dir)?;

    let started = Instant::now();
    // 自检是**诊断工具**，不是生产路径，所以超时给得很宽。
    //
    // 默认的 5 秒是照 release 的预算定的（词云 88ms），而 debug 下词云要
    // 2.7 秒左右 —— 只有 1.8 倍余量。机器稍微忙一点（比如机器人正在跑）
    // 就会超时，于是自检报「渲染超时」，看起来像代码坏了，其实只是慢。
    //
    // 放宽之后，自检失败就真的意味着「渲染不出来」而不是「机器忙」。
    let render = RenderService::new(RenderConfig {
        timeout: std::time::Duration::from_secs(120),
        ..RenderConfig::default()
    });
    println!("渲染服务就绪（初始化 {:?}）", started.elapsed());

    // ---- 1) 内置模板 ----
    //
    // 逐个渲染**所有**内置模板，而不是只渲染 card.svg ——
    // 否则新增一个模板而它语法有错时，自检照样「通过」，
    // 一直到线上第一次用到它才炸。
    //
    // 数据里刻意带 `&` 与 `<>`：SVG 不转义会让 XML 解析失败，
    // 而那是整张卡片渲染不出来、错误信息还看不出原因的一类 bug。
    let data = serde_json::json!({
        "title": "自检 · 模板渲染",
        "rows": [
            // 带 `section` 的行在 sections.svg 里当小标题渲染 ——
            // 自检数据里留一条，否则那个分支永远没被看过。
            {"section": true, "label": "分段标题"},
            {"label": "外部依赖", "value": "无 Chromium / 无 Node"},
            {"label": "转义自检", "value": "A&B <ok>"},
            {"label": "输出倍率", "value": "2.0x"}
        ],
        "body": "转义自检：A&B <ok>",
        "body_lines": ["转义自检：A&B <ok>", "第二行"],
        "width": 720,
        "height": 400
    });
    for (name, _) in qqbot_render::BUILTIN_TEMPLATES {
        let t0 = Instant::now();
        let out = render
            .render_template(name, data.clone())
            .await
            .with_context(|| format!("模板 {name} 渲染失败"))?;
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        let file = out_dir.join(name.replace(".svg", ".png"));
        std::fs::write(&file, &out.png)?;
        println!(
            "✓ {name}  {}x{}  {} 字节  {:.1}ms",
            out.width,
            out.height,
            out.png.len(),
            ms
        );
    }

    // ---- 2) Card：几何由渲染层算 ----    //
    // 上面那轮给三个模板喂的是**同一份写死 height: 400 的数据** ——
    // 它验证的是模板引擎与转义，但永远发现不了「高度算错」：
    // 算错只会让页脚压住最后一行，渲染照样成功。
    //
    // 这一轮走插件实际用的那条路（`Card` → `render_card`），
    // 并把算出来的 height 与渲染出来的像素尺寸一起打出来对照。
    // 2 个 Item 行 + 1 个 Section 行 → 156 + 3*48 + 40 = 340。
    let card = Card::new("自检 · Card")
        .row("外部依赖", "无 Chromium / 无 Node")
        .row("转义自检", "A&B <ok>")
        .section("分段标题");
    let t_card = Instant::now();
    let card_img = render.render_card(&card).await.context("Card 渲染失败")?;
    let card_ms = t_card.elapsed().as_secs_f64() * 1000.0;
    std::fs::write(out_dir.join("card-from-Card.png"), &card_img.png)?;
    println!(
        "✓ card-from-Card  模板={}  算出 height={}  渲染 {}x{}  {} 字节  {:.1}ms",
        card.template(),
        card.height(),
        card_img.width,
        card_img.height,
        card_img.png.len(),
        card_ms
    );

    // ---- 2b) 长文卡：折行 + 倍率自适应 ----
    //
    // 早报在图床挂掉时走这条路（`daily::build_card`）。这里用一条 15 条的
    // fixture 把它跑一遍：折行、注释框高度、倍率降档这三件事**算错也渲染成功**，
    // 只能靠真渲染一张出来目视（产物在 target/selftest/lines-*.png）。
    let longform = {
        let mut card = Card::new("每日60秒读懂世界")
            .subtitle("星期二")
            .stamp("2026年11月17日");
        // 15 条、长短不一：短的一条只占一行，长的一条要折三行 ——
        // 真实早报就是这个形状，折行只测「等长句」是测不出事的。
        let items = [
            "1、海关总署：18日起实施防止埃博拉病毒病传入措施，有效期一年；世卫组织通报，刚果（金）5月15日以来累计确诊11042例、死亡5387例",
            "2、国家统计局：10月一线城市二手住宅价格环比上涨0.2%，新建商品住宅环比由涨转平",
            "3、国家卫健委等四部门：中小学、幼儿园将聘任由医疗机构派出的健康副校（园）长，任期3年",
            "4、河北滦南县胡各庄镇一座耗资800余万元的污水处理厂建成4年未启用，厂区内种白菜玉米",
            "5、陕西兴平牵手希望小学被指打着招收残障儿童旗号卖惨骗捐，校长及多名亲属涉嫌诈骗已被批捕",
            "6、西藏自治区人大常委会原副主任王峻被控任职期间为他人谋利并收受巨额财物",
            "7、山东平邑县一名13岁少年被控将5岁邻居推入水中溺亡，当地法院将于23日一审开庭",
            "8、前国乒选手方博15日代表哈萨克斯坦在WTT伊斯坦布尔站男单决赛中4比1获胜",
            "9、科创板日报：DeepSeek已对App和网页版长对话限额使用",
            "10、国家外汇管理局：10月银行结汇2702亿美元、售汇2152亿美元，顺差550亿美元",
            "11、外媒：乌克兰16日以无人机袭击连接俄罗斯与克里米亚的刻赤大桥，交通一度中断",
            "12、泰国普吉府芭东一商业楼16日凌晨起火，已致11人遇难、16人受伤",
            "13、美媒：美军“罗斯福”号航母15日抵达中东，该区域已同时部署3个航母打击群",
            "14、外媒：爱沙尼亚宣布将自12月1日起关闭与俄罗斯的所有边境口岸",
            "15、日媒：日本超级计算机“富岳”运行系统16日遭外部非法访问，用户信息可能已经外泄",
        ];
        for item in items {
            card = card.paragraph(item);
        }
        card.note("【微语】有人记得你的喜好，有人愿意听你说话，这些细小的在意，都是生活里的光。")
    };
    let t_lines = Instant::now();
    let lines_img = render.render_card(&longform).await.context("长文卡渲染失败")?;
    let lines_ms = t_lines.elapsed().as_secs_f64() * 1000.0;
    std::fs::write(out_dir.join("lines-from-Card.png"), &lines_img.png)?;
    println!(
        "✓ lines-from-Card  模板={}  算出 height={}  倍率={}  渲染 {}x{}  {} 字节  {:.1}ms",
        longform.template(),
        longform.height(),
        longform.fit_scale(2.0),
        lines_img.width,
        lines_img.height,
        lines_img.png.len(),
        lines_ms
    );

    // ---- 3) 词云（算法布局，非模板） ----
    // 刻意用长尾分布：字号按 sqrt(词频) 缩放、透明度同维度，
    // 线性映射会让尾部词全部挤在最小字号上。
    let words = vec![
        WordItem::new("签到", 100),
        WordItem::new("词云", 55),
        WordItem::new("骰子", 30),
        WordItem::new("机器人", 18),
        WordItem::new("渲染", 10),
        WordItem::new("性能", 6),
        WordItem::new("rust", 4),
        WordItem::new("异步", 3),
        WordItem::new("actor", 2),
        WordItem::new("缓存", 1),
    ];
    let svg = build_wordcloud_svg(&words, 900, 640, "自检 · 词云");
    let t1 = Instant::now();
    let cloud = render.render_svg(svg).await.context("词云渲染失败")?;
    let cloud_ms = t1.elapsed().as_secs_f64() * 1000.0;
    std::fs::write(out_dir.join("wordcloud.png"), &cloud.png)?;
    println!(
        "✓ wordcloud  {}x{}  {} 字节  {:.1}ms",
        cloud.width,
        cloud.height,
        cloud.png.len(),
        cloud_ms
    );

    // ---- 4) 缓存命中 ----
    let t2 = Instant::now();
    let _ = render
        .render_template(
            "card.svg",
            serde_json::json!({
                "title": "自检 · 模板渲染",
                "rows": [
                    {"label": "渲染后端", "value": "resvg (纯 Rust)"},
                    {"label": "外部依赖", "value": "无 Chromium / 无 Node"},
                    {"label": "中文字体", "value": "系统字体"},
                    {"label": "输出倍率", "value": "2.0x"}
                ],
                "width": 720,
                "height": 340
            }),
        )
        .await?;
    println!("✓ 缓存命中   二次渲染 {:?}", t2.elapsed());

    let stats = render.stats();
    println!("渲染统计: {stats:?}");
    println!("产物目录: {}", out_dir.display());
    Ok(())
}

/// 只校验凭据，不建立长连接。
async fn check(cfg: Config) -> Result<()> {
    println!("AppID = {}（密钥长度 {}）", cfg.app_id, cfg.client_secret.len());

    let api = ApiClient::new(cfg.api_config())?;
    let token = api.token().await.context("获取 access_token 失败")?;
    println!("✓ access_token 获取成功（长度 {}）", token.len());

    let info = api.gateway().await.context("获取网关信息失败")?;
    println!(
        "✓ 网关地址 = {}，建议分片 = {}，剩余 session 额度 = {:?}",
        info.url,
        info.shards,
        info.session_start_limit.as_ref().map(|s| s.remaining)
    );
    Ok(())
}

/// 正常服务模式。
async fn run(cfg: Config) -> Result<()> {
    // 装配（含存储降级、资源库、`spawn_sweeper`）全在 `assemble` 里 ——
    // 产品与 e2e 走同一条路，这里只剩网关与事件循环。
    // services / store / resources 由 dispatcher 持有，这里只多要一个 api：
    // 网关用它（与 Services 内部是同一个 client，克隆共享 token 缓存）。
    let App {
        dispatcher,
        route_count,
        api,
        ..
    } = assemble(&cfg).await?;

    tracing::info!(
        app_id = %cfg.app_id,
        routes = route_count,
        session_shards = cfg.session_shards,
        "启动中"
    );

    let gateway = spawn_gateway(
        api,
        GatewayConfig {
            intents: cfg.intents,
            shards: cfg.shards,
            event_buffer: cfg.event_buffer,
            url_override: cfg.gateway_url.clone(),
        },
    )
    .await
    .context("建立网关连接失败")?;

    let mut gateway = gateway;
    tracing::info!(shards = gateway.shard_count(), "网关已连接，开始接收事件");

    // ⚠️ 事件处理必须**派生**出去，不能在 select 分支里直接 await：
    // 否则主循环要等 handle() 完全返回才去 poll gateway.recv()，
    // dispatch 里的 Semaphore(concurrency) 永远只能拿到 1 个许可，
    // 一条慢命令（如词云）会阻塞所有消息处理，还会把网关事件挤到丢弃。
    let mut inflight = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("收到退出信号");
                break;
            }
            event = gateway.recv() => {
                match event {
                    Some(event) => {
                        let dispatcher = Arc::clone(&dispatcher);
                        inflight.spawn(async move { dispatcher.handle(event).await });
                    }
                    None => {
                        tracing::warn!("事件通道已关闭");
                        break;
                    }
                }
            }
            // 回收已完成的任务，避免 JoinSet 无界增长。
            Some(_) = inflight.join_next(), if !inflight.is_empty() => {}
        }
    }

    // 给在途事件一个收尾窗口；超时则强制取消，不为了几个慢插件卡住退出。
    if tokio::time::timeout(Duration::from_secs(10), async {
        while inflight.join_next().await.is_some() {}
    })
    .await
    .is_err()
    {
        tracing::warn!(inflight = inflight.len(), "在途事件未在 10s 内处理完，强制退出");
        inflight.shutdown().await;
    }

    gateway.shutdown().await;
    tracing::info!("已退出");
    Ok(())
}
