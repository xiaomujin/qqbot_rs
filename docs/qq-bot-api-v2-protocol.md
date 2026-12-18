# QQ 官方 API v2 协议速查

> 来源：QQ 机器人官方文档 <https://bot.q.qq.com/wiki/develop/api-v2/>
> 抓取时间：文档标注最后更新 2026-09（部分页面 2026-07）
> 用途：实现 `qqbot-api` crate 时的对照清单

---

## 1. 基础信息

| 项 | 值 |
|---|---|
| OpenAPI 基址 | `https://api.bot.qq.com` |
| 取 token | `POST https://api.bot.qq.com/app/getAppAccessToken` |
| 鉴权头 | `Authorization: QQBot {ACCESS_TOKEN}` |
| Content-Type | `application/json; charset=utf-8` |
| 链路追踪 | 响应头 `X-Tps-trace-ID` / 响应体 `trace_id` |

### 1.1 获取 access_token

```bash
curl --location 'https://api.bot.qq.com/app/getAppAccessToken' \
  --header 'Content-Type: application/json' \
  --data '{ "appId": "APPID", "clientSecret": "CLIENTSECRET" }'
```

返回：

```json
{ "access_token": "ACCESS_TOKEN", "expires_in": "7200" }
```

**规则**：

- 有效期默认 7200s
- 有效期内重复获取返回**相同**值
- 距过期 **60s 内**获取会返回**新** token，旧 token 在 60s 内仍有效
- 失败时 **HTTP 仍为 200**，需看响应体 `code`

**错误码**：`100001` Too many requests；`100007` appid invalid；`100016` invalid appid or secret；`10004` 机器人不存在

---

## 2. 响应结构

成功：直接返回业务数据。

```json
{ "id": "ROBOT1.0_xxx", "timestamp": "2026-07-21T10:30:00+08:00" }
```

失败：

```json
{ "err_code": 40034005, "message": "回复消息msg_id已过期", "trace_id": "4a8a6156..." }
```

> ⚠️ **只依据 `err_code` 判断成败**，不要依据 `message`（内容会随时调整）。

### HTTP 状态码

| 值 | 含义 |
|---|---|
| 200 | 成功 |
| 204 | 成功，无包体（删除操作） |
| 201 / 202 | 异步操作成功，但仍返回 error body，需特殊处理 |
| 401 | 认证失败 |
| 404 | 未找到 API |
| 405 | Method 不允许 |
| 429 | 频率限制 |
| 500 / 504 | 处理失败 |

### 公共错误码

| 值 | 含义 |
|---|---|
| 10001 | UnknownAccount |
| 10003 | UnknownChannel |
| 10004 | UnknownGuild |
| 11251 / 11261 | ErrorWrongAppid |
| 11253 | ErrorCheckAppPrivilegeNotPass（未获接口权限） |
| 11254 | ErrorInterfaceForbidden（接口被封禁） |
| 11281 | ErrorCheckAdminFailed（系统错误，**最多重试一次**） |
| 11282 | ErrorCheckAdminNotPass（逻辑错误，提示用户授权） |
| 11252 | ErrorCheckAppPrivilegeFailed（系统错误，**最多重试一次**） |

---

## 3. 唯一身份机制

| 标识 | 场景 |
|---|---|
| `user_openid` | 单聊场景的用户标识 |
| `group_openid` | 群标识 |
| `member_openid` | 用户在群内的标识 |

> ⚠️ 不同 bot(AppID) 拿到的 openid **互不相同**。跨业务关联需平台后续的 unionid 机制。

---

## 3.5 实测验证记录（2026-09-28，真实机器人）

用真实凭据连线上验证过的事实，**与文档措辞存在偏差的地方以本节为准**：

| 项 | 实测结果 |
|---|---|
| `POST /app/getAppAccessToken` | 返回 `{"access_token":"...","expires_in":"7125"}`，**`expires_in` 是字符串**，长度 76 |
| `GET /gateway/bot` | 返回 `url = wss://api.sgroup.qq.com/websocket`（**不是** api.bot.qq.com），`shards = 1`，`session_start_limit.remaining = 1500` |
| op 10 Hello | `heartbeat_interval = 41250`（毫秒） |
| op 1 → op 11 | 心跳发出后约 42ms 收到 ACK，链路正常 |
| READY | `d.user.username` 即机器人昵称；`d.shard = [0,1]` |

### ⚠️ 最大的坑：Identify 的 token 必须带 `QQBot ` 前缀

文档在字段表里写的是「token 格式为 "QQBot {AccessToken}"」，很容易被当成普通描述而漏掉。
**漏掉前缀时服务端不会报错**，而是在收到 Identify 后约 100ms 直接回 **op 9 InvalidSession**，
表现为「WebSocket 连上了、Hello 也收到了、但永远等不到 READY，然后无限重连」。

```json
{
  "op": 2,
  "d": {
    "token": "QQBot {AccessToken}",
    "intents": 33554432,
    "shard": [0, 1],
    "properties": { "$os": "windows", "$browser": "qqbot-rs", "$device": "qqbot-rs" }
  }
}
```

注意 HTTP 请求头的 `Authorization` 用的是同一套格式：`QQBot {AccessToken}`。

---

## 4. WebSocket 网关

### 4.1 Payload 结构

```json
{ "id": "event_id", "op": 0, "d": {}, "s": 42, "t": "GATEWAY_EVENT_NAME" }
```

| 字段 | 描述 |
|---|---|
| `id` | 事件 id |
| `op` | opcode |
| `s` | 下行序列号，心跳需回传最新 `s` |
| `t` | 事件类型（op=0 时） |
| `d` | 事件内容（op=0 时） |

### 4.2 OpCode

| Code | 名称 | 方向 | 描述 |
|---|---|---|---|
| 0 | Dispatch | Receive | 服务端消息推送 |
| 1 | Heartbeat | Send/Receive | 心跳 |
| 2 | Identify | Send | 客户端鉴权 |
| 6 | Resume | Send | 恢复连接 |
| 7 | Reconnect | Receive | 服务端要求重连 |
| 9 | Invalid Session | Receive | identify/resume 参数错误 |
| 10 | Hello | Receive | 连接建立后第一条消息 |
| 11 | Heartbeat ACK | Receive/Reply | 心跳成功 |
| 12 | HTTP Callback ACK | Reply | **仅 webhook 模式**，表示收到推送 |
| 13 | 回调地址验证 | Receive | **仅 webhook 模式** |

### 4.3 Identify / READY

鉴权成功后下发 READY：

```json
{
  "op": 0, "s": 1, "t": "READY",
  "d": {
    "version": 1,
    "session_id": "082ee18c-0be3-491b-9d8b-fbd95c51673a",
    "user": { "id": "6158788878435714165", "username": "群pro测试机器人", "bot": true },
    "shard": [0, 0]
  }
}
```

### 4.4 心跳

`d` 为客户端收到的最新 `s`；首次连接传 `null`。

```json
{ "op": 1, "d": 251 }
```

成功回 `{ "op": 11 }`。本项目只在收到该操作码时清除心跳等待标记。下个心跳周期仍未确认时断开重连，期间收到普通事件仍正常更新 `s`。

### 4.5 Resume

```json
{ "op": 6, "d": { "token": "my_token", "session_id": "session_id_i_stored", "seq": 1337 } }
```

补发完成后下发 RESUMED：`{ "op": 0, "s": 2002, "t": "RESUMED", "d": "" }`

> 建议处理完事件后记录 `s`，Resume 时传入，网关会自动补发该 seq 之后的事件。

### 4.6 Shard

`intents` 同级参数，两元素数组 `[i, n]`。例如 `[0, 4]` 表示共 4 片、当前是第 0 片；需继续建立 `[1,4]`、`[2,4]`、`[3,4]` 才能完整接收。

---

## 5. Intents

| Intent | 位 | 事件 |
|---|---|---|
| GUILDS | 1 << 0 | GUILD_CREATE / UPDATE / DELETE、CHANNEL_CREATE / UPDATE / DELETE |
| GUILD_MEMBERS | 1 << 1 | GUILD_MEMBER_ADD / UPDATE / REMOVE |
| GUILD_MESSAGES | 1 << 9 | MESSAGE_CREATE / DELETE（仅**私域**） |
| GUILD_MESSAGE_REACTIONS | 1 << 10 | MESSAGE_REACTION_ADD / REMOVE |
| DIRECT_MESSAGE | 1 << 12 | DIRECT_MESSAGE_CREATE / DELETE |
| **GROUP_AND_C2C_EVENT** | **1 << 25** | **C2C_MESSAGE_CREATE、FRIEND_ADD / DEL、C2C_MSG_REJECT / RECEIVE、GROUP_AT_MESSAGE_CREATE、GROUP_ADD_ROBOT、GROUP_DEL_ROBOT、GROUP_MSG_REJECT / RECEIVE** |
| INTERACTION | 1 << 26 | INTERACTION_CREATE（按钮交互） |
| MESSAGE_AUDIT | 1 << 27 | MESSAGE_AUDIT_PASS / REJECT |
| FORUMS_EVENT | 1 << 28 | 论坛事件（仅**私域**） |
| AUDIO_ACTION | 1 << 29 | AUDIO_START / FINISH / ON_MIC / OFF_MIC |

> **群聊 + 单聊只需 `GROUP_AND_C2C_EVENT = 1 << 25`**；需要按钮再加 `INTERACTION = 1 << 26`。

---

## 6. 事件

### 6.1 收发场景对照

| 场景 | 发送消息接口 | 接收事件 |
|---|---|---|
| QQ 单聊 | 发送单聊消息 / 流式消息 | `C2C_MESSAGE_CREATE` |
| QQ 群聊 | 发送群消息 | `GROUP_AT_MESSAGE_CREATE` / `GROUP_MESSAGE_CREATE` |
| 频道 | 发送子频道消息 / 频道私信 | 频道消息事件 |

### 6.2 GROUP_AT_MESSAGE_CREATE 字段

| 字段 | 类型 | 描述 |
|---|---|---|
| `id` | string | 消息 ID，可用于被动回复和撤回 |
| `author` | User | 发送者（`member_openid` 有值） |
| `content` | string | 消息文本。`GROUP_AT_MESSAGE_CREATE` 下**已去除 @机器人前缀**；全量模式的 `GROUP_MESSAGE_CREATE` 下**不剥离**，见下方 ⚠️ |
| `group_openid` | string | 群 OpenID |
| `timestamp` | string | RFC3339 |
| `message_type` | integer | 消息内容类型 |
| `message_scene` | MessageScene | 场景上下文 |
| `attachments` | []MessageAttachment | 消息附件 |
| `mentions` | []User | @ 的用户（不含机器人自身） |
| `ark_data` | ARKData | 结构化卡片数据 |
| `msg_elements` | []MsgElement | 消息元素列表 |

### 6.2.1 ⚠️ 全量模式下的 @ 前缀（实测）

开启**群聊全量消息**后，事件名固定为 `GROUP_MESSAGE_CREATE`，
**@ 消息不会再走 `GROUP_AT_MESSAGE_CREATE`**，且 content 里的 @ 机器人
**不会被剥离**，而是内联成 `<@openid>` 文本：

```text
event="GROUP_MESSAGE_CREATE" content="<@0F1E2D3C4B5A69788796A5B4C3D2E1F0> 日报"
```

（openid 已脱敏，仅保留形状。）

后果：直接用整串匹配命令的实现，**裸关键词能触发、@机器人反而触发不了**，
很容易被误判成权限或订阅问题。

协议层有两个文本视图，别混：`MessageEvent::trimmed()` 只剥**开头**的提及
（精确对应「官方剥了什么」，排障用）；`MessageEvent::plain_text()` 把**任意位置**
的提及当空白。插件面拿到的是 `Ctx::content()`，它用的是后者。

另外注意：机器人在群里的 openid 是**按群**下发的，事先无从得知，
因此文本清洗无法只剥「机器人自己的」提及 —— 只能把提及**全部**当空白。
判断「是否被 @」要走 `mentions[].is_you`（服务端直接告诉我们），不要去比 openid。

补充实测（2026-10-13 复盘历史消息）：提及**不一定在开头**。QQ 把提及插在**光标处**，
先打字再点 @ 就落在结尾，正文中间插进去的提及也照样内联：

```text
content="我第一次下载给的6块<@28800DF7B8FE4F830E9FF7C6DB937E35>"
```

8516 条群消息里只有 26 条正文带 `<@`，而这 26 条**全部**落在句中/句尾
（`晚安<@…>`、`锐评 <@…>`、`总结<@…>`）—— 开头那种已经被 `trimmed()` 剥掉了。

所以「只剥开头」不足以保护**带参数的插件**：`r 2d10<@…>` 的参数会变成
`2d10<@…>`，解析失败后悄悄退回默认值 —— 症状看起来像「@ 和不 @ 结果不一样」。

**2026-11 修订**：清洗上移到 `MessageEvent::plain_text()`，`Ctx::content()` 用它，
插件不再自己处理提及。当初只在骰子内部清（`strip_mentions`）的理由是「怕影响
词云语料与资源关键词」，复核后不成立：用 `content()` 做**解析**的插件有十来处、
用 `args()` 的只有两处，局部清洗等于没修；而那两个消费者本来就希望文本干净
（语料里 `<@…>` 只会变成垃圾词；资源关键词是**整串**匹配，带提及就查不到）。
消息库的 `content` 列也改用这份文本，否则「内存语料」与「库语料」口径不一致。

代价要说清：`Matcher::Exact` / `Prefix` 会**新命中**以前命不中的消息
（`日报<@某人>` 现在等于 `日报`）。现有精确规则都是命令短语，可接受；
新增精确规则时要先想一遍「用户顺手 @ 个人」会不会误触发。

语义：提及替换为**一个空格**再 `trim`，不折叠内部空白；未闭合的 `<@` 原样保留
（那不是提及，是正文）。

### 6.2.2 引用消息（`message_type = 103`）—— 实测

用户**回复**某条消息时，事件里会带上被引用消息的内容：

- `message_type` 为 **103**；
- `message_scene.ext` 多出一项 **`ref_msg_idx=REFIDX_...`**（被引用消息的索引），
  与 `msg_elements[0].msg_idx` 相等；
- **被引用消息的附件就在 `msg_elements[].attachments` 里**，
  该元素的 `message_type` 同样是 103；
- 可能还有 `parallel_message.msg_nodes`（并行消息，形如 `1\n[图片]2`）。

```json
{
  "content": " 123",
  "message_type": 103,
  "message_scene": {"ext": ["ref_msg_idx=REFIDX_HxhS...", "msg_idx=REFIDX_rG7z...", "auth_token=..."]},
  "msg_elements": [{
    "message_type": 103,
    "content": "1\n2",
    "msg_idx": "REFIDX_HxhS...",
    "attachments": [{"content_type": "image/jpeg", "size": 47195, "url": "https://multimedia.nt.qq.com.cn/..."}]
  }]
}
```

> ⚠️ 容易踩的坑：**只看 `attachments` 顶层字段会漏掉被引用的图片** ——
> 非回复消息里图片确实在顶层 `attachments`，但回复消息里它在 `msg_elements` 内。
> 只按前者实现，症状就是「发图能收录、回复收录失败」。

代码里这两个来源各有访问器：`MessageEvent::first_attachment()`（本条消息的**第一个**，
只用于日志）与 `MessageEvent::quoted_attachments()`（被引用的消息，按
`QUOTED_MESSAGE_TYPE = 103` 找，返回**迭代器**）。
**协议知识留在 `qqbot-api` 里**，调用方不要再自己解析原文。

后者返回迭代器而不是 `Option`：附件允许没有 url（实测引用元素里就有 `"url":""`），
而空地址必定下载失败 —— 挑图的人要能继续往后找。判断统一走
`MessageAttachment::usable_url()`，不要在调用点自己写「非空」判断。

另外，`attachments[]` 里有一个文档未写但实测存在的字段 **`content`**（当前观察到为空串）。
这也说明：**类型里没声明的字段会在反序列化时静默丢掉**，
需要完整消息时应保留原始 JSON（见 `MessageEvent::raw`）。

**User**

| 字段 | 描述 |
|---|---|
| `id` | 用户唯一标识（OpenID） |
| `username` | 昵称 |
| `bot` | 是否机器人 |
| `is_you` | 这条提及是否指**本机器人**（实测只有机器人自己为 `true`；文档没写） |
| `union_openid` | 跨应用统一 OpenID（可能为空） |
| `user_openid` | 单聊场景 |
| `member_openid` | 群聊场景 |
| `member_role` | `member` / `admin` / `owner` |

**MessageScene**：`source`（default=默认聊天窗口）、`ext`（key=value：`msg_idx`、`ref_msg_idx`、`auth_token`）

**MessageAttachment**：`url`、`filename`、`width`、`height`、`size`、`content_type`（`voice` / `image/jpeg` / `image/png` / `image/gif` / `video/mp4` / `file`）、`voice_wav_url`、`asr_refer_text`

**ARKData**：`prompt`、`ark_type`（tuwen / feed / miniapp / map / contact_card / video_share / music_together / picture）、`ark_name`、`fields`（tag/title/desc/jump_url/preview/source/nickname/avatar/address…）

> ⚠️ **卡片消息里能不能拿到链接，取决于 `ark_type`**（2026-11 实测，38 张卡片统计）：
>
> - `tuwen`（图文分享，3 张）：`fields.jump_url` 就是真实地址，B 站分享常见 `https://b23.tv/…`；
> - `miniapp`（小程序卡片，26 张）：`fields` **只有 `title` / `preview` / `source` / `source_logo`**，
>   没有 URL。从 App 直接分享到群里默认生成的就是这一种 —— 消息里根本不存在视频地址。
>   B 站插件可用 `title` + `source` 搜索视频：标题精确且唯一同名时经稿件接口复核后展开；
>   多个同名候选则发作者可点击的 Markdown 列表，用户发送列表里的纯 BV 号后展开所选；搜不到不会猜；
> - `map`（位置卡片）：只有 `address` / `desc`。
>
> 字段解析一律走 `MessageEvent::ark_card()` / `ark_jump_url()`，不要在插件里自己摸 `fields` 的字段名。

**MsgElement**：`msg_idx`、`author`、`message_type`（0 文本 / 3 结构化卡片 / 101 并行消息 / 102 聊天记录 / 103 引用消息）、`content`、`attachments`、`ark_data`、`msg_elements`（递归）

---

## 7. 消息类型

通过 `msg_type` 指定：

| msg_type | 类型 | 内容字段 | 发送 | 接收 |
|---|---|---|---|---|
| 0 | 文本 | `content` | ✅ | ✅ |
| 2 | Markdown | `markdown` | ✅ | - |
| 7 | 富媒体 | `media`（需先上传得 `file_info`） | ✅ | ✅ |

> `msg_type=7` **可以同时带 `content`**，客户端把图和文字放在同一个气泡里。
> 想发「封面图 + 说明」时用一条消息就够，拆成两条会白占一次被动回复配额
> （群聊一条入站消息一共只有 5 次）。对应 `SendRequest::media_with_text` /
> `Reply::media_with_text`。

---

## 8. 频率与时效规则（★ 核心约束）

### 8.1 主动 vs 被动

| 类型 | 特征 | 说明 |
|---|---|---|
| 主动消息 | 无任何条件 | 用户可在客户端关闭「允许主动发送」，关闭后一律失败 |
| 互动召回消息 | `is_wakeup=true` | 用户主动对话后每个周期可下发 1 条 |
| 被动消息（回复用户） | 携带 `msg_id` | |
| 被动消息（响应事件） | 携带 `event_id` | |

### 8.2 被动消息窗口

| 场景 | 有效期 | 每条消息可回复次数 |
|---|---|---|
| **单聊** | **60 分钟** | **4 次** |
| **群聊** | **5 分钟** | **5 次** |
| 频道 | 5 分钟 | - |

### 8.3 主动消息频控

| 场景 | 认证 | Bot 维度 | 单关系维度 | 每日上限 |
|---|---|---|---|---|
| 单聊 | 企业/个人 | 10 qps / 20 qpm | 20 qpm | 1000 条/用户 |
| 单聊 | 未认证 | 5 qps / 30 qpm | 20 qpm | 1000 条/用户 |
| 群聊 | 企业/个人 | 60 qpm | 20 qpm | 1000 条/群 |
| 群聊 | 未认证 | 30 qpm | 20 qpm | 1000 条/群 |

**互动召回**：用户主动对话后 30 天内可下发，周期为 当天 / 1-3 天 / 3-7 天 / 7-30 天，共 **4 个周期**，每周期 1 条。

### 8.4 频道 / 私信额外限制

- 文字子频道：默认每子频道每天 20 条主动消息；每频道每天最多往 2 个子频道推送；每秒最多 5 条（主被动合计）
- 频道私信：每机器人每天对单用户 2 条主动消息；每天累计 200 条

### 8.5 消息去重

> 相同 `msg_id` 可能多次推送，请结合 `msg_seq` 去重。被动回复时，相同的 `msg_id + msg_seq` 重复发送会失败，可**递增 `msg_seq`** 实现对同一消息的多次回复。

本项目在分发前按消息 ID 原子去重，群全量与群提及共用消息去重键。互动 ID 使用独立的键。
会话分片从网关收帧时开始计算每条消息的有效期，单会话最多保留 256 个窗口，超出后淘汰最早的窗口。
同一会话内新消息到达时，较早消息的回复仍可使用自己的有效凭证。平台返回 `40034005` 时立即停用该凭证，按主动额度重试一次。
本地发送总预算覆盖入队、等候和请求。已提交但结果未知时不自动补发，以免产生重复回复。

### 8.6 撤回

机器人可撤回自己发送的消息，**超过 2 分钟不可撤回**。

---

## 9. 富媒体

### 9.1 类型与限制

| file_type | 类型 | 格式 | 软限制 | 硬限制 |
|---|---|---|---|---|
| 1 | 图片 | png / jpg | 20 MB | 200 MB |
| 2 | 视频 | mp4 | 30 MB | 200 MB |
| 3 | 语音 | silk | 20 MB | 200 MB |
| 4 | 文件 | 任意 | 200 MB | 200 MB |

> 超过软限制降级为文件类型上传；超过硬限制报错。
> 图片实际支持 jpg/png/gif/webp/bmp。

### 9.2 分片上传请求体（实测字段，容易记错）

**第一步 `POST /v2/users/{user_id}/upload_prepare`**（频率限制 10 QPS）

```json
{
  "file_type": 1,
  "file_size": "31457280",
  "file_name": "image.png",
  "md5":  "整个文件的 MD5",
  "sha1": "整个文件的 SHA1",
  "md5_10m": "文件前 10002432 字节（约 9.54MB）的 MD5"
}
```

返回：

```json
{
  "upload_id": "upload_xxx",
  "block_size": "10485760",
  "parts": [{ "index": 0, "presigned_url": "https://cos...", "block_size": "10485760" }],
  "upload_config": { "concurrency": 1, "retry_timeout": 300, "retry_delay": 1 }
}
```

⚠️ `file_size` / `block_size` 都是**字符串**；字段名是 `presigned_url`（不是 `url`）。

**第二步** 对每个分片 `HTTP PUT <presigned_url>`，body 为分片字节。
**预签名 URL 由对象存储校验签名，不能带 `Authorization` 头。**

**第三步 `POST /v2/users/{user_id}/upload_part_finish`**

```json
{ "upload_id": "upload_xxx", "part_index": 0, "block_size": "10485760", "md5": "分片的 MD5" }
```

**第四步 `POST /v2/users/{user_openid}/files`**

```json
{ "upload_id": "upload_xxx", "file_type": 1 }
```

→ 返回 `file_info`，即可用于 `msg_type=7` 发送。

### 9.2.1 分片上传流程（推荐）

```
1. 预上传  upload_prepare → upload_id + block_size + 各分片预签名 URL
2. 分片 PUT 按 block_size 分片，逐片 HTTP PUT 到预签名 URL
3. 确认分片 每片 PUT 成功后调 upload_part_finish
4. 完成合并 携带 upload_id 调用上传接口 → 返回 file_info
```

```
┌──────────────┐   ┌─────────────────────────┐   ┌──────────────────┐
│ 获取          │   │ for each chunk:         │   │ POST .../files   │
│ upload_id     │──▶│ PUT → presigned_url     │──▶│ { upload_id }    │
│ block_size    │   │ POST → part_finish      │   │ → file_info      │
│ presigned URLs│   └─────────────────────────┘   └──────────────────┘
└──────────────┘
```

### 9.3 URL 上传（文件已在公网）

```bash
POST /v2/users/{user_openid}/files
{ "file_type": 1, "url": "https://example.com/image.png" }
```

### 9.4 使用 file_info 发送

```json
{ "msg_type": 7, "media": { "file_info": "{上一步返回的 file_info}" } }
```

**可以同时带 `content`**（见 §8 的表格），图与文字进同一个气泡：

```json
{
  "msg_type": 7,
  "content": "这是配文",
  "media": { "file_info": "{上一步返回的 file_info}" }
}
```

**能用一条就别拆成两条。** 群聊一条入站消息只有 5 次被动回复配额，
「先发文字再发图」会白占一次。图语（F3）与所有卡片都走这个形式。

`srv_send_msg=true` 可在上传同时直接发送，但**会占用主动消息频次**。

### 9.5 注意事项

| 项 | 说明 |
|---|---|
| 场景隔离 | 单聊 `/v2/users/{user_openid}/files` 与群聊 `/v2/groups/{group_openid}/files` **不互通** |
| TTL | `file_info` 有有效期，过期需重新上传 |
| 秒传 | 预上传仍提交 `md5_10m`（文件前 10002432 字节的 MD5）。本地缓存另按完整 SHA1、长度、场景、文件类型和文件名判等 |
| 分片 | 默认 5MB，并发数与重试策略由 `upload_config` 下发 |
| 超时 | 上传接口建议 ≥ 5 秒 |
| `ttl` 语义 | `ttl` 为 `file_info` 有效期（秒），**`0` 表示可长期使用**（不是立即过期）。示例值 300 |
| `srv_send_msg` | 可选字段，文档未说明默认值；**必须显式传 `false`**，否则可能被当成「上传即发送」而占用主动消息频次 |
| 频率限制 | `/files` 50 QPS；`upload_prepare` 与 `upload_part_finish` 各 10 QPS |
| 合并请求体 | `POST /v2/{groups|users}/{openid}/files` 带 `{upload_id, file_type, srv_send_msg}` 即走合并路径，`url` 可为空 |

---

## 10. Webhook 模式（备选）

| 项 | 值 |
|---|---|
| 允许端口 | 80、443、8080、8443 |
| 签名 | Ed25519，seed = `botSecret`（不足 32 字节则重复拼接后截断） |
| 地址验证 | 平台推送 `plain_token` + `event_ts`，需返回 `signature` |
| ACK | 收到事件后回 `{ "op": 12 }` |

**WebSocket vs Webhook**：

| | WebSocket | Webhook |
|---|---|---|
| 公网要求 | 无需 | 需 HTTPS + 证书 |
| 事件补发 | 支持 Resume | 不支持 |
| 水平扩容 | 需按 shard 分配 | 无状态，易扩容 |
| 推荐场景 | **机器人首选** | 已有网关 / 大规模多实例 |

---

## 11. 端点全清单（频道相关除外）

> 本项目的 `qqbot-api` crate 覆盖下面**全部**端点。
> 频道（Guild / Channel / 身份组 / 论坛 / 音频 / 小程序）相关的接口**有意不实现** ——
> 那是另一套产品面，与群机器人无关。

### 11.1 基础与网关

| 用途 | 方法 + 路径 | 频率限制 |
|---|---|---|
| 取 token | `POST /app/getAppAccessToken` | — |
| 网关地址 | `GET /gateway` / `GET /gateway/bot` | — |
| 机器人详情 | `GET /users/@me` | 50 QPS |
| 生成分享链接 | `POST /v2/generate_url_link` | 50 QPS |

### 11.2 消息收发

| 用途 | 方法 + 路径 | 频率限制 |
|---|---|---|
| 发送单聊消息 | `POST /v2/users/{user_openid}/messages` | 100 QPS |
| **流式**发送单聊消息 | `POST /v2/users/{user_openid}/stream_messages` | 50 QPS |
| 撤回单聊消息 | `DELETE /v2/users/{user_openid}/messages/{message_id}` | 10 QPS |
| 发送群聊消息 | `POST /v2/groups/{group_openid}/messages` | 100 QPS |
| 撤回群聊消息 | `DELETE /v2/groups/{group_openid}/messages/{message_id}` | 10 QPS |
| 互动事件回调 | `PUT /interactions/{interaction_id}` | 50 QPS |

### 11.3 富媒体

| 用途 | 方法 + 路径 | 频率限制 |
|---|---|---|
| 单聊上传（URL 或合并） | `POST /v2/users/{user_openid}/files` | 50 QPS |
| 单聊预上传 | `POST /v2/users/{user_id}/upload_prepare` | 10 QPS |
| 单聊分片完成 | `POST /v2/users/{user_id}/upload_part_finish` | 10 QPS |
| 群聊上传（URL 或合并） | `POST /v2/groups/{group_openid}/files` | 50 QPS |
| 群聊预上传 | `POST /v2/groups/{group_id}/upload_prepare` | 10 QPS |
| 群聊分片完成 | `POST /v2/groups/{group_id}/upload_part_finish` | 10 QPS |

### 11.4 机器人：菜单与指令面板

| 用途 | 方法 + 路径 | 频率限制 |
|---|---|---|
| 查询全局自定义菜单 | `GET /v2/menu` | 30 QPM |
| 修改全局自定义菜单 | `PUT /v2/menu` | 5 QPM |
| 查询指令面板列表 | `GET /v2/panels` | 30 QPM |
| 创建指令面板 | `POST /v2/panels` | 10 QPM |
| 查询指令面板详情 | `GET /v2/panels/{panel_id}` | 30 QPM |
| 修改指令面板 | `PUT /v2/panels/{panel_id}` | 10 QPM |
| 删除指令面板 | `DELETE /v2/panels/{panel_id}` | 10 QPM |
| 增删面板关联对象 | `PUT /v2/panels/{panel_id}/target` | 60 QPM |

### 11.5 群聊管理

| 用途 | 方法 + 路径 | 频率限制 |
|---|---|---|
| 群信息 | `GET /v2/groups/{group_openid}/info` | 30 QPM |
| 机器人状态 | `GET /v2/groups/{group_openid}/bot_state` | 30 QPM |
| 入群申请列表 | `GET /v2/groups/{group_openid}/join_request_list` | 30 QPM |
| 审批入群 | `POST /v2/groups/{group_openid}/approval_join_request/{member_openid}` | 60 QPM |
| 查询群禁言状态 | `GET /v2/groups/{group_openid}/restrict_chat_setting` | 30 QPM |
| 设置群成员禁言 | `POST /v2/groups/{group_openid}/restrict_chat_setting` | 60 QPM |
| 群成员列表 | `GET /v2/groups/{group_openid}/members` | 60 QPM |
| 群成员详情 | `GET /v2/groups/{group_openid}/members/{member_openid}` | 30 QPM |
| 批量移出成员 | `POST /v2/groups/{group_openid}/batch_remove_members` | 30 QPM |
| 黑名单查询 | `GET /v2/groups/{group_openid}/member_blacklist` | 30 QPM |
| 黑名单操作 | `POST /v2/groups/{group_openid}/member_blacklist` | 60 QPM |
| 审批策略列表 | `GET /v2/groups/join_approval_strategy` | 60 QPM |
| 创建审批策略 | `POST /v2/groups/join_approval_strategy` | 60 QPM |
| 修改审批策略 | `PATCH /v2/groups/join_approval_strategy/{strategy_id}` | 60 QPM |
| 删除审批策略 | `DELETE /v2/groups/join_approval_strategy/{strategy_id}` | 60 QPM |
| 执行审批策略 | `POST /v2/groups/join_approval_strategy/{strategy_id}/execute` | 60 QPM |
| 改策略白名单 | `POST /v2/groups/join_approval_strategy/{strategy_id}/whitelist_users` | 60 QPM |

> 完整清单见 <https://bot.q.qq.com/wiki/sitemap.xml>（`api-v2/autogen/api/` 下为自动生成的全量接口页）。

---

## 12. 补齐接口的约束要点

这一节只记「看漏了就会踩坑」的部分，字段级细节见 `crates/qqbot-api/src/{bot,group,message}.rs` 的文档注释。

### 12.1 互动事件回调（`PUT /interactions/{id}`）

- 收到 `INTERACTION_CREATE` 后**必须**回应，否则用户端一直 loading；
  **指令回调类场景超时只有 3 秒**。
- 同一个 `interaction_id` **只能回应一次**。项目从收帧开始计算 3 秒，排队、等待 token 和回执请求共用预算。超时后继续派发互动，不重复发送回执。
- `interaction_id` 取自事件 `d.id`，**不带** `INTERACTION_CREATE:` 前缀。
- `code`：`0` 成功 / `1` 操作失败 / `2` 操作频繁 / `3` 重复操作 / `4` 没有权限 / `5` 仅管理员操作。
- `code=0` 且 `type=14`（清空会话）时，后台会下发「会话已清空」小灰条。
- **本项目的 dispatcher 已经自动回应**：收到 `INTERACTION_CREATE` 后先 `PUT /interactions/{id}` 回 `code=0`，
  再把事件交给插件的 `Handler::on_interaction`（见 `crates/qqbot-core/src/dispatch.rs`），
  插件里不必再自己 ack。事件外层 payload 的 `id` 会回填进 `InteractionCreate::event_id`，
  后续消息用它作被动回复凭证，不占主动配额。
- 内嵌键盘用 `OutMessage::with_keyboard` / `Reply::markdown_with_keyboard` 发送。
  `action.type`：`0` 跳转 / `1` 回调（产生 `INTERACTION_CREATE`）/ `2` 指令（点击等于用户发一条消息，
  **不产生回调**）。指令按钮的 `enter` 仅单聊可用，群聊里请勿依赖它。

### 12.2 流式消息（`POST /v2/users/{user_openid}/stream_messages`）

- **仅单聊**。官方明确「群消息不支持流式参数」。
- 每个分片带**同一个** `stream_msg_id`，`index` 从 0 递增。
- **首片不传 `stream_msg_id`**，用响应里的 `id` 作为后续分片的 `stream_msg_id`。
- `input_state`：`1` = 生成中，`10` = 生成结束。
- `input_mode`：`append`（默认，拼接）/ `replace`（全量正文，须以上游已下发前缀开头）。
- 错误码 `40007`「已下发内容前缀不可修改」—— `replace` 模式下改了已经发出去的正文就会撞上它。

### 12.3 自定义菜单（`GET/PUT /v2/menu`）

- **仅 C2C（单聊）场景有效**，且是全局配置，不能按用户区分。
- `PUT` 是**全量覆盖**：没带上的旧菜单项等同于删除。
- 一级菜单项**最多 10 个**；子菜单**最多 5 个且不能再嵌套**。
- 名称长度：一级 **10 字符**（一个汉字算 2 个字符），二级 **14 字符**。
- `link` 必须 `https://` 开头。

### 12.4 指令面板（`/v2/panels`）

- 一个机器人**最多 20 个面板**；每个面板**最多 20 个元素**。
- 元素 `name` **≤14 字符**，`desc` **≤30 字符**，`remark` **≤255 字符**。
- `PUT /v2/panels/{id}` 覆盖元素与备注，但**不影响已关联的用户 / 群**（那些走 `/target`）。
- `/target` 单次最多 20 个关联对象；详情接口最多返回 **1000 条**关联 openid。
- `channel` / `dm` 场景**只能是全局面板**（`target_type=all`），传 `specific` 报 `40030012`。
- **全局面板（`target_type=all`）不支持 `/target` 接口**，报 `40030021`。
- 分页：`limit` 默认 20、最大 50；`next_cursor` 空串 **或** `is_end=true` 都表示到底。

### 12.5 群聊管理

| 接口 | 必须记住的约束 |
|---|---|
| `GET .../info` | **仅白名单机器人可用**，未申请权限返回 `11253` |
| `GET .../join_request_list` | `limit` 默认 20、最大 50；`join_request_id` 审批时要原样回传 |
| `POST .../approval_join_request/{member_openid}` | 字段名是 `op`（`approve` / `decline`），**不是** `action` |
| `POST .../restrict_chat_setting` | 单次 ≤20 人；**最长 30 天**；只能操作**普通成员**（群主/管理员/机器人不行） |
| `GET .../members` | 每页**最多返回 30 条** |
| `POST .../batch_remove_members` | 单次 ≤20 人；可顺带拉黑，失败名单在响应里 |
| `GET .../member_blacklist` | `limit` 默认 20、**最大 100** |
| `POST .../member_blacklist` | `op` = `add` / `del`；单次 ≤20 人；**目标成员还在群里时无法拉黑** |
| `POST /v2/groups/join_approval_strategy` | `group_openids` 与 `group_ids` **二选一必填**，各 ≤100；一个机器人**最多 20 个策略** |
| 同上 | `is_enable` 不传默认 `on`；`expire_at` 不传默认**一年后** |
| `PATCH .../{strategy_id}` | 群标识形式必须与创建时一致（当初用 openid 就一直用 openid） |
| `POST .../{strategy_id}/execute` | **异步**执行，官方说约 **10 分钟**完成 |
| `POST .../whitelist_users` | 单次最多 **10000** 个号码；号码用**字符串**传（避免 JS 精度问题） |

> 群号（`group_ids`）在请求体里官方标 uint64，在响应示例里却是字符串、还可能被脱敏
> （`"10****499"`）。`group::GroupId` 用 untagged 联合两种都收。
---

## 13. Markdown 消息（`msg_type=2`）支持的语法

官方原文：<https://bot.q.qq.com/wiki/develop/api-v2/server-inter/message/type/markdown.html>。
2026-04 起**单聊 / 群聊的自定义 markdown 对所有机器人开放，无需申请模板**（频道仍需内邀）。

### 13.1 支持的能力

| 能力 | 写法 | 必须记住的 |
|---|---|---|
| 标题 | `# 一号标题` / `## 二号标题` | 只有两级 |
| 文字样式 | `**加粗**`、`__下划线加粗__`、`_斜体_`、`*星号斜体*`、`***加粗斜体***`、`~~删除线~~` | |
| 链接 | `[文字](https://…)`、自动链接 `<https://…>` | |
| 图片 | `![alt #宽px #高px](https://公网地址)` | 平台会**下载转存**，所以必须公网可访问；尺寸可省 |
| 有序 / 无序列表 | `1. ` / `- ` | **列表前面若是普通文本，必须空一行**，否则不识别；标题这类段落标签不用 |
| 列表嵌套 | 一级缩进 1 空格、二级 4 空格 | 可以互相嵌套，但不建议多层 |
| 块引用 | `> 引用` | 多行就每行都写 `>` |
| 水平分割线 | `***` | 官方示例只有 `***`，**不是** `---` |
| 强制换行 | 行尾放零宽空格 `\u200B` | |

### 13.2 本项目的排版约定

- **任务卡片**（`crates/qqbot-plugins/src/task.rs`）的顺序是：
  `# 任务名` → `![任务图 #320px #180px](…)` → 英文名 → 概要行（行首是 `![商人头像 #32px #32px](…)`）
  → 每个内容块用 `***` + `## 小节名` 隔开 → 目标提示走 `>` 块引用 → 页脚 `[维基](…)` + 数据更新时间。
- **任务目标按条数换版式**：≤ 3 条逐条列出、提示走 `>` 块引用；
  > 3 条整段包进围栏代码块，提示改写成行内括号 `（战局内）`。
  代码块在 QQ 客户端里**可以折叠**（点「展开」才铺开），长任务因此不会把卡片撑成一屏半。
  代价是**代码块里的 `>` 不会被渲染成块引用**，所以提示必须按版式换写法 ——
  这也是目标提示在库里存 `|` 分隔的原始标记、由渲染层决定呈现方式的原因。
- 图片尺寸按上游真实像素取：任务图 314×177（显示 320×180）、商人头像 128×128（显示 32×32）。
  上游给的是 `.webp`，实测平台能转存（2026-09）。
- **B 站卡片**（`crates/qqbot-plugins/src/bili.rs`）：`## 标题` → `![标题 #320px #180px](封面)`
  → `UP：昵称` → 六个数据每行两个（播放·弹幕 / 投币·点赞 / 评论·分享）
  → `[在 B 站观看](链接)` → BV 号一行 → 块引用 `> 投稿时间` 收尾。
  **每一行都必须能塞进手机屏**：实测手机大约只放得下 **30 个显示单位**（汉字算 2），
  超了就会折行，而断点多半落在 ` · ` 上，看着像被截断。由此定下三条：
  ① **UP 与时间各占一行** —— 合成一行是 `23 + 昵称宽度`，昵称超过 3 个汉字就折行；
  ② **数据每行只放两个** —— 三个标签 + 三个数字最少 24 个单位，大播放量必然折行；
  ③ **正文里不出现长 URL** —— 44 字符的裸地址在手机上要占两行，改用行内链接，
  BV 号单独一行方便直接复制去 App 里搜。
  三条硬约束：① 封面**只能**是公网 URL，接口给的是 `http://`（实测 9 个真实稿件全是），
  必须改写成 `https://`（改写后实测同样 200）；② 标题里的半角 `[` `]` 会把
  `![…](url)` 提前闭合、整张图不渲染，换成全角 `［］` —— **不**用反斜杠转义，
  官方文档没写支持 `\[`；③ 标题原样全出、不截断。
  封面尺寸与标题级别是为**手机屏**选的：480px 会超出屏宽，一级标题会把 B 站 80 字的标题
  撑成四行巨字。图片能不能转存由平台决定（`force_verify_image_resource` 默认 `false`），
  转存失败只影响那一行，正文照常显示 —— 所以**不做**兜底重发。
  走 markdown 也是**被迫**的：`msg_type=7` 的 `content` 是纯文本放不下排版，
  而 `msg_type=2` 又不能带富媒体 `file_info`，两者只能二选一。
- **B 站同名候选列表**：搜索后若有多个标题精确一致、又没有可比较的封面能筛到唯一一条时，
  发 `## 找到多个同名视频` + 有序列表（最多 10 条，超出注明「同名共 N 个，先列前 10 个」）。
  搜索请求用 `order=pubdate&page_size=50`（最新发布、每页 50 条），不用默认综合排序：
  实测完整标题在综合排序前 50 条里没有一条精确同名，按最新发布才返回同名稿件；
  排序只扩大候选来源，最终仍逐条按标题精确相等、合法 BV 与可比较封面筛选，模糊结果不进列表。
  每项是 `N. <qqbot-cmd-input text="BV号" show="作者名" reference="false" />`：
  `text` **只放纯 BV 号**，不带前缀或序号；`show` 取搜索结果的 `author`，
  空值显示「作者未知」，过长按 urlencode 后 100 字符的上限截断。
  点击作者名只把 BV 号插入输入框，用户再按发送；机器人仅当**整条消息**恰好是一个合法 BV 号时，
  直接按它查稿并发送卡片，不再搜索，也不保存候选/token/有效期。每个 BV 仍受 `CardClaim` 去重。
- **日报**正常情况下发的是一张长图，走的是富媒体（`msg_type=7`）而不是 Markdown；
  **图拿不到时也走富媒体**：本地渲染一张同版式的长文卡（`templates/lines.svg`），
  而不是退回 Markdown 文字版。曾经就是退文字版的，问题在于「图床挂了」会让群里
  收到几十行纯文本，与上游那张排版考究的海报差得远 —— 而渲染链路本来就在进程里
  （纯 Rust resvg，release 下几百毫秒），没有理由让「图挂了」退化成「没有版式」。
  卡片版式：橙色横幅放星期（本地算，上游 `data` 只有 date / news / weiyu /
  head_title / image / head_image / audio，**没有星期**；日期格式不合预期就不画横幅，
  也不报错）→ 标题行放 `head_title`（缺失时用「每日60秒读懂世界」）+ 日期戳 →
  逐条新闻（**保留上游自带的「1、」序号**，按字宽估算自动折行、行首禁则避免标点
  起头）→ 灰底框放微语（保留 `【微语】` 前缀）。断行宽度与卡片高度全都由
  `Card` 算，插件不参与几何。
  ⚠️ 渲染有硬上限：`MAX_DIMENSION = 4096` 限制的是**输出像素**。15 条早报折完约
  2000 用户坐标，2.0 倍率会超过它（渲染器直接报 `BadSize`，整条消息变错误），
  所以长文卡的倍率按 `2.0 / 1.5 / 1.0` 三档自适应（`Card::fit_scale`）；
  极端长的一期只缩倍率、绝不丢条目。
  旧图兜底仍然保留，但限时 12 小时（`STALE_IMAGE_MAX_AGE`）：早报一天只更新一次，
  跨天就是错的日期。这一层**只作用于上游长图** —— 本地卡片是按当天内容画的，
  拿它顶昨天等于把同一种事故换个来源再演一遍。
- **跳蚤卡片**（`crates/qqbot-plugins/src/market.rs`）是**列表 + 详情**两套版式，都走 Markdown：
  - 列表：一件两行 —— `- **中文名**` + 零宽空格换行 + 缩进的 `商人 8278｜跳蚤 9.36万｜<qqbot-cmd-input …详情>`。
    第二行**分隔符两侧不留空格**：`商人 / 跳蚤 / 详情` 三段共约 27 个显示单位，
    加空格就顶到手机行宽（30）的边界。命中超过 10 件时首行写「匹配 N 件，显示前 10 件」。
  - 详情：`# 名称` → `![名称 #96px #96px](gridImageLink)` → 商人段 → `***` →
    跳蚤 / 24h / 48h / 规格 / 门槛五行 → 链接行 → `> 价格数据：<lastScan 北京时间>`。
    **空段不出现**：没有跳蚤价、没有图、没有扫描时刻时，对应行直接省略。
  - 图片只认上游的**公网 URL**（`assets.tarkov.dev` 的 `.webp`，实测平台能转存），
    所以我们不下载也不上传；转存失败只影响那一行。
  - 图片字段用 **`gridImageLink`**（游戏内格子图，64×64 透明底），不用 `image512pxLink`：
    后者是 512px 的「照片」，显示尺寸要放大到 320px 才看得清，一张就顶掉小半屏，
    而格子图默认渲染 96px（`md.rs` 的 `IMAGE_PX`）正好一行放得下。
    跳蚤与弹药**共用**这一个字段与尺寸。
  - 列表项内换行在官方文档里没有明确承诺，**上线后要真机看一眼**；若被压成一行，
    改 `render_list()` 这一个纯函数就能切到单行版。
- **弹药卡片**（`crates/qqbot-plugins/src/ammo.rs`）与跳蚤**刻意同版式**，也是列表 + 详情：
  - 列表：一发两行 —— `- **中文名**` + 零宽空格换行 + 缩进的 `伤害51｜穿透37｜甲伤42｜<qqbot-cmd-input …详情>`。
    三项用**全称**（伤害 / 穿透 / 甲伤），加「详情」共约 28 个显示单位，压在手机行宽（30）以内；
    命中超过 10 发时首行写「匹配 N 发，显示前 10 发」。
  - 详情：`# 名称` → `![名称 #96px #96px](gridImageLink)` → `**弹道** 伤害 / 穿透 / 甲伤` →
    `**飞行** 初速 / 碎弹率（弹丸数与曳光只在有意义时出现）→ `***` → 商人段与
    跳蚤 / 24h / 48h / 规格 / 门槛 → 链接行 → `> 价格数据：<lastScan 北京时间>`。
  - **两份数据源拼一个视图**：弹道只在本地的 `ammo` 表，而价格 / 图片 / 链接在
    `tarkov_item`（同一个物品 id 一行）。详情按 id 各取一次；物品表缺这一行时只印弹道，
    **不印空的价格段**（`render_detail(ammo, None)` 有单测守着）。
  - **弹药没有跳蚤价**：上游 `regular/items` 里 200 发弹药全为空（实测 0/200，
    而全表 3551/5498 有），所以详情通常只有「商人」+「24h 挂单 N 条」，
    跳蚤 / 48h 段不出现。这是数据事实，不是渲染漏字段。
  - 版式助手与跳蚤共用 `crates/qqbot-plugins/src/md.rs`（`BR` / `md_safe` / `image_block` /
    `trader_line` / `price_lines` / `link_line` / `scan_footer`）。两份价格段的字必须一模一样，
    所以只有一份实现；改版式只改那一处。
- 可点击文字见 §12.1 的补充与官方「文本交互」：群聊**只能用** `qqbot-cmd-input`（点击插入输入框），
  `qqbot-cmd-enter`（点击直接发送）**群聊不支持**。
- markdown 里的**裸 URL 在手机客户端可以点**（蓝色、可点，2026-10-13 实测），
  但**桌面客户端不给它上色**，看起来像普通文字 —— 别据桌面截图判断链接失效。
  官方虽然专门提供了 `<url>` 自动链接写法，实测裸 URL 也成链，不需要它。
- 消息有长度上限（实测 20 条候选、约 4.5 KB 仍能发送），所以候选列表限 20 条、不做翻页。
