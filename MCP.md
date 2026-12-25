# Browser Bridge MCP 使用指南

把本地浏览器变成 MCP 工具集：Claude Desktop / Cursor / Claude Code 等 agent 通过 stdio 调 `bridge-mcp`，即可操控真实 Chrome（搜索、点击、填表、读取页面、Google Trends 等），全程不需要 CDP。

## 架构

```text
Claude / Cursor / Codex 等 agent
        │  MCP stdio
        ▼
   bridge-mcp（Rust）          ← 本仓库新增的 MCP server
        │  WebSocket
        ▼
   bridge-server（Rust 枢纽，127.0.0.1:9225）
        │  WebSocket
        ▼
   Chrome 扩展（Browser Bridge；每个 agent 自动拥有独立专用窗口）
```

MCP 传输有两种，工具集完全相同（`bridge-server` 复用 `bridge-mcp` 的同一套代码）：

| 传输 | 入口 | 特点 |
|------|------|------|
| stdio | `bridge-mcp` 子进程 | 客户端自动拉起进程；连不上 server 会自动拉起 bridge-server |
| Streamable HTTP | `http://127.0.0.1:9226/mcp`（`bridge-server` 内置） | 无需每人一个子进程，适合支持 HTTP 传输的客户端；需要 bridge-server 已在运行 |

上面 stdio 的“自动拉起”指的是：连不上 server 时代为启动一个。server **没有空闲退出逻辑**，进程活着就一直服务；多个 agent 共用同一个 server 进程（已存在时不会另起新实例），日常推荐用 `./scripts/server.sh start` 放后台常驻（支持 `stop` / `restart` / `status` / `logs`；pid 在 `.run/`，日志在 `/tmp/bridge-server.log`）。

所有组件都是本地进程：扩展在浏览器里，其余跑在你自己机器上，浏览器页面数据不出本机。

两个开箱即用的行为：

- **Chrome 没在运行也能用**：工具调用发现扩展未连接时，`bridge-mcp` 会自动拉起默认 Chrome（共享你的 profile），等扩展连上后重试（最长约 30 秒），无需手动开浏览器。
- **agent 不抢你的窗口**：每个 `bridge-mcp` 进程（`mcp-` 身份）首次需要时会自动新建一个**专用浏览器窗口**，之后它的标签页都开在这个窗口里，不带 `tab_id` 的操作默认落在该窗口，不会动你正在看的窗口，也不会抢焦点。

## 从零开始

### 1. 前置要求

- macOS / Linux（Windows 未验证）
- Rust 工具链（`cargo`，用于构建 server / client / mcp）
- Node.js + pnpm（用于构建扩展）
- Chrome 或 Chromium（120+；`run_script` 建议 135+，138+ 需手动开开关，见下文）

### 2. 构建

在仓库根目录执行一键构建：

```sh
./scripts/build.sh
```

等价于分步执行：

```sh
# Rust release 二进制（bridge-server / bridge-client / bridge-mcp）
cargo build --release
# 浏览器扩展（产物在 extension/dist/chrome-mv3）
cd extension && pnpm install && pnpm build
```

产物：

| 产物 | 路径 |
|------|------|
| MCP server | `target/release/bridge-mcp` |
| WebSocket 枢纽 | `target/release/bridge-server` |
| 命令行入口 | `target/release/bridge-client` |
| 浏览器扩展 | `extension/dist/chrome-mv3` |

### 3. 加载扩展

1. 打开 `chrome://extensions`
2. 右上角打开「开发者模式」
3. 点「加载已解压的扩展程序」，选择 `extension/dist/chrome-mv3` 目录
4. **重要**：点扩展卡片上的「详细信息」，打开「**允许用户脚本**」开关（Chrome 138+ 默认关闭；不开的话 `run_script` 指令会报 `chrome.userScripts 不可用`）

扩展会尝试连接 `ws://127.0.0.1:9225`，连不上就按 500ms→5s 退避自动重连——server 还没起也没关系。

### 4. 验证链路（可选）

先确认 server 与扩展连通：

```sh
./target/release/bridge-client list-tabs
```

该命令会自动拉起 `bridge-server`（若未运行），返回浏览器标签页列表即表示扩展已连上。

### 5. 配置 MCP 客户端

把 MCP 服务指向 `bridge-mcp` 的**绝对路径**。`bridge-mcp` 首次收到工具调用时会自动拉起 server，无需手动启动任何进程。

**Claude Desktop**（`claude_desktop_config.json`）：

```json
{
  "mcpServers": {
    "browser-bridge": {
      "command": "/绝对路径/browser-bridge/target/release/bridge-mcp",
      "args": []
    }
  }
}
```

**Cursor**（项目下 `.cursor/mcp.json`）：

```json
{
  "mcpServers": {
    "browser-bridge": {
      "command": "/绝对路径/browser-bridge/target/release/bridge-mcp",
      "args": []
    }
  }
}
```

**Claude Code**：

```sh
claude mcp add browser-bridge -- /绝对路径/browser-bridge/target/release/bridge-mcp
```

**HTTP 传输（可选）**：先让 `bridge-server` 常驻运行，再指向它内置的 MCP 端点——不需要为每个 agent 起 `bridge-mcp` 子进程：

```sh
./target/release/bridge-server          # 默认：WS 枢纽 9225 + MCP over HTTP 9226
```

```json
{
  "mcpServers": {
    "browser-bridge": {
      "type": "http",
      "url": "http://127.0.0.1:9226/mcp"
    }
  }
}
```

端点见 `http://127.0.0.1:9226/mcp`，健康检查 `http://127.0.0.1:9226/health`。`BRIDGE_HTTP_PORT=0` 可关闭；只绑回环地址（`BRIDGE_HTTP_BIND` 可改，对外暴露请自行加认证/反代）。

HTTP 会话共用一个内部 client 身份（相当于一个 agent）：共用同一个专用窗口，同窗口内串行执行；需要并行时传不同 `window_id`，或改用 stdio 版（每个进程独立身份）。

HTTP 端点无状态：不下发也不校验 `Mcp-Session-Id`，不会出现「停留几分钟后 404 Session not found」，server 重启也不需要重新 initialize；不支持 GET 的 SSE 长连接（返回 405，规范允许）。

配置好后在客户端里应该能看到 20+ 个工具（`list_tabs`、`navigate`、`click`、`scrape`、`googlesearch`、`redditsearch`、`youtubesearch`、`youtubeinfo`、`youtuberinfo`、`googletrends`、`oldgoogletrends`、`googletrends_compare`、`oldgoogletrends_compare`、`close_auto_tabs` 等）。
## 可用工具

工具分两类：**协议原语**（通用指令，任何网站都能用）与**站点配方**（搜索/查询专用快捷指令，返回结构化 JSON）。

所有工具都通过 MCP 标准 JSON 传参，客户端按工具描述里的 schema 即可知道每个参数的类型、是否必填、默认值和可选值。下文中「必填」参数缺一不可；「可选」参数省略时使用默认值。

### 公共参数约定

| 参数 | 说明 |
|------|------|
| `tab_id` | 可选。指定操作哪个标签页；省略时操作当前激活页。配方返回的 `tab_id` 可直接用于后续链式操作（如把结果 `target` 喂给 `click`） |
| `target` / `by` / `index` | 元素定位三元组：`by` 取值 `css`（默认）/ `text` / `xpath`，`target` 是对应定位值，`index` 从 0 开始选第几个匹配 |
| `timeout` | 可选。等待元素出现或页面加载的最长毫秒数（如 `click` 默认 5000） |

### 站点配方

#### googlesearch

Google 搜索。复用当前标签页导航到搜索结果页，**不新建标签页**。

参数：

| 参数 | 类型 | 必填 | 默认 | 说明 |
|------|------|------|------|------|
| `query` | string | ✔ | — | 搜索关键词 |
| `tab_id` | int | — | 当前激活页 | 目标标签页 |

返回：`{ "tab_id": int, "results": [ { "title", "description", "url", "target" } ] }`。每条的 `target` 可直接喂给 `click`。

示例：

```json
{ "query": "Haze Seas" }
```

#### redditsearch

Reddit 搜索。直接导航到 Reddit 的 `/search/?q=` 结果页，不依赖首页交互，复用当前标签页、**不新建标签页**。参数与 `googlesearch` 一致（`query` 必填，`tab_id` 可选）。

返回：`{ "tab_id": int, "results": [ { "title", "description", "published", "published_at", "votes", "comments", "url", "target" } ] }`。`published` 为相对时间文本（如 `1mo ago`），`published_at` 为 ISO 时间戳；`votes` / `comments` 为整数（upvote / 评论数，取页面里的原始数值而非格式化文本）。结果页有两种渲染形态（带正文预览 / 仅标题），配方同时收取；无预览时 `description` 为 `null`。

#### xsearch

X(Twitter) 搜索推文。导航到 `x.com/search` 结果页，页面时间线是**虚拟滚动**（滚过的推文会从 DOM 移除），脚本边滚边收集、按 status id 去重，**耗时与 limit 成正比**。复用当前标签页、不新建标签页。**前提：浏览器内已登录 X**（与用户共用 profile），未登录报"登录墙"错误。

| 参数 | 类型 | 必填 | 默认 | 说明 |
|------|------|------|------|------|
| `query` | string | ✔ | — | 搜索关键词 |
| `filter` | string | — | `top` | 结果页 tab：`top` / `latest`（URL 参数 `f=live`）；传错直接报错并列出合法值 |
| `limit` | int | — | `20` | 最多返回条数（1–100；条数越多耗时越长） |
| `tab_id` | int | — | 当前激活页 | 目标标签页 |

返回：`{ "tab_id": int, "results": [ { "status_id", "url", "author": { "name", "handle", "avatar" }, "time_text", "text", "reply_count", "reply_count_text", "repost_count", "repost_count_text", "like_count", "like_count_text", "bookmark_count", "bookmark_count_text", "media_urls", "promoted", "truncated" } ], "complete": bool, "rounds": int }`。各 `*_count` 为解析后的整数（`1.2K`/`92M` 会换算），`*_text` 为页面原始文本；`promoted` 标记广告帖；`truncated` 表示该推文在搜索页被折叠（正文不全，全文用 `xtweetinfo`）。

示例：

```json
{ "query": "browser extension", "filter": "latest", "limit": 10 }
```

注意：

- **不提供 `target` 字段**（与 `redditsearch` 不同）：虚拟滚动下 article 序号滚两步就失效，后续操作用每条结果的 `url` 链式跳转。
- `complete` 表示是否有明确结束原因（拿满 `limit` 或确认到底）；超时中断为 `false`，已收到的部分照常返回。
- X 正在灰度的新版界面移除了全部 `data-testid`（配方退回结构锚点），搜索页无 `<time>` 元素，`time_text` 是相对时间文本；绝对时间用 `xtweetinfo`。
- 兼容两代 UI：老版 `data-testid` 选择器优先，新版退回结构锚点（头像 `img alt`、`/status/` 链接、互动按钮 `aria-label`）。

#### xuserinfo

X(Twitter) 用户资料：name / handle / bio / website / joined / 关注数 / 粉丝数 / 推文数 / 头像 / banner。导航到 `x.com/<handle>` 主页并提取头部，`posts_limit > 0` 时继续滚动收集最近推文。复用当前标签页。

| 参数 | 类型 | 必填 | 默认 | 说明 |
|------|------|------|------|------|
| `handle` | string | ✔ | — | 用户 handle（`nasa` 或 `@nasa`；非法 handle 报错） |
| `posts_limit` | int | — | `0` | 附带最近推文条数（0 = 只取资料；最大 50） |
| `tab_id` | int | — | 当前激活页 | 目标标签页 |

返回：`{ "tab_id": int, "user": { "handle", "name", "bio", "website", "joined_text", "following_count", "following_count_text", "followers_count", "followers_count_text", "posts_count", "posts_count_text", "avatar", "banner" }, "header_raw": str, "posts"?: [...] }`。`header_raw` 为主页头部原文（locale 无关兜底，location 等没有稳定锚点的字段直接读原文）；`posts` 仅在 `posts_limit > 0` 时出现，结构同 `xsearch` 的 `results`。

示例：

```json
{ "handle": "@nasa", "posts_limit": 5 }
```

注意：账号不存在 / 登录墙 / 资料区未加载分别返回明确的中文错误；计数锚点（`verified_followers` / `following` 链接）两代 UI 都在。

#### xtweetinfo

X(Twitter) 单条推文详情。导航到详情页并按"首个 status 链接 == 当前路径"定位主推文（主推文在 DOM 中序号不定），时间戳链接文本即绝对时间。`replies_limit > 0` 时继续滚动收集回复（回复区同样虚拟滚动）。复用当前标签页。

| 参数 | 类型 | 必填 | 默认 | 说明 |
|------|------|------|------|------|
| `url` | string | ✔ | — | 推文 URL 或路径（`https://x.com/<handle>/status/<id>`；`twitter.com` 域名与 `/photo/1` 等尾缀均可，查询串/`#fragment` 自动剥掉，解析不了报错） |
| `replies_limit` | int | — | `0` | 附带回复条数（0 = 只取主推文；最大 50） |
| `tab_id` | int | — | 当前激活页 | 目标标签页 |

返回：`{ "tab_id": int, "tweet": { "status_id", "url", "author": {...}, "time_text", "text", "reply_count", ..., "media_urls", "quoted": { "url", "handle", "text" }, "truncated" }, "complete": bool, "replies"?: [...] }`。详情页 `time_text` 为**绝对时间**（如 `9:27 AM · Dec 21, 2026`）；`quoted` 仅在有引用推文时出现；`replies` 仅在 `replies_limit > 0` 时出现，结构同 `xsearch` 的 `results`。

示例：

```json
{ "url": "https://x.com/NASA/status/1234567890", "replies_limit": 10 }
```

#### youtubesearch

YouTube 搜索，支持上传日期与优先顺序筛选。直接解析搜索结果页 HTML 内嵌的 `ytInitialData`（首屏约 20 条），不足 `max` 条时用页面里的 InnerTube API key/context 通过 continuation 续取（与 yt-dlp 同源）。**不依赖页面渲染与窗口可见性**：标签页在后台或被全屏应用遮挡时也照常拿满，不弹窗、不抢焦点、不用手动切过去。`duration` 取自接口的 `lengthText`，不会缺失。

参数：

| 参数 | 类型 | 必填 | 默认 | 说明 |
|------|------|------|------|------|
| `query` | string | ✔ | — | 搜索关键词 |
| `time` | string | — | `any` | 上传日期筛选：`any` / `today` / `week` / `month` / `year` |
| `sort` | string | — | `relevance` | 优先顺序：`relevance`（相关程度）/ `popularity`（热门程度） |
| `max` | int | — | `5` | 最多返回条数（至少 1；实测 `max=40` 约 3 秒返回） |
| `tab_id` | int | — | 当前激活页 | 目标标签页 |

返回：`{ "tab_id": int, "results": [ { "title", "channel", "views", "published", "duration", "url", "target" } ] }`。`published` / `duration` 为页面原始文本（如 `1 week ago` / `12:34`），按 URL 去重后截取前 `max` 条。

示例：

```json
{ "query": "rust programming", "time": "week", "sort": "popularity", "max": 10 }
```

注意：

- `time` / `sort` 传入不支持的值会**直接报错**（不静默忽略），错误信息会列出合法取值。
- 若页面数据缺失（如遇到验证墙 / consent 页）会返回明确错误提示。

#### youtubeinfo

获取指定 YouTube 视频的详情（字幕全文、URL、作者、时长、点赞/评论/订阅数）。直接解析视频页 HTML 内嵌的 `ytInitialPlayerResponse` / `ytInitialData`，评论数用 InnerTube `next` continuation 接口获取（不依赖滚动评论区）。**不依赖页面渲染与窗口可见性**，标签页在后台也能取到。

参数：

| 参数 | 类型 | 必填 | 默认 | 说明 |
|------|------|------|------|------|
| `url` | string | ✔ | — | 视频 URL 或 11 位视频 ID（`watch?v=` / `youtu.be` / `shorts` / `embed` / `live` 均可） |
| `tab_id` | int | — | 当前激活页 | 目标标签页 |

返回：`{ "tab_id": int, "video": { "url", "title", "author", "author_url", "duration", "duration_seconds", "like_count", "like_count_text", "comment_count", "comment_count_text", "subscriber_count", "subscriber_count_text", "captions": [...] } }`。各 `*_count` 为解析后的整数（`万`/`亿`/`K`/`M` 缩写会换算），`*_text` 为页面原始文本；`captions[]` 每项含 `language_code` / `name` / `kind` / `text`（字幕全文）/ `error`（单轨道失败原因，成功为 `null`）。

字幕说明：优先用页面内嵌的 `captionTracks`（timedtext json3）；若返回空（YouTube 对 `exp=xpe` 的轨道要求 PO token，页面内无法生成），按 yt-dlp 的做法改用 **android_vr 客户端**调 player API 取无 pot 要求的轨道。视频无字幕时 `captions` 为空数组，不报错。

示例：

```json
{ "url": "https://www.youtube.com/watch?v=rQ_J9WH6CGk" }
```

#### youtuberinfo

获取指定 YouTube 频道（youtuber）的视频列表：频道名、订阅数、视频名称/URL/观看数/时长/发布时间。直接解析频道 `/videos` 页 HTML 内嵌的 `ytInitialData`（首屏即含完整视频网格），不足 `max` 条时用页面里的 InnerTube API key/context 通过 `browse` continuation 续取（与 yt-dlp 同源）。**不依赖页面渲染与窗口可见性**：标签页在后台或被全屏应用遮挡时也照常拿满，不弹窗、不抢焦点、不用手动切过去。

参数：

| 参数 | 类型 | 必填 | 默认 | 说明 |
|------|------|------|------|------|
| `channel` | string | ✔ | — | 频道 URL（如 `https://www.youtube.com/@handle/videos`）或 handle（如 `@handle`；`/c/`、`/user/`、`/channel/UC...` 路径形式均可） |
| `max` | int | — | `10` | 最多返回视频条数（至少 1） |
| `tab_id` | int | — | 当前激活页 | 目标标签页 |

返回：`{ "tab_id": int, "channel": { "name", "url", "subscriber_count", "subscriber_count_text" }, "videos": [ { "title", "url", "views", "views_count", "duration", "published", "target" } ] }`。`subscriber_count` / `views_count` 为解析后的整数（`万`/`亿`/`K`/`M` 缩写会换算），`*_text` / `views` 为页面原始文本（如 `2.34万位订阅者` / `1.2万次观看`）；`duration` / `published` 为原始文本（如 `12:34` / `2 months ago`）；每条的 `target` 可直接喂给 `click` 打开视频。

示例：

```json
{ "channel": "https://www.youtube.com/@xiaojunpodcast/videos", "max": 10 }
```

注意：视频条目与订阅数均兼容新旧版频道页结构——视频条目旧版为 `videoRenderer` / `gridVideoRenderer`、2026 年新版为 `lockupViewModel`（`richItemRenderer` + `lockupViewModel`）；订阅数为 `c4TabbedHeaderRenderer` 与新版 `contentMetadataViewModel`。频道页数据在部分会话/变体下会把超长标题截断，配方会用 YouTube 官方 oEmbed 接口兜底校验，把疑似截断的标题替换成完整标题。若页面数据缺失（如频道不存在 / 验证墙 / consent 页）会返回明确错误提示。

#### googletrends

单关键词 Google Trends 查询，自动翻页拿完整趋势序列 + 热门/上升查询 + 区域热度。**每次查询会新建一个标签页**，流程收尾时请调用 `close_auto_tabs` 清理。

采集策略：趋势线/区域随页面加载取数；热门/上升查询卡片要进入视口才挂载，**挂载时才发数据请求**（先空骨架，拿到响应才填充，总数也会从占位值变成真实值）。配方打开页面后立即滚到查询卡片（尽早触发请求）并关掉滚动容器的平滑动画，按状态等待内容（区域榜先就绪先采，与查询数据的等待重叠），再用页面自带的 `第 X – Y 行（共 N 行）` 翻完纯前端分页。典型耗时 10–14s，图表始终不出现时会换新标签页重试一次。

参数：

| 参数 | 类型 | 必填 | 默认 | 说明 |
|------|------|------|------|------|
| `query` | string | ✔ | — | 关键词 |
| `date` | string | — | `today 1-m` | 时间范围：`today 1-m` / `today 3-m` / `today 12-m` / `today 5-y` / `all` |
| `geo` | string | — | `Worldwide` | 地区代码（如 `US`、`CN`），不区分大小写 |

返回：`{ "tab_id": int, "query": str, "date": str, "geo": str, "trend": [...], "top": [...], "rising": [...], "regions": [...], "top_table_available": bool, "rising_table_available": bool, "tables_available": bool, "regions_available": bool, "hydration": {...} }`。`*_table_available` 表示页面对应表格已成功读取，表格存在但没有行时仍为 `true`；这与页面未显示/无法读取表格的状态不同。`hydration` 带各阶段页面年龄、分页次数与 `complete` 完整性标记，便于排查慢请求。

- `top` / `rising`：热门/上升查询，每条 `{ rank, query, interest, change }`，自动翻完所有分页（一般各 25–50 条）
- `regions`：按地区显示的搜索热度，每条 `{ rank, region, geo_code, interest }`（`geo_code` 为 ISO 地区码），同样自动翻完分页（实测可达 56 条）

#### oldgoogletrends

经典版（Gemini 改版前）Google Trends 单关键词查询，自动打开带 `legacy` 参数的 `/trends/explore` 页面，读取页面 DOM，通过热门/上升切换控件和分页按钮采集榜单，不主动请求 API。每次新建标签页，收尾时调用 `close_auto_tabs` 清理。

| 参数 | 类型 | 必填 | 默认 | 说明 |
|------|------|------|------|------|
| `query` | string | ✔ | — | 单个非空关键词，不支持逗号分隔的对比 |
| `date` | string | — | `today 1-m` | `now 7-d`（过去 7 天）、`now 1-d`、`now 1-h`、`today N-d/N-m/N-y`、`all` 或 `YYYY-MM-DD YYYY-MM-DD`；无效格式报错 |
| `geo` | string | — | `Worldwide` | 全球可用 `Worldwide` 或空字符串；地区代码如 `US` / `CN`，不区分大小写 |

示例参数：`{"query":"ai image detector","date":"now 7-d","geo":"Worldwide"}`。

返回 `{ tab_id, query, date, geo, trend[], top[], rising[], regions[], top_table_available, rising_table_available, tables_available, regions_available }`：

- `trend` 每条 `{ date, value }`，直接读取图表的无障碍数据表，`date` 保留页面时间标签（不推算 UTC 时间或缺失年份）；非数值热度返回 `null` 并保留 `value_text`。
- `top` / `rising` 每条 `{ rank, query, interest, change }`，通过页面切换及翻页取得完整榜单。上升查询的 `interest` 为 `null`，`change` 为增长百分比或 `breakout`；热门查询的 `change` 为 `null`。
- `regions` 每条 `{ rank, region, geo_code, interest }`，保留页面显示的顺序，页面未提供地区码时 `geo_code` 为 `null`。
- `*_available` 表示读取成功，正常空榜单仍为 `true`；`tables_available` 表示至少一张查询榜单读取成功。加载、切换或分页失败返回 `errors` 及对应 `false`，可能附已采集的部分行；趋势表格读取失败则报错。页面明确显示无数据或禁用某类查询选项时才视为正常空数据。

原有 `googletrends` 和 `googletrends_compare` 继续使用新版页面配方；`oldgoogletrends_compare` 是经典版的对比查询。

#### googletrends_compare

多关键词走势对比，共享 0-100 刻度。只读首屏多折线图，不滚动页面（旧版会等 2–3s 再匀速滚 5s）；按状态等 N 条折线出现，典型 6–13s。同样会新建标签页，收尾时用 `close_auto_tabs` 清理。

参数：

| 参数 | 类型 | 必填 | 默认 | 说明 |
|------|------|------|------|------|
| `terms` | string[] | ✔ | — | 要对比的关键词列表（2 个及以上效果最好） |
| `date` | string | — | `today 1-m` | 同 `googletrends` |
| `geo` | string | — | `Worldwide` | 同 `googletrends` |

返回：`{ "tab_id": int, "terms": [...], "date": str, "geo": str, "series": [{ "term": str, "trend": [{ "date": str, "value": int }] }], "hydration": {...} }`；`hydration` 含折线出现时间、点数和耗时。

#### oldgoogletrends_compare

经典版（legacy）多关键词走势对比，共享 0-100 刻度，支持 `now 7-d` 等经典版时间范围。打开带 `legacy` 参数的 `/trends/explore` 对比页，读取趋势表格（表头 `x + y1..yN`，词序与 `terms` 一致），不返回热门/上升表。每次新建标签页，收尾时调用 `close_auto_tabs` 清理。

| 参数 | 类型 | 必填 | 默认 | 说明 |
|------|------|------|------|------|
| `terms` | string[] | ✔ | — | 要对比的关键词列表（2 个及以上效果最好，最多 5 个；单个词内不能含逗号） |
| `date` | string | — | `today 1-m` | 同 `oldgoogletrends`（`now 7-d` / `now 1-d` / `today N-d/N-m/N-y` / `all` / `YYYY-MM-DD YYYY-MM-DD`） |
| `geo` | string | — | `Worldwide` | 同 `oldgoogletrends` |

示例参数：`{"terms":["coffee","tea"],"date":"now 7-d","geo":"Worldwide"}`。

返回 `{ tab_id, terms, date, geo, series[] }`：`series` 每项 `{ term, trend[] }`，`trend` 每条 `{ date, value }`，`date` 保留页面时间标签（如 `10月10日 13:00`）；无数据词整列为 `0`；页面提示数据不足时各词 `trend` 为空数组并附 `note`。

### 协议原语

每个工具的参数同样通过 MCP schema 暴露，速查如下（`tab_id`、`target`/`by`/`index` 见上方公共约定，不重复列出）：

| 工具 | 用途 | 主要参数 |
|------|------|----------|
| `list_tabs` | 列出所有标签页 | 无 |
| `new_tab` | 新建标签页 | `url` |
| `activate_tab` | 切换到指定标签页并聚焦窗口 | `tab_id` |
| `close_tab` | 关闭标签页（默认当前激活页） | `tab_id` |
| `close_auto_tabs` | 关闭本会话（当前 MCP 进程）自动打开的标签页（`new_tab` / `click --new-tab` / `googletrends` 创建的），不影响其他会话 | 无 |
| `close_agent_window` | 关闭本会话的专用浏览器窗口（连同窗口内所有标签页），释放资源；任务执行完毕后调用，不影响其他会话的窗口 | 无 |
| `navigate` | 导航到指定 URL 并等待加载完成 | `url`（必填）、`tab_id` |
| `get_page_content` | 读取页面标题 / URL / 文本 | `tab_id` |
| `get_page_markdown` | 把页面内容转换为标准 Markdown（默认自动提取正文） | `url`、`selector`、`full`、`tab_id` |
| `get_a11y_tree` | 读取页面 a11y tree（无障碍树），可交互节点带 `target` 可直接喂给 `click` / `set_value` 等 | `include_hidden`、`max_nodes`（默认 500）、`tab_id` |
| `screenshot` | 截取页面可见区域截图，返回标准 MCP 图片块（agent 直接查看）+ 文本元信息块 | `format`（`png`/`jpeg`）、`quality`（JPEG 0-100）、`foreground`（先拉前台再截）、`tab_id` |
| `scrape` | 按 CSS 选择器提取结构化数据 | `item`（必填，结果容器选择器）、`fields`（字段映射：`字段名: "选择器[@属性]"`）、`title` / `link` / `desc`、`timeout`、`tab_id` |
| `run_script` | 在页面执行任意 JS 表达式，返回 JSON 序列化结果 | `code`（必填）、`tab_id` |
| `click` | 点击匹配定位的元素 | `target`（必填）、`by`、`index`、`timeout`（默认 5000ms）、`new_tab`（锚点在新标签页打开，默认 false）、`tab_id` |
| `click_at` | 按页面坐标点击 | `x`、`y`（必填）、`tab_id` |
| `press_key` | 模拟按键（Enter / Escape / a / F5 等，支持修饰键） | `key`（必填，KeyboardEvent.key 值）、`modifiers`、`target`/`by`/`index`、`wait_load`（按键后等待加载）、`tab_id` |
| `scroll` | 滚动窗口或指定容器 | `dx`、`dy`、`target`/`by`/`index`、`smooth`、`tab_id` |
| `set_value` | 设置 input / textarea / contenteditable 的值 | `target`（必填）、`value`（必填）、`by`、`index`、`tab_id` |
| `upload_file` | 把本地文件填入 `<input type=file>`（表单上传） | `target`（必填）、`files`（必填，本地路径数组，总大小上限 30 MB）、`by`、`index`、`tab_id` |
| `check` | 勾选 / 取消 checkbox 或 radio | `target`（必填）、`checked`（默认 true）、`by`、`index`、`tab_id` |
| `select_option` | 选中 `<select>` 的某个选项 | `target`（必填）、`option_value` / `option_text` / `option_index`（三选一）、`by`、`index`、`tab_id` |
| `clear` | 清空 input / textarea / contenteditable | `target`（必填）、`by`、`index`、`tab_id` |
| `get_value` | 读取元素当前值（用于验证） | `target`（必填）、`by`、`index`、`tab_id` |

#### get_page_markdown

把指定页面内容转换成标准 Markdown（GFM：标题 / 段落 / 列表 / 表格 / 代码块 / 引用块 / 链接 / 图片 / 加粗 / 斜体 / 删除线 / 行内代码）。转换在页面内直接遍历渲染后的 DOM，SPA 动态渲染的内容也会包含；自动跳过脚本、隐藏元素与表单控件，链接/图片转成绝对 URL。默认用 Readability 自动提取主内容，去掉导航 / 页脚 / 相关文章等噪音；提取不到时退回整页。

参数：

| 参数 | 类型 | 必填 | 默认 | 说明 |
|------|------|------|------|------|
| `url` | string | — | 当前标签页 | 可选；先导航到该 URL 并等待加载完成，再转换 |
| `selector` | string | — | 自动提取 | 可选；只转换匹配该 CSS 选择器的容器（如 `article` / `#content`），优先级最高 |
| `full` | boolean | — | `false` | 可选；跳过正文自动提取，转换整个页面 |
| `tab_id` | int | — | 当前激活页 | 目标标签页 |

返回：`{ "tab_id": int, "title": string, "url": string, "markdown": string }`。

#### get_a11y_tree

读取页面 a11y tree（无障碍树），适合需要与页面交互（点击 / 填表 / 选择 / 勾选）前先了解页面结构、找出可点击或可填写的元素的场景。

参数：

| 参数 | 类型 | 必填 | 默认 | 说明 |
|------|------|------|------|------|
| `include_hidden` | boolean | — | `false` | 是否包含隐藏元素（`hidden` / `display:none` / `visibility:hidden` / `aria-hidden`） |
| `max_nodes` | int | — | `500` | 最多返回节点数（范围 10-5000），防止大页面输出过大 |
| `tab_id` | int | — | 当前激活页 | 目标标签页 |

返回：`{ "tab_id": int, "title": string, "url": string, "count": int, "nodes": [...] }`。`nodes` 为扁平节点列表，每项含 `role`（无障碍角色）/ `name`（可访问名称）/ `value`（输入类当前值，select 为选中项文本，无则 `null`）/ `states`（`enabled` / `disabled` / `checked` / `unchecked` / `expanded` / `collapsed` / `required` / `readonly` / `selected` 等）/ `depth`（DOM 深度，可还原树形）/ `tag`；heading 额外带 `level`。**可交互节点**（button / link / textbox / searchbox / checkbox / radio / combobox / listbox / slider 等）带 `target`，可直接喂给 `click` / `set_value` / `check` / `select_option` / `clear` / `get_value`。

角色与名称优先用 Chrome 的 `computedRole` / `computedName`（Chrome 135+），低版本自动回退到标签/属性推断；只遍历 light DOM，不穿透 iframe 与 shadow DOM（与元素定位行为一致）。

示例（配合交互）：

```
1. get_a11y_tree → 找到 role=textbox、name=用户名 的节点，取其 target
2. set_value → target 填上一步的 target，value 填用户输入
3. get_a11y_tree（可选，验证）或 click 提交按钮
```

#### screenshot

截取页面可见区域截图（默认当前激活标签页 / agent 专用窗口激活页）。返回 **两个内容块**：

- **标准 MCP 图片块**（`type: image`）：MCP client 会把它自动转成模型 API 的图片输入，**agent 可直接查看**，无需自行解码
- **文本元信息块**：`{ "tab_id": int, "url": string, "title": string, "mime": "image/png", "format": "png", "width": int, "height": int, "size": int }`

基于 `chrome.tabs.captureVisibleTab`，捕获的是目标标签页所在窗口的**可见区域**（viewport），不含视口外的内容——需要看页面其他部分时先 `scroll` 再截。

参数：

| 参数 | 类型 | 必填 | 默认 | 说明 |
|------|------|------|------|------|
| `tab_id` | int | — | 当前激活页 | 目标标签页；若不是其窗口的激活页会先激活（不抢 OS 焦点） |
| `format` | string | — | `png` | 图片格式：`png` / `jpeg` |
| `quality` | int | — | `90` | JPEG 质量 0-100（仅 `jpeg` 有效） |
| `foreground` | boolean | — | `false` | 先把目标窗口拉到 OS 前台再截；窗口被其他应用完全遮挡时截到的可能是遮挡内容，需要此参数 |

## 多 agent / 多客户端使用

server 对所有 MCP 会话统一限制并发：最多同时执行 3 个任务；同一个浏览器窗口同时只执行 1 个任务。支持 `window_id` 的工具可以显式选择窗口；`list_windows` 查看窗口，`new_window` 创建窗口，`close_window` 关闭窗口。一个 agent 可以把任务分配到多个窗口，多个 agent 也可以轮流使用同一个窗口。等待忙窗口的任务不占用全局执行名额。

站点配方会自动建立任务租约，覆盖完整的导航、等待和提取流程，结束后才释放窗口和全局名额；普通单步工具调用锁定窗口直到响应返回。

跨多次工具调用的流程可先用 `begin_task({window_id, agent_id?})` 获得 `task_id`，再把 `task_id` 传给点击、导航、脚本或配方等工具；完成时调用 `end_task`，取消用 `cancel_task`，查询用 `task_status`。相同任务的多条指令也会顺序执行。已获得额度的空闲租约 60 秒后回收。

超时、取消和断线只会立即取消排队工作，在途浏览器操作继续占用资源直到确认结束。若扩展 service worker 重启后执行结果无法确认，会保留该资源；手动关闭相应窗口后释放。升级时须同时重建 Rust 程序并重新加载新扩展。

- 每个 `bridge-mcp` 进程启动时生成独立身份（`mcp-<pid>-<nanos>`）
- 每个身份默认对应一个**独立浏览器窗口**：首次需要时惰性创建（`focused: false`），之后复用；传入 `window_id` 后可显式使用其他窗口
- 不带 `tab_id` 的操作默认落在该 agent 专用窗口的激活页；`new_tab` / `click --new-tab` 也开在专用窗口里
- `activate_tab` 对专用窗口内的标签页只切换标签、不聚焦窗口（手动指定的普通窗口仍会聚焦）
- `new_tab` / `click --new-tab` 创建的标签页会记录创建者；`close_auto_tabs` **只清理本进程创建的标签页**，不会误关其他 agent 正在用的
- 任务执行完毕后调用 `close_agent_window` **关闭自己的专用窗口**（连同窗口内所有标签页），释放资源；不影响其他 agent 的窗口
- CLI 的 `close-auto-tabs` 是人工管理入口，清理全部自动标签页
- 多个 agent 可以同时连同一个 server（请求 id 唯一，不会串线）

## Chrome 生命周期

`bridge-mcp` 可以在需要时拉起 Chrome，但 MCP 会话结束、server 断开或单个 agent 空闲时都不会退出整个共享浏览器。agent 可通过 `close_window` / `close_agent_window` 显式关闭窗口，容量不足时 server 也会淘汰窗口。传输断开后会重新连接供后续调用使用；扩展不缓存已完成结果，结果丢失时由调用方重新发起请求。新请求仍需等待同一窗口中的旧操作实际结束。

## 常见问题

**`run_script` 报 "chrome.userScripts 不可用"**

Chrome 138+ 需要在扩展详情页打开「允许用户脚本」开关（见上文第 3 步）。

**改了扩展代码不生效**

重新 `pnpm build` 后，到 `chrome://extensions` 点扩展卡片上的刷新图标；`run_script` 相关改动可能还需要刷新一次已打开的页面。

**agent 说连不上 / 工具调用超时**

- 确认扩展已加载且「允许用户脚本」已开
- Chrome 没在运行也没关系：首次工具调用会自动拉起默认 Chrome 并等待扩展连上（最长约 30 秒）
- 首次调用会自动拉起 server，稍等几秒重试
- 换端口：`BRIDGE_SERVER=ws://127.0.0.1:9226` 环境变量（server 端用 `BRIDGE_PORT`）
- 用 HTTP 传输时 server 不会被自动拉起：先手动启动 `bridge-server`，再确认 `curl http://127.0.0.1:9226/health` 返回 200

**标签页 / 窗口堆积**

站点配方在成功、失败或换页重试时都保留页面。整个流程结束后，agent 调用 `close_auto_tabs` 清理本会话自动打开的标签页，或用 `close_agent_window` 关闭整个专用窗口。server 根据关闭结果移除相应记录，释放容量。

server 在新建资源前检查容量。标签页满 10 个时淘汰最久未使用的 5 个，新建窗口时若已有 5 个窗口则淘汰最久未使用的 3 个。正在使用的页面也可能被淘汰。此外 server 每 30 秒扫描一次**空闲回收**：超过 10 分钟未被任何指令使用的自建标签页会被自动关闭（运行中任务占用的窗口及其当前页面豁免），不必依赖 `close_auto_tabs` 也能回收任务残留。
