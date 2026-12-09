//! 把一份**本地**早报 JSON 渲染成卡片 PNG（不联网、不需要凭据）。
//!
//! ```text
//! cargo run -p qqbot-plugins --example daily_card -- <输入.json> <输出.png>
//! ```
//!
//! 存在的理由：`self-test` 里那张长文卡用的是写死的 fixture，而真实早报的
//! 折行形状（15 条长短句混排 + 微语框）只有拿当天真数据看一眼才知道对不对。
//! 上游 JSON 用 `Invoke-WebRequest` 之类存成文件后，走的是与线上**同一条**
//! 路径：`parse_report` → `build_card` → `RenderService::render_card`。
//!
//! 这是诊断工具，不是产品代码：渲染超时按 120 秒放宽（与 `self-test` 同一个
//! 理由 —— 失败应当意味着「渲染不出来」，而不是「机器忙」）。

use std::time::{Duration, Instant};

use qqbot_plugins::daily::{build_card, parse_report};
use qqbot_render::{RenderConfig, RenderService};

// current_thread：这个 crate 只开了 tokio 的 rt，没开 rt-multi-thread，而单张
// 卡片也吃不到多线程调度。
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let (Some(input), Some(output)) = (args.next(), args.next()) else {
        eprintln!("用法：daily_card <输入.json> <输出.png>");
        return Ok(());
    };

    let body = std::fs::read_to_string(&input)?;
    // `parse_report` 就是线上用的那个解析器 —— 这里失败说明上游形状变了，
    // 而不是这个工具有问题。`ApiFailure` 只带一句给用户看的话，没有实现
    // `Error`，所以手动展开。
    let report = parse_report(&body).map_err(|err| err.message)?;
    println!(
        "日期={:?} 条目={} 抬头={:?} 有图={}",
        report.date,
        report.news.len(),
        report.head_title,
        report.image_url.is_some()
    );

    let card = build_card(&report);
    println!(
        "模板={} 算出 height={} 倍率={}",
        card.template(),
        card.height(),
        card.fit_scale(2.0)
    );

    let render = RenderService::new(RenderConfig {
        timeout: Duration::from_secs(120),
        ..RenderConfig::default()
    });
    let started = Instant::now();
    let image = render.render_card(&card).await?;
    let elapsed = started.elapsed().as_secs_f64() * 1000.0;

    std::fs::write(&output, &image.png)?;
    println!(
        "✓ {}x{}  {} 字节  {:.1}ms  → {}",
        image.width,
        image.height,
        image.png.len(),
        elapsed,
        output
    );
    Ok(())
}
