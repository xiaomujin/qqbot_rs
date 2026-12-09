//! 插件共用的 HTTP 客户端。
//!
//! 集中在一处，是为了让「所有对外请求必须有超时」**结构性地**成立 ——
//! 无超时的 `await` 是缺陷而不是风格问题，但它很容易在新插件里被忘掉。
//!
//! 它同时是插件**唯一**的对外 HTTP 入口：UA、非 2xx、空体、大小上限与
//! 传输层失败都收在内部，各插件只保留自己的语义前缀（`下载失败：` /
//! `查询失败：` …）。收益是双份的 —— 新插件不必各自复制一遍状态码判断，
//! 而这四类失败终于有进程内测试可打（见本文件 `tests`：本机回环服务器，
//! 不依赖外网）。

use std::time::Duration;

use serde::de::DeserializeOwned;

/// 插件对外请求的统一超时。
///
/// 比纯 API 调用宽松：日报这类功能要把整张图片下载下来。
pub const TIMEOUT: Duration = Duration::from_secs(20);

/// 批量数据下载的超时。
///
/// 塔科夫那份 `regular/items` 实测 **17.3 MB / 18 秒**（gzip 后传输、解压 17 MB），
/// 用 20 秒的交互超时等于每次刷新都在赌网络。它又是后台任务、不占用户的等待预算，
/// 所以给它一个宽松到「只有真挂了才会超」的值。
pub const BULK_TIMEOUT: Duration = Duration::from_secs(300);

/// 插件对外请求的统一 UA。
///
/// 由 [`build_client`] 装在 client 上，所以所有请求都自动携带 ——
/// 调用点**不要**再逐个手写 `.header("User-Agent", …)`：漏一处就会被上游按
/// 默认 UA 拦掉（tarkov 状态站就按 UA 拦）。
pub const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) qqbot-rs";

/// 图片 / 附件的默认大小上限（32 MiB）。
///
/// 实测常见图 2.3MB，留足余量但挡住异常大文件。原来这个数字在 `ba.rs` 与
/// `caption.rs` 各写了一遍、语义完全相同，所以收在这里。
pub const DEFAULT_IMAGE_MAX_BYTES: usize = 32 * 1024 * 1024;

/// 插件对外 HTTP 的失败原因。
///
/// `Display` 就是给用户看的那句话（各插件在它前面再拼自己的语义前缀），
/// 所以文案是契约的一部分：改它会改变用户可见行为。
///
/// 这条契约里还有一条硬规定：**文案绝不带 URL**。插件的地址经常把 token
/// 放在 query 上（日报就是 `…&format=json&token=…`），而这句话会原样发进群。
/// 2026-12 线上真的出现过
/// `日报获取失败：请求失败：error sending request for url (…&token=…)` ——
/// token 跟着故障提示进了群。所以本文件在**构造**错误时就 [`strip_url`]，
/// 并且只把中文原因交给用户。
#[derive(Debug, thiserror::Error)]
pub enum FetchError {
    /// 传输层失败：连不上、超时、TLS 握手失败等。
    ///
    /// 内层已摘掉 URL（见 [`strip_url`]），`Display` 只给中文原因。
    #[error("请求失败：{}", cause_label(.0))]
    Request(reqwest::Error),
    /// 上游返回非 2xx。把上游状态码丢给用户没有意义，只报数字。
    #[error("返回 HTTP {0}")]
    Status(u16),
    /// 响应体读取失败（连接中途断开、gzip 解码失败等）。
    ///
    /// 同样已摘掉 URL；`is_timeout()` 这类判断在调用点照旧可用。
    #[error("读取响应失败：{}", cause_label(.0))]
    Body(reqwest::Error),
    /// 下载到 0 字节。图片插件必须挡住它，否则会发一张空图。
    #[error("下载内容为空")]
    Empty,
    /// 下载内容超过调用方给的 limit。
    ///
    /// `size` 是「已读到的字节数」**或**上游声明的 `Content-Length` —— 声明长度超限时
    /// 一个字节都不读就报错，所以它可能大于实际收到的内容。
    #[error("下载内容过大：{size} 字节，上限 {limit} 字节")]
    TooLarge { size: usize, limit: usize },
    /// 响应读到了、但反序列化失败。
    ///
    /// 不能并进 [`FetchError::Empty`]：上游改了字段名是最需要被诊断出来的一类
    /// 故障，伪装成「下载内容为空」会让人往网络方向查。
    #[error("响应内容无法解析：{0}")]
    Parse(#[from] serde_json::Error),
}

/// 摘掉 reqwest 错误里附带的 URL。
///
/// reqwest 的 `Display` **和 `Debug`** 都会把完整请求地址拼进去
/// （`error sending request for url (…)`），而 `Debug` 还会出现在日志与
/// panic 消息里。插件地址常把 token 放在 query 上，所以两者都不能留。
///
/// `without_url()` 只清地址、不动 `kind` 与 `source`，因此调用点的
/// `is_timeout()` / `is_connect()` 判断照旧可用。
fn strip_url(err: reqwest::Error) -> reqwest::Error {
    err.without_url()
}

/// 传输层失败的**中文**原因。
///
/// reqwest 自己那句话是英文类别 + URL，摘掉 URL 后只剩
/// `error sending request`，群里看不懂、日志里也分不清是超时还是连不上。
/// 判定交给 reqwest，这里只负责措辞。
fn cause_label(err: &reqwest::Error) -> &'static str {
    if err.is_timeout() {
        "超时"
    } else if err.is_dns() {
        "域名解析失败"
    } else if err.is_connect() {
        "无法连接"
    } else if err.is_decode() {
        "响应解码失败"
    } else if err.is_body() {
        "响应体传输中断"
    } else {
        "传输错误"
    }
}

/// 构建插件共享的 HTTP 客户端。
///
/// feature 里那个 `gzip` 不是省流量，而是**正确性**：
/// reqwest 默认不发 `Accept-Encoding`，等于声明「我不接受压缩」——
/// 2026-11 实测，alapi（日报的上游）会把这个特征当成爬虫，直接回
/// `{"code":429,"message":"请求次数过多，请稍后再试"}`，而且**每次**都回，
/// 与真实频率限制无关。同一个 token、同一个 IP，只把 `Accept-Encoding`
/// 换成 `gzip, deflate` 就能稳定 200 —— 当时日报「一直提示 429」就是栽在这里。
/// 打开这个 feature 后 reqwest 会自动带上该请求头并透明解压，调用点无感。
///
/// # Errors
///
/// TLS 后端初始化失败时返回错误。这是启动期的一次性失败，
/// 应当让进程直接起不来，而不是留一个「每次请求才报错」的机器人。
pub fn build_client() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder().timeout(TIMEOUT).user_agent(USER_AGENT).build()
}

/// 建一个**批量下载**专用的客户端（超时 [`BULK_TIMEOUT`]，其余同上）。
///
/// 单独一个 client 而不是给共享的那个调大超时：交互命令（查任务、B 站解析）
/// 必须继续用 20 秒快速失败 —— 一个卡住的上游不该让用户干等五分钟。
pub fn build_bulk_client() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder().timeout(BULK_TIMEOUT).user_agent(USER_AGENT).build()
}

/// 发送请求，**只把传输失败**归一成 [`FetchError::Request`]，不看状态码。
///
/// 给「状态码不重要、只要响应头」的调用点用：`delta` 的握手预热只为了拿
/// `Set-Cookie`，而站点在 403 / 302 上照样会下发会话标记 —— 状态码闸门会把整段
/// 握手掐掉，反而更脆。要按状态码判成败的调用点用 [`send`]。
///
/// # Errors
///
/// - [`FetchError::Request`]：请求没发出去或中途失败。
pub async fn send_raw(req: reqwest::RequestBuilder) -> Result<reqwest::Response, FetchError> {
    req.send().await.map_err(|err| FetchError::Request(strip_url(err)))
}

/// 发送请求，并把「传输失败」与「非 2xx」归一成 [`FetchError`]。
///
/// 需要原始 [`reqwest::Response`] 且**要按状态码判成败**的调用点走这里：
/// `bili::resolve_short` 要拿重定向后的 `res.url()`。其余调用点用
/// [`fetch_text`] / [`fetch_json`] / [`fetch_bytes`]；
/// 只要响应头、不在意状态码的用 [`send_raw`]。
///
/// # Errors
///
/// - [`FetchError::Request`]：请求没发出去或中途失败；
/// - [`FetchError::Status`]：上游返回非 2xx（3xx 也算 —— client 默认跟重定向，
///   只有跟不动或超过上限时才会以 3xx 出现在这里）。
pub async fn send(req: reqwest::RequestBuilder) -> Result<reqwest::Response, FetchError> {
    let res = send_raw(req).await?;
    let status = res.status();
    if !status.is_success() {
        return Err(FetchError::Status(status.as_u16()));
    }
    Ok(res)
}

/// GET 一个地址并读成文本。
///
/// # Errors
///
/// 见 [`send`]，外加 [`FetchError::Body`]（读响应体失败）。
pub async fn fetch_text(client: &reqwest::Client, url: &str) -> Result<String, FetchError> {
    let res = send(client.get(url)).await?;
    res.text().await.map_err(|err| FetchError::Body(strip_url(err)))
}

/// GET 一个地址并把 JSON 反序列化成 `T`。
///
/// # Errors
///
/// 见 [`fetch_text`]，外加 [`FetchError::Parse`]（响应读到了但不是合法 JSON，
/// 或者结构与 `T` 对不上）。
pub async fn fetch_json<T: DeserializeOwned>(
    client: &reqwest::Client,
    url: &str,
) -> Result<T, FetchError> {
    let body = fetch_text(client, url).await?;
    Ok(serde_json::from_str(&body)?)
}

/// GET 一个地址并读成字节，带空体与大小上限守卫。
///
/// `limit` 由调用方给：资源收录的预检用的是附件**声明**的大小，那只有调用方
/// 知道；下载后的兜底检查才在这里。
///
/// # Errors
///
/// 见 [`send`]，外加 [`FetchError::Body`]、[`FetchError::Empty`]、
/// [`FetchError::TooLarge`]。
pub async fn fetch_bytes(
    client: &reqwest::Client,
    url: &str,
    limit: usize,
) -> Result<Vec<u8>, FetchError> {
    let mut res = send(client.get(url)).await?;

    // 先看**声明**的长度：上游声明 500 MB 时，下面那条流式累计要读满 limit 才报错，
    // 而这里一个字节都不读。gzip 时这里是压缩后的长度，所以它只是提前退出，
    // 真正的判定仍然靠下面的累计 —— 两者都要。
    if let Some(len) = res.content_length()
        && len > limit as u64
    {
        return Err(FetchError::TooLarge { size: usize::try_from(len).unwrap_or(usize::MAX), limit });
    }

    // 边读边数，而不是把整个响应体先吃进内存再判上限 ——
    // 后者对「声明长度不实」的上游毫无防御，几百 MB 会直接进内存。
    let mut buf: Vec<u8> = Vec::with_capacity(
        usize::try_from(res.content_length().unwrap_or(0).min(limit as u64)).unwrap_or(0),
    );
    while let Some(chunk) = res.chunk().await.map_err(|err| FetchError::Body(strip_url(err)))? {
        let size = buf.len() + chunk.len();
        if size > limit {
            return Err(FetchError::TooLarge { size, limit });
        }
        buf.extend_from_slice(&chunk);
    }
    if buf.is_empty() {
        return Err(FetchError::Empty);
    }
    Ok(buf)
}

#[cfg(test)]
mod tests {
    //! 传输层从零覆盖变成有覆盖。
    //!
    //! 全部打**本机回环**：起一个只回一次响应的最小 TCP 服务器，
    //! 因此不需要外网、不需要新依赖，也不会偶发失败。

    use std::time::Duration;

    use serde::Deserialize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    /// 拼一个固定响应的原始 HTTP 报文。
    fn response(status: &str, headers: &[(&str, &str)], body: &str) -> Vec<u8> {
        let mut raw = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\n", body.len());
        for (name, value) in headers {
            raw.push_str(&format!("{name}: {value}\r\n"));
        }
        raw.push_str("\r\n");
        raw.push_str(body);
        raw.into_bytes()
    }

    /// 起一个回环服务器，接受**一次**连接，把 `reply` 发回去。
    ///
    /// 返回 `(base_url, handle)`：handle 用 `await` 收尾，`expect` 一下才能
    /// 让闭包里的断言失败冒出来（spawn 出去的 panic 不会自己传播）。
    async fn one_shot(
        reply: impl FnOnce(&str) -> Vec<u8> + Send + 'static,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("绑定回环端口");
        let addr = listener.local_addr().expect("取本地地址");
        let handle = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("接受连接");
            // 读请求头：读到空行就够了，测试里没有请求体。
            let mut head = Vec::new();
            let mut buf = [0u8; 1024];
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                match tokio::time::timeout(Duration::from_secs(5), socket.read(&mut buf)).await {
                    Ok(Ok(0)) | Err(_) => break,
                    Ok(Ok(n)) => head.extend_from_slice(&buf[..n]),
                    Ok(Err(err)) => panic!("读请求失败：{err}"),
                }
            }
            let text = String::from_utf8_lossy(&head).into_owned();
            socket.write_all(&reply(&text)).await.expect("写响应");
            socket.flush().await.expect("刷响应");
        });
        (format!("http://{addr}"), handle)
    }

    /// 只回一个固定响应的地址。
    async fn serve(status: &str, body: &str) -> (String, tokio::task::JoinHandle<()>) {
        let status = status.to_string();
        let body = body.to_string();
        one_shot(move |_| response(&status, &[], &body)).await
    }

    fn client() -> reqwest::Client {
        build_client().expect("构建测试客户端")
    }

    #[test]
    fn error_display_is_the_user_facing_sentence() {
        // 文案是契约：各插件在它前面拼自己的语义前缀，所以形状必须固定。
        assert_eq!(FetchError::Status(404).to_string(), "返回 HTTP 404");
        assert_eq!(FetchError::Empty.to_string(), "下载内容为空");
        assert_eq!(
            FetchError::TooLarge { size: 40, limit: 32 }.to_string(),
            "下载内容过大：40 字节，上限 32 字节"
        );
        let parse = FetchError::from(serde_json::from_str::<i32>("不是 JSON").unwrap_err());
        assert!(parse.to_string().starts_with("响应内容无法解析："), "{parse}");
    }

    #[tokio::test]
    async fn non_success_status_is_a_status_error() {
        let (url, handle) = serve("404 Not Found", "没有这个页面").await;
        let err = fetch_text(&client(), &url).await.expect_err("404 必须报错");
        assert!(matches!(err, FetchError::Status(404)), "{err:?}");
        assert_eq!(err.to_string(), "返回 HTTP 404");
        handle.await.expect("mock 服务器任务不应 panic");
    }

    #[tokio::test]
    async fn transport_failure_is_a_request_error() {
        // 1 号端口不会有服务在听，连接会被立刻拒绝 —— 不依赖外网也能稳定复现。
        let err = fetch_text(&client(), "http://127.0.0.1:1")
            .await
            .expect_err("连不上必须报错");
        assert!(matches!(err, FetchError::Request(_)), "{err:?}");
        assert!(err.to_string().starts_with("请求失败："), "{err}");
    }

    /// 传输层失败**绝不能带出 URL** —— 它会被原样发进群。
    ///
    /// 2026-12 线上收到的原话就是
    /// `日报获取失败：请求失败：error sending request for url (…&token=…)`。
    /// 地址里塞一个「token」，这条盯住 `Display` 与 `Debug` 都不许把它带出来。
    #[tokio::test]
    async fn transport_error_never_carries_the_url() {
        let err = fetch_text(&client(), "http://127.0.0.1:1/api/zaobao?format=json&token=S3CRET")
            .await
            .expect_err("连不上必须报错");
        let text = err.to_string();
        assert!(!text.contains("S3CRET"), "错误文案不能带 token：{text}");
        assert!(!text.contains("http"), "错误文案不能带 URL：{text}");
        assert!(!format!("{err:?}").contains("S3CRET"), "Debug 也不能带 token：{err:?}");
        // 摘掉 URL 之后不能只剩一句英文：原因要说中文，群里才看得懂。
        assert!(text.starts_with("请求失败："), "{text}");
        assert!(text.contains("无法连接"), "连接被拒应当说「无法连接」：{text}");
    }

    /// 超时与「连不上」要能分开：两者对用户和排障都不是一回事。
    ///
    /// 起一个**只 accept、不回话**的服务器，配一个 100ms 的短超时。
    #[tokio::test]
    async fn a_timeout_is_reported_as_a_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("绑定回环端口");
        let addr = listener.local_addr().expect("取本地地址");
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.expect("接受连接");
            // 什么都不回，握着连接等到测试结束（下面 abort）。
            tokio::time::sleep(Duration::from_secs(30)).await;
            drop(socket);
        });
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(100))
            .build()
            .expect("构建测试客户端");

        let err = fetch_text(&client, &format!("http://{addr}/api/zaobao?token=S3CRET"))
            .await
            .expect_err("不回话必须超时");
        assert!(matches!(err, FetchError::Request(_)), "{err:?}");
        let text = err.to_string();
        assert_eq!(text, "请求失败：超时", "超时文案是契约的一部分：{text}");
        assert!(!text.contains("S3CRET"), "超时也不能带 token：{text}");
        server.abort();
    }

    /// 读 body 中途断开同样不能带 URL，且要归到「读取响应失败」。
    #[tokio::test]
    async fn body_error_never_carries_the_url() {
        // 声明 100 字节、只给 5 字节就断：`text()` 必定报错。
        let (url, handle) = one_shot(|_| {
            b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nshort".to_vec()
        })
        .await;
        let err = fetch_text(&client(), &format!("{url}/x?token=S3CRET"))
            .await
            .expect_err("正文不完整必须报错");
        assert!(matches!(err, FetchError::Body(_)), "{err:?}");
        let text = err.to_string();
        assert!(text.starts_with("读取响应失败："), "{text}");
        assert!(!text.contains("S3CRET"), "读取失败也不能带 token：{text}");
        assert!(!text.contains("http"), "读取失败也不能带 URL：{text}");
        handle.await.expect("mock 服务器任务不应 panic");
    }

    #[tokio::test]
    async fn empty_body_is_an_empty_error() {
        let (url, handle) = serve("200 OK", "").await;
        let err = fetch_bytes(&client(), &url, 32)
            .await
            .expect_err("0 字节必须报错");
        assert!(matches!(err, FetchError::Empty), "{err:?}");
        assert_eq!(err.to_string(), "下载内容为空");
        handle.await.expect("mock 服务器任务不应 panic");
    }

    #[tokio::test]
    async fn body_over_limit_is_a_too_large_error() {
        let (url, handle) = serve("200 OK", "0123456789").await;
        let err = fetch_bytes(&client(), &url, 4)
            .await
            .expect_err("超过上限必须报错");
        match err {
            FetchError::TooLarge { size, limit } => {
                assert_eq!((size, limit), (10, 4));
            }
            other => panic!("应当是 TooLarge，实际 {other:?}"),
        }
        handle.await.expect("mock 服务器任务不应 panic");
    }

    #[tokio::test]
    async fn declared_length_over_limit_fails_before_reading_the_body() {
        // 只发响应头、不发正文，然后立刻关掉连接。
        // 「先读完再判上限」的实现会在这里报 Body（正文不完整）；
        // 提前看 Content-Length 才是 TooLarge —— 这正是本测试要固定住的差别。
        let (url, handle) = one_shot(|_| {
            b"HTTP/1.1 200 OK\r\nContent-Length: 999999\r\n\r\n".to_vec()
        })
        .await;
        let err = fetch_bytes(&client(), &url, 32).await.expect_err("声明超限必须报错");
        match err {
            FetchError::TooLarge { size, limit } => assert_eq!((size, limit), (999999, 32)),
            other => panic!("应当是 TooLarge，实际 {other:?}"),
        }
        handle.await.expect("mock 服务器任务不应 panic");
    }

    #[tokio::test]
    async fn text_body_comes_back_verbatim() {
        let (url, handle) = serve("200 OK", "更新于 2026-09-29").await;
        let body = fetch_text(&client(), &url).await.expect("应当读到正文");
        assert_eq!(body, "更新于 2026-09-29");
        handle.await.expect("mock 服务器任务不应 panic");
    }

    #[tokio::test]
    async fn json_body_deserializes() {
        #[derive(Debug, Deserialize, PartialEq)]
        struct Payload {
            code: i64,
            #[serde(default)]
            name: String,
        }
        let (url, handle) = serve("200 OK", r#"{"code":200,"name":"爱丽丝"}"#).await;
        let parsed: Payload = fetch_json(&client(), &url).await.expect("应当反序列化成功");
        assert_eq!(parsed, Payload { code: 200, name: "爱丽丝".to_string() });
        handle.await.expect("mock 服务器任务不应 panic");
    }

    #[tokio::test]
    async fn json_that_does_not_match_is_a_parse_error() {
        // 上游改了字段名 / 少了字段时，必须说「解析不了」，不能说「内容为空」——
        // 后者会把人往网络方向带。
        #[derive(Debug, Deserialize)]
        struct Payload {
            #[allow(dead_code)]
            name: String,
        }
        let (url, handle) = serve("200 OK", r#"{"code":200}"#).await;
        let err = fetch_json::<Payload>(&client(), &url).await.expect_err("缺字段必须报错");
        assert!(matches!(err, FetchError::Parse(_)), "{err:?}");
        assert!(err.to_string().starts_with("响应内容无法解析："), "{err}");
        handle.await.expect("mock 服务器任务不应 panic");
    }

    #[tokio::test]
    async fn bytes_under_limit_come_back() {
        let (url, handle) = serve("200 OK", "abcd").await;
        let bytes = fetch_bytes(&client(), &url, 4).await.expect("等于上限应当放行");
        assert_eq!(bytes, b"abcd");
        handle.await.expect("mock 服务器任务不应 panic");
    }

    #[tokio::test]
    async fn send_keeps_the_response_headers() {
        // delta 靠这条读 Set-Cookie，bili::resolve_short 靠 res.url() 拿重定向结果。
        let (url, handle) = one_shot(|_| {
            response("200 OK", &[("Set-Cookie", "PHPSESSID=abc; Path=/")], "ok")
        })
        .await;
        let res = send(client().get(&url)).await.expect("应当拿到响应");
        let cookie = res
            .headers()
            .get(reqwest::header::SET_COOKIE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        assert!(cookie.starts_with("PHPSESSID=abc"), "{cookie}");
        assert_eq!(res.text().await.expect("读正文"), "ok");
        handle.await.expect("mock 服务器任务不应 panic");
    }

    #[tokio::test]
    async fn send_raw_keeps_a_non_success_response() {
        // delta 的握手预热只为了拿 Set-Cookie：站点在 403 上照样下发会话标记，
        // 所以这一步不能被状态码闸门掐掉（这正是改造中一度丢掉的语义）。
        let (url, handle) = one_shot(|_| {
            response("403 Forbidden", &[("Set-Cookie", "PHPSESSID=xyz; Path=/")], "denied")
        })
        .await;
        let res = send_raw(client().get(&url)).await.expect("403 也必须拿到响应");
        assert_eq!(res.status().as_u16(), 403);
        let cookie = res
            .headers()
            .get(reqwest::header::SET_COOKIE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        assert!(cookie.starts_with("PHPSESSID=xyz"), "{cookie}");
        handle.await.expect("mock 服务器任务不应 panic");
    }

    #[tokio::test]
    async fn client_carries_the_shared_user_agent() {
        // UA 现在只装一次（在 client 上）。这条盯住「别再退回逐请求手写」。
        let (url, handle) = one_shot(|head| {
            let ua = head
                .lines()
                .find(|line| line.to_ascii_lowercase().starts_with("user-agent:"))
                .unwrap_or_default()
                .to_string();
            assert!(ua.contains(USER_AGENT), "请求里应当带上统一 UA：{ua}");
            response("200 OK", &[], "ok")
        })
        .await;
        let _ = fetch_text(&client(), &url).await.expect("应当读到正文");
        handle.await.expect("mock 服务器任务不应 panic");
    }
}