# Browser Bridge

通过 WebSocket 把本地工具和真实浏览器连接起来的桥，不需要 CDP。

扩展安装在浏览器里，作为"手"；server 是本地的 WebSocket 枢纽；client 是发指令的入口（Rust CLI），也可通过 bridge-mcp 暴露给 Claude / Cursor 等 agent。

## 项目结构

| 目录 | 技术 | 职责 |
|------|------|------|
| `extension/` | Vue 3 + TypeScript（WXT / Manifest V3） | 安装在浏览器里，执行指令 |
| `server/` | Rust（tokio + tokio-tungstenite） | WebSocket 枢纽，路由指令与响应；可选内置 MCP over HTTP |
| `client/` | Rust CLI（clap） | 发指令、打印结果 |
| `bridge-core/` | Rust 共享库 | 传输层（连接/自动拉起/重连）、元素定位、站点配方 |
| `bridge-mcp/` | Rust（rmcp，MCP server） | 把全部指令暴露为 MCP tools（stdio；`bridge-server` 复用同一套工具提供 HTTP 传输） |

## 快速开始

### 1. 启动 server

推荐用管理脚本后台常驻（server **不会自动退出**，多个 agent 共享同一个进程）：

```sh
./scripts/build.sh              # 首次先构建
./scripts/server.sh start       # 后台启动（start|stop|restart|status|logs）
./scripts/server.sh status
```

也可以前台跑，方便看日志：

```sh
cd server
cargo run            # 默认监听 ws://127.0.0.1:9225（MCP over HTTP 另开 9226）
# 换端口：BRIDGE_PORT=9226 cargo run
# 关闭 HTTP MCP：BRIDGE_HTTP_PORT=0 cargo run
```

### 2. 加载插件

```sh
cd extension
pnpm install
pnpm dev             # 会自动打开 Chrome 并加载开发版插件
```

也可以 `pnpm build` 后，在 `chrome://extensions` 打开"开发者模式"，加载 `extension/dist/chrome-mv3` 目录。

点击扩展弹窗里的「任务面板」，或从 Chrome 侧边栏打开 Browser Bridge，可以看到**当前窗口**里正在执行和排队的任务。排队数据在 bridge-server 上，server 与扩展需要一起升级。

### 3. 使用 client

client 连接失败时会**自动拉起 bridge-server**（需要已构建的二进制，可用 `BRIDGE_SERVER_BIN` 指定路径）；插件断线后按 500ms→5s 退避自动重连。

```sh
cd client
cargo run -- list-tabs
cargo run -- --window 5 list-tabs
cargo run -- navigate https://example.com
cargo run -- click '#submit'
cargo run -- set_value '#username' alice
cargo run -- upload-file '#avatar' ./avatar.png
cargo run -- scrape 'div.card' --fields 'name:.name,price:.price,img:img@src'
cargo run -- querydomains 'browserbridge'
cargo run -- googlesearch 'Haze Seas'
cargo run -- redditsearch 'rust programming'
cargo run -- xsearch 'browser extension' --filter latest --max 10
cargo run -- xuserinfo '@nasa' --posts 5
cargo run -- xtweetinfo 'https://x.com/NASA/status/1234567890' --replies 10
cargo run -- youtubesearch 'rust programming' --time week --sort popularity --max 10
cargo run -- youtubeinfo 'https://www.youtube.com/watch?v=rQ_J9WH6CGk'
cargo run -- youtuberinfo 'https://www.youtube.com/@xiaojunpodcast/videos'
cargo run -- youtuberinfo '@xiaojunpodcast' --max 20
cargo run -- googletrends 'ai image' --date 'today 1-m' --geo Worldwide
cargo run -- oldgoogletrends 'ai image detector' --date 'now 7-d' --geo Worldwide
cargo run -- googletrends-compare 'ai image' 'GPTs' --date 'today 1-m'
cargo run -- oldgoogletrends-compare 'coffee' 'tea' --date 'now 7-d'
cargo run -- get-page-markdown --url https://example.com
cargo run -- get-a11y-tree
cargo run -- screenshot --out shot.png
```

### 指令速查表

| 指令 | 作用 |
|------|------|
| `list-tabs` | 列出所有标签页 |
| `new-tab [url]` | 新建标签页（可指定 URL） |
| `activate-tab --tab <id>` | 切换标签页并聚焦窗口 |
| `close-tab [--tab <id>]` | 关闭标签页（默认当前激活页） |
| `close-auto-tabs` | 关闭 bridge 自动打开的全部标签页（不碰手动开的） |
| `navigate <url>` | 导航并等待页面加载完成 |
| `click <target> [--new-tab]` | 点击匹配定位的元素（锚点默认当前标签页打开） |
| `click-at <x> <y>` | 按坐标点击 |
| `press-key <key>` | 模拟按键（支持修饰键、`--wait-load`） |
| `scroll --dx --dy` | 滚动窗口或指定容器 |
| `set-value <target> <value>` | 设置 input/textarea/contenteditable 的值 |
| `upload-file <target> <file>...` | 把本地文件填入 `<input type=file>`（总大小上限 30 MB，可多个文件） |
| `check <target>` | 勾选/取消 checkbox、radio |
| `select-option <target> --text/--value/--option-index` | 选中下拉项 |
| `clear <target>` | 清空输入类元素 |
| `get-value <target>` | 读取元素当前值 |
| `scrape <item> --fields '...'` | 按选择器提取结构化数据 |
| `run-script '<js>'` | 页面里执行任意 JS，返回 JSON |
| `get-page-content` | 读取页面标题/URL/文本 |
| `get-page-markdown [--url <url>] [--selector <css>] [--full]` | 把页面内容转换成标准 Markdown（默认自动提取正文，去掉导航/页脚等噪音） |
| `get-a11y-tree [--include-hidden] [--max-nodes <n>]` | 读取页面 a11y tree，可交互节点（按钮/链接/输入框等）带 `target` 可直接喂给 `click` / `set_value` |
| `screenshot [--tab <id>] [--format png\|jpeg] [--quality <0-100>] [--out <file>] [--foreground]` | 截取页面可见区域截图，返回 base64 data URL；`--out` 直接保存为文件 |
| `googlesearch '<关键词>'` | Google 搜索，输出 `{ tab_id, results }` |
| `redditsearch '<关键词>'` | Reddit 搜索，输出 `{ tab_id, results }` |
| `xsearch '<关键词>' [--filter top\|latest] [--max]` | X(Twitter) 搜索推文，输出 `{ tab_id, results, complete }`（author/time_text/text/互动数/media_urls/url；页面为虚拟滚动，条数越多耗时越长） |
| `xuserinfo '<handle>' [--posts <n>]` | X(Twitter) 用户资料：name/bio/粉丝数/关注数/推文数/头像，`--posts` 附带最近推文 |
| `xtweetinfo '<推文URL>' [--replies <n>]` | X(Twitter) 单条推文详情：绝对时间/正文/互动数/媒体/引用推文，`--replies` 附带回复 |
| `youtubesearch '<关键词>' [--time] [--sort] [--max]` | YouTube 搜索，支持上传日期 / 优先顺序筛选，最多返回 `--max` 条（默认 5），输出 `{ tab_id, results }` |
| `youtubeinfo '<视频URL或ID>'` | 获取指定 YouTube 视频详情：字幕全文、URL、作者、时长、点赞/评论/订阅数，输出 `{ tab_id, video }` |
| `youtuberinfo '<频道URL或handle>' [--max]` | 获取指定 YouTube 频道（youtuber）的视频列表：频道名、订阅数、视频名称/URL/观看数/时长/发布时间，最多返回 `--max` 条（默认 10），输出 `{ tab_id, channel, videos }` |
| `googletrends '<关键词>' [--date] [--geo]` | Google Trends，输出 `{ tab_id, trend[], top[], rising[], regions[] }` |
| `oldgoogletrends '<关键词>' [--date] [--geo]` | 经典版 Google Trends（legacy），读取页面趋势表格 + 完整热门/上升查询 + 地区热度 |
| `googletrends-compare <词1> <词2>... [--date] [--geo]` | Google Trends 多词对比，输出 `{ series[] }` |
| `oldgoogletrends-compare <词1> <词2>... [--date] [--geo]` | 经典版 Google Trends（legacy）多词对比，共享 0-100 刻度，支持 `now 7-d`，输出 `{ series[] }` |
| `querydomains '<关键词>' [--tlds 'com,ai,xyz']` | Query.Domains 批量查域名注册情况与价格，输出 `{ results[] }`（每项含 domain / tld / status / available / price / badges） |

多数指令支持 `--tab <id>` 指定标签页，默认操作当前激活页。

**标签页管理**：`click` 点击锚点链接默认在当前标签页打开（自动覆盖 `target="_blank"`），需要新开时用 `--new-tab`（由扩展创建标签页，响应会返回新标签页的 `tab_id`，便于链式操作）。`new-tab` 指令和 `click --new-tab` 打开的标签页都会被扩展记录，流程结束后可用 `close-auto-tabs` 一键清理，不会误关你手动打开的标签页。

**页面保留与回收**：CLI 和 MCP 的站点配方在成功、失败或换页重试时都保留标签页，方便复用 `tab_id` 或排查失败原因。server 统一管理 Bridge 创建的资源。新建前，若已有 10 个标签页，淘汰最久未使用的 5 个。新建窗口前，若已有 5 个窗口，淘汰最久未使用的 3 个。淘汰时没有在用保护。任务结束后残留的标签页由 server 的**空闲回收**兜底：超过 10 分钟未被任何指令使用的自建标签页周期性自动关闭（运行中任务占用的窗口及其当前页面豁免），窗口内最后一个标签页被回收后窗口随之关闭。

### close-auto-tabs

可由 CLI 手动调用，或由 agent 在整个流程收尾时调用。server 按关闭结果释放容量。CLI 与 MCP 的清理范围不同。

- **MCP（`close_auto_tabs` 工具）**：每个 MCP 进程启动时生成独立身份（`mcp-<pid>-<nanos>`），只清理**本进程创建**的标签页，不会误关其他 agent 正在用的标签页；任务结束后可再调 `close_agent_window` 关闭自己的专用窗口（连同窗口内标签页一并释放）
- **CLI（`close-auto-tabs`）**：作为人工管理入口，清理全部自动标签页（不管是谁创建的）

**会被清理的**：`new-tab` 指令和 `click --new-tab` 创建的标签页（扩展记录在 `chrome.storage.session`，service worker 重启不丢）。例如 `googletrends` 每次查询都会新开一个标签页，跑完后清理效果最明显：

```sh
cargo run -- googletrends 'ai image'
cargo run -- close-auto-tabs   # 关闭刚才 googletrends 开的标签页
```

手动打开的标签页不在清理范围内。`navigate` / `googlesearch` / `redditsearch` 复用标签页时不会改变它原有的清理归属。

### get-page-markdown

把页面内容转换成标准 Markdown，输出 `{ tab_id, title, url, markdown }`。转换在页面内直接遍历渲染后的 DOM，SPA 动态渲染的内容也会包含；自动跳过脚本、隐藏元素与表单控件，链接/图片转成绝对 URL。转换核心基于开源 [Turndown](https://github.com/mixmark-io/turndown) + [@joplin/turndown-plugin-gfm](https://github.com/laurent22/joplin/tree/dev/packages/turndown-plugin-gfm)（GFM 表格 / 删除线 / 任务列表），正文提取用 [@mozilla/readability](https://github.com/mozilla/readability)（Firefox 阅读模式同款）。

```sh
cargo run -- get-page-markdown                                  # 当前标签页（自动提取正文）
cargo run -- get-page-markdown --url https://example.com/docs   # 先导航再转换
cargo run -- get-page-markdown --selector article               # 只转换 article 容器
cargo run -- get-page-markdown --full                           # 跳过提取，转换整页
cargo run -- get-page-markdown --selector '#content' --tab 7    # 指定标签页 + 指定容器
```

- `--url`：可选，先导航到该 URL 并等待加载完成，再转换。
- 默认行为：用 Readability 自动提取主内容（去掉导航 / 页脚 / 相关文章等噪音），提取不到或内容过少时退回整页转换。
- `--selector`：可选，只转换匹配该 CSS 选择器的容器（如 `article` / `#content`），优先级最高。
- `--full`：可选，跳过正文自动提取，转换整个页面。

### get-a11y-tree

读取页面 a11y tree（无障碍树），返回 `{ tab_id, title, url, count, nodes[] }`。适合需要与页面交互（点击 / 填表 / 选择 / 勾选）前先了解页面结构、找出可交互元素的场景——比 `get-page-content` 的纯文本更能回答"页面上有什么按钮、输入框、下拉框"：

```sh
cargo run -- get-a11y-tree
cargo run -- get-a11y-tree --max-nodes 1000   # 大页面放宽上限
cargo run -- get-a11y-tree --include-hidden    # 连隐藏元素一起返回
```

`nodes` 是扁平节点列表，每项含 `role`（无障碍角色）/ `name`（可访问名称）/ `value`（当前值）/ `states`（enabled / disabled / checked / expanded 等）/ `depth`（DOM 深度）/ `tag`；可交互节点额外带 `target`，可直接喂给 `click` / `set_value` / `check` / `select_option` / `clear` / `get_value`：

```sh
cargo run -- click '#submit'              # target 直接可用
```

- `--include-hidden`：可选，默认只返回可见元素；开启后包含 `hidden` / `display:none` / `visibility:hidden` / `aria-hidden` 的元素。
- `--max-nodes`：可选，最多返回节点数（默认 500，范围 10-5000），防止大页面输出过大。
- 角色与名称优先用 Chrome 的 `computedRole` / `computedName`（Chrome 135+），低版本自动回退到标签/属性推断；只遍历 light DOM，不穿透 iframe 与 shadow DOM（与元素定位行为一致）。

### screenshot

截取页面可见区域截图，协议输出 `{ tab_id, url, title, mime, format, width, height, size, data }`，`data` 是完整 base64 data URL（`data:image/png;base64,...` / `data:image/jpeg;base64,...`）。MCP 的 `screenshot` 工具会把图片作为**标准 MCP 图片块**返回（另附文本元信息块），agent 可直接查看、无需自己解码：

```sh
cargo run -- screenshot                                # 当前激活页，PNG
cargo run -- screenshot --format jpeg --quality 80     # JPEG，质量 80
cargo run -- screenshot --out shot.png                 # 解码保存为文件（--out 时打印摘要，不输出大段 base64）
cargo run -- screenshot --tab 7 --out shot.jpg         # 指定标签页
cargo run -- screenshot --foreground --out shot.png    # 先把目标窗口拉到前台再截（避免被遮挡时截到别的内容）
```

- 基于 `chrome.tabs.captureVisibleTab`，捕获的是目标标签页所在窗口的**可见区域**（viewport），不含视口外的内容——需要看页面其他部分时先 `scroll` 再截。
- 目标标签页若不是其窗口的激活页会先激活（不抢 OS 焦点，agent 专用窗口照常工作）。
- `--format`：`png`（默认）/ `jpeg`；`--quality`：JPEG 质量 0-100（默认 90，仅 jpeg 有效）。
- `--foreground`：默认关闭。窗口被其他应用完全遮挡时，`captureVisibleTab` 截到的可能是遮挡内容，加 `--foreground` 会把目标窗口拉到 OS 前台再截。
- `--out`：把 data URL 解码写入指定文件（自动创建父目录）；省略时直接打印完整 data URL。
- 只截可见区域、不滚动拼接整页：这是 `captureVisibleTab` 的能力边界（本项目不依赖 CDP）。

### googlesearch

Google 搜索专用快捷指令，输出 `{ "tab_id": ..., "results": [...] }`，`tab_id` 是搜索所在标签页（供后续指令链式操作），`results` 每项含 `title` / `description` / `url` / `target`：

```sh
cargo run -- googlesearch 'Haze Seas'
```

`target` 是可直接喂给 `click` 的元素定位（`{ by, value, index }`），方便后续点击某个结果。实现是 client 侧的"站点配方"：用通用原语 `navigate` + `scrape` 编排，选择器作为常量集中在 client 里（`#rso > div` 容器、`data-sncf='1'` 描述等），扩展与协议保持通用。

### querydomains

Query.Domains 域名批量查询，按关键词同时检查多个 TLD 的注册情况与注册价格，输出 `{ tab_id, query, tlds, complete, results[] }`：

```sh
cargo run -- querydomains 'browserbridge'
cargo run -- querydomains 'browserbridge' --tlds 'dev,cloud,blog'   # 自定义 TLD（默认 14 个，最多 20 个）
```

`results` 每项含 `domain` / `tld` / `status`（`available` / `unavailable` / `uncertain`）/ `available`（布尔）/ `price`（可用时的注册价，如 `3 USD`，不可用时为 `null`）/ `badges`（原始徽标：价格、注册年份、`29 days ago` 等）。实现是导航到首页 → 每次都打开 TLD 自定义模态框显式写入后缀（站点会持久化自定义列表，不重置就不是默认 14 个）→ 输入关键词回车 → 用 `run_script` 等到批量检查流（`/api/upstream/check` 的 resource entry 只在请求完成后出现）真正结束后逐行提取（圆点颜色判状态、徽标容器取价格），选择器集中在 `bridge-core/src/recipes/querydomains.rs`。个别 TLD 可能没有价格徽标（上游未返回定价），此时 `price` 为 `null`，属站点数据问题而非超时。

### redditsearch

Reddit 搜索专用快捷指令，返回 `{ tab_id, results[] }`，每项含 `title` / `description` / `published`（相对时间，如 `1mo ago`）/ `published_at`（ISO 时间戳）/ `votes`（整数）/ `comments`（整数）/ `url` / `target`：

```sh
cargo run -- redditsearch 'rust programming'
```

结果页有两种渲染形态：`search-post-with-content-preview`（带正文预览）与 `search-sdui-post`（只有标题），配方同时收取；描述取自帖子正文预览，`search-sdui-post` 形态没有预览时为 `null`。Reddit 首页的搜索框藏在两层 shadow DOM 里，通用定位指令够不到，但配方直接导航到 `/search/?q=`，不依赖首页交互。

### xsearch

X(Twitter) 搜索专用快捷指令，返回 `{ tab_id, results[], complete, rounds }`，`results` 每项含 `author`（`name` / `handle` / `avatar`）/ `time_text` / `text` / `reply_count` / `repost_count` / `like_count` / `bookmark_count`（各附 `*_text` 原始文本）/ `media_urls[]` / `promoted` / `url`：

```sh
cargo run -- xsearch 'browser extension'
cargo run -- xsearch 'browser extension' --filter latest  # 最新（f=live），默认 top
cargo run -- xsearch 'browser extension' --filter latest --max 40
```

- **前提：浏览器内已登录 X**（配方走真实 Chrome，与用户共用 profile）。未登录会报"登录墙"错误
- `--filter` 支持 `top`（默认）/ `latest`（URL 参数 `f=live`），传错直接报错并列出合法值
- `--max` 默认 20、最大 100；时间线是**虚拟滚动**（滚过的推文会从 DOM 移除），脚本边滚边收集、按 status id 去重，条数越多耗时越长（20 条约数秒，100 条给 45s 预算）
- 与 redditsearch 不同，**不提供 `target` 字段**：虚拟滚动下 article 序号滚两步就失效，后续操作请用每条结果的 `url` 链式跳转
- `complete` 表示是否有明确结束原因（拿满 `--max` 或确认到底）；超时中断为 `false`，已收到的部分照常返回
- 兼容两代 UI：老版 `data-testid` 选择器优先，X 正在灰度的新版界面（testid 已全部移除）退回结构锚点（头像 `img alt`、`/status/` 链接、`whitespace-pre-wrap` 文本容器、互动按钮 `aria-label`）
- 新版界面搜索页没有 `<time>` 元素，`time_text` 是页面显示的相对时间文本（如 `15m`）；单条推文的绝对时间用 `xtweetinfo`
- 复用当前标签页、不新建标签页；`promoted: true` 标记广告帖

### xuserinfo

X(Twitter) 用户资料，返回 `{ tab_id, user, header_raw }`，`user` 含 `name` / `handle` / `bio` / `website` / `joined_text` / `following_count` / `followers_count` / `posts_count`（计数为解析后的整数并附 `*_text` 原始文本，如 `92M` → `92000000`）/ `avatar` / `banner`：

```sh
cargo run -- xuserinfo '@nasa'
cargo run -- xuserinfo 'nasa' --posts 5   # 附带最近 5 条推文
```

- `--posts`：附带最近推文条数（默认 0 = 只取资料；最大 50），结构同 `xsearch` 的 `results`
- `header_raw` 是主页头部原文（tablist 之前的部分），locale 无关兜底：location 等没有稳定锚点的字段可直接从原文里读
- 计数锚点是 `/<handle>/verified_followers`、`/<handle>/following` 与 `N posts` 文本，两代 UI 都在；账号不存在 / 登录墙 / 资料区未加载分别报明确错误

### xtweetinfo

X(Twitter) 单条推文详情，返回 `{ tab_id, tweet, complete }`，`tweet` 含 `author` / `time_text`（**绝对时间**，如 `9:27 AM · Dec 21, 2026`）/ `text` / 互动计数（含 `bookmark_count`）/ `media_urls[]` / `quoted`（引用推文的 `url` / `handle` / `text`，无引用时缺失）/ `url`：

```sh
cargo run -- xtweetinfo 'https://x.com/NASA/status/1234567890'
cargo run -- xtweetinfo 'https://x.com/NASA/status/1234567890/photo/1' --replies 10
```

- 输入支持完整 URL（`x.com` / `twitter.com`）、裸路径 `/handle/status/<id>`，查询串、`#fragment`、`/photo/1` 等尾缀自动剥掉，解析不了直接报错
- `--replies`：附带回复条数（默认 0 = 只取主推文；最大 50），结构同 `results`；回复区同样虚拟滚动、边滚边收
- 主推文在详情页 DOM 中序号不定（可能在若干回复之后），脚本按"首个 status 链接 == 当前路径"定位

配方验证：`cargo test --workspace` 和 `node --test bridge-core/tests/x_collect.test.mjs`。

### youtubesearch

YouTube 搜索专用快捷指令，返回 `{ tab_id, results[] }`，每项含 `title` / `channel` / `views` / `published` / `duration` / `url` / `target`（`target` 可直接喂给 `click` 打开视频）：

```sh
cargo run -- youtubesearch 'rust programming'
cargo run -- youtubesearch 'rust programming' --time week        # 本周上传
cargo run -- youtubesearch 'rust programming' --sort popularity  # 热门程度优先
cargo run -- youtubesearch 'rust programming' --time month --sort popularity
cargo run -- youtubesearch 'rust programming' --time week --max 10   # 最多返回 10 条
```

- `--time`：上传日期筛选，`any`（默认）/ `today` / `week` / `month` / `year`
- `--sort`：优先顺序，`relevance`（默认）/ `popularity`（热门程度）
- `--max`：最多返回多少条结果（默认 5，至少 1）
- 日期与排序可组合（如 `--time month --sort popularity`）

筛选不是靠点击页面 UI，而是直接构造 YouTube 搜索 URL 的 `sp` 参数（今天 `EgIIAg==`、本周 `EgIIAw==`、本月 `EgIIBA==`、今年 `EgIIBQ==`；热门程度 `CAM=`；组合 token 实测自真实浏览器 2026 年的"过滤"面板）。**不依赖页面渲染**：导航返回的 HTML 里就内嵌了完整首屏数据（`ytInitialData`，约 20 条），配方直接解析它；不够 `--max` 时再取页面里的 InnerTube API key/context，用 continuation token 调 `/youtubei/v1/search` 续取（yt-dlp 同款数据源）。数据在 HTML 里就齐全，所以**标签页在后台/被全屏应用遮挡也照常拿满，不弹窗、不抢焦点、不用切过去**，实测 `--max 40` 约 3 秒返回。duration 直接取接口的 lengthText，不会缺失。若页面数据缺失（如验证墙/consent 页）会返回明确错误提示。

### youtubeinfo

获取指定 YouTube 视频的详情，返回 `{ tab_id, video }`，`video` 含 `url` / `title` / `author` / `author_url` / `duration`（`HH:MM:SS`）/ `duration_seconds` / `like_count` / `comment_count` / `subscriber_count`（均为解析后的整数，`万`/`亿`/`K`/`M` 等缩写会换算）/ 对应的 `*_text` 原始文本 / `captions[]`（每个字幕轨道含 `language_code` / `name` / `kind` / `text` 全文）：

```sh
cargo run -- youtubeinfo 'https://www.youtube.com/watch?v=rQ_J9WH6CGk'
cargo run -- youtubeinfo 'rQ_J9WH6CGk'                  # 直接传 11 位视频 ID
cargo run -- youtubeinfo 'https://youtu.be/rQ_J9WH6CGk' # youtu.be 短链 / shorts / embed / live 均可
```

- 输入支持 11 位视频 ID、`watch?v=`、`youtu.be/`、`/shorts/`、`/embed/`、`/live/` 链接
- 点赞数取自页面点赞按钮（`LIKE` 的 `title`，如 `1.2万`）；评论数用 InnerTube `next` continuation 接口（yt-dlp 同款数据源，不依赖滚动评论区）；订阅数取自 `videoOwnerRenderer`
- 字幕优先用页面内嵌的 `captionTracks`（timedtext json3）；若返回空（YouTube 对 `exp=xpe` 的轨道要求 PO token，页面内无法生成），按 yt-dlp 的做法改用 **android_vr 客户端**调 player API 取无 pot 要求的轨道
- 同样不依赖页面渲染：数据来自 HTML 内嵌 JSON + InnerTube 接口，标签页在后台也能取到

### youtuberinfo

获取指定 YouTube 频道（youtuber）的视频列表，返回 `{ tab_id, channel, videos[] }`。`channel` 含 `name` / `url` / `subscriber_count`（解析后的整数，`万`/`亿`/`K`/`M` 缩写会换算）/ `subscriber_count_text`（原始文本）；`videos` 每项含 `title` / `url` / `views`（原始文本）/ `views_count`（整数）/ `duration` / `published` / `target`（可直接喂给 `click` 打开视频）：

```sh
cargo run -- youtuberinfo 'https://www.youtube.com/@xiaojunpodcast/videos'
cargo run -- youtuberinfo '@xiaojunpodcast'            # 直接传 handle
cargo run -- youtuberinfo '@xiaojunpodcast' --max 20   # 最多返回 20 条
```

- 输入支持完整频道 URL（`/@handle`、`/c/`、`/user/`、`/channel/UC...` 均可，末尾带不带 `/videos` 都行）或 handle（`@handle` 或裸 handle）
- `--max`：最多返回多少条视频（默认 10，至少 1）
- 数据来自频道页 HTML 内嵌的 `ytInitialData` + InnerTube `browse` continuation（yt-dlp 同款数据源）：首屏直接解析，不足 `--max` 条时自动续取；不依赖页面渲染、滚动或窗口可见性，标签页在后台也能拿满
- 订阅数同时兼容新旧版频道页结构（`c4TabbedHeaderRenderer` 与新版 `contentMetadataViewModel`）
- 视频条目同样兼容新旧版结构：旧版 `videoRenderer` / `gridVideoRenderer` 与 2026 年新版频道页的 `lockupViewModel`（`richItemRenderer` + `lockupViewModel`）都能解析，实测新版已全面切换
- 标题完整性兜底：频道页数据在部分会话/变体下会把超长标题截断（实测截到 100 字符甚至更短），配方会用 YouTube 官方 oEmbed 接口校验，发现疑似截断的标题自动替换成完整标题

### googletrends

Google Trends 趋势查询，返回 `{ tab_id, query, date, geo, trend[], top[], rising[], regions[] }`：

```sh
cargo run -- googletrends 'ai image' --date 'today 1-m' --geo Worldwide
```

- `trend`：时间序列 `[{ date, value }]`，`value` 为 0-100 相对热度（从图表 SVG 曲线坐标反解 + y 轴刻度校准）
- `top` / `rising`：热门查询与热度上升的查询（排名、关键词、热度、变化百分比），自动翻完所有分页
- `regions`：按地区显示的搜索热度 `[{ rank, region, geo_code, interest }]`，`geo_code` 为 ISO 地区码，同样自动翻完分页（实测可达 56 个地区）
- `--date` 支持 `today 1-m`（默认）/ `today 3-m` / `today 12-m` / `today 5-y` / `all`，`--geo` 默认 `Worldwide`
- 新版探索页有两道闸门：趋势线/区域随页面加载取数（与滚动无关）；热门/上升查询卡片要进入视口才挂载，**并且挂载时才发数据请求**（先空骨架、拿到响应才填充）。滚动容器还带 `scroll-behavior:smooth`。配方会**尽早滚到卡片（等于尽早发请求）并关掉平滑滚动**，按状态等待内容（不靠固定 sleep），区域榜先行采集、与查询数据的等待重叠；分页是纯前端点击，用页面自带的 `第 X – Y 行（共 N 行）` 判断结束
- 典型耗时 10–14s（页面自身的批量 RPC 就要 9–19s），比旧的"匀速滚 5s + 20s deadline"更稳；契约不变：`top_table_available` / `rising_table_available` / `tables_available` 表示对应榜单是否读到（空榜单也算 `true`），`regions_available` 表示地区榜；`hydration` 字段带各阶段时间与完整性诊断
- 图表始终不出现时换新标签页重试一次；表格缺失不算失败（无数据词本来就可能没有榜单）
- 每次查询新开一个标签页（同标签页反复导航时图表偶发不加载，新标签页稳定），这些标签页会被扩展记录，可用 `close-auto-tabs` 清理

页面机制与实测数据见 [`docs/google-trends-lazy-loading.md`](docs/google-trends-lazy-loading.md)。

### oldgoogletrends

针对 Gemini 改版前的经典 Explore 页面，自动打开 `/trends/explore?...&legacy&hl=zh-CN`。CLI 与 MCP 工具名均为 `oldgoogletrends`，读取页面已经渲染的趋势表格，并操作热门/上升切换控件及分页按钮，不主动请求 API。

```sh
# 在项目根目录运行：ai image detector，全球，过去 7 天
cargo run -p bridge-client -- oldgoogletrends 'ai image detector' --date 'now 7-d' --geo Worldwide
```

- `--date` 默认 `today 1-m`，支持 `now 1-h` / `now 4-h` / `now 1-d` / `now 7-d`、`today N-d/N-m/N-y`、`all` 或 `YYYY-MM-DD YYYY-MM-DD`。无效格式报错，不会静默改成一个月。
- `--geo` 默认 `Worldwide`；空字符串也表示全球，地区代码如 `US` / `CN` 会转为大写。经典版全球查询不发送 `geo=Worldwide`。
- `trend`：`[{ date, value }]`；直接读取图表自带的无障碍数据表。`date` 保留页面时间标签（如 `9月28日 14:00`），不推算缺失年份或 UTC 时间；`value` 为页面热度值，非数值内容返回 `null` 并保留 `value_text`。
- `top` / `rising`：`[{ rank, query, interest, change }]`，自动翻完页面榜单。热门查询有 `interest`、`change: null`；上升查询有增长百分比或 `breakout`，`interest: null`（经典版不提供上升查询的独立热度）。
- `regions`：`[{ rank, region, geo_code, interest }]`，保留页面榜单顺序；页面未提供地区码时 `geo_code` 为 `null`。
- `top_table_available` / `rising_table_available` / `tables_available` / `regions_available` 表示对应数据读取成功；正常空榜单也为 `true`。加载、切换或分页失败会附 `errors`，保留已采集的部分行，对应 available 为 `false`；趋势表格未加载则整条指令报错。
- 每次新建标签页，成功或失败后均保留。原有 `googletrends` 继续用于新版页面。

配方验证：`cargo test --workspace` 和 `node --test bridge-core/tests/oldgoogletrends.test.mjs`。

### googletrends-compare

多关键词走势对比，返回 `{ tab_id, terms[], date, geo, series[] }`，每个关键词一条趋势序列。**共享 0-100 刻度**（100 = 所有词中的最高峰值），便于直接比较；不返回热门/上升查询表：

```sh
cargo run -- googletrends-compare 'ai image' 'GPTs' --date 'today 1-m' --geo Worldwide
```

`terms` 也可用逗号分隔写成一个参数（`'ai image,GPTs'`）。`--date` / `--geo` 与 `googletrends` 一致。

- 只读首屏那张多折线图，**不滚动页面**（旧版会先等 2–3s、再匀速滚 5s，纯属浪费）：按状态等 N 条折线出现，最多 45s
- 兼容两种渲染变体：`inverse-mask` 双份绘制 与 无 mask 普通 path；曲线判定与 `googletrends` 一致
- `series` 每条 `{ term, trend: [{ date, value }] }`，共享 0–100 刻度；额外返回 `hydration`（折线出现时间、点数、耗时）
- 典型耗时 6–13s（取决于图表数据到达时间）

### oldgoogletrends-compare

经典版（legacy）多关键词走势对比，返回 `{ tab_id, terms[], date, geo, series[] }`，每个关键词一条趋势序列，**共享 0-100 刻度**，不返回热门/上升查询表：

```sh
cargo run -- oldgoogletrends-compare 'coffee' 'tea' --date 'now 7-d' --geo Worldwide
```

- 打开带 `legacy` 参数的 `/trends/explore` 对比页，读取趋势数据表（表头 `x + y1..yN`，词序与 `terms` 一致），页面上的均值摘要表不参与输出。
- `--date` 与 `oldgoogletrends` 一致（支持 `now 7-d` 等）；`--geo` 默认 `Worldwide`，经典版全球查询不发送 `geo=Worldwide`。
- `trend` 每条 `{ date, value }`，`date` 保留页面时间标签（如 `10月10日 13:00`）；无数据词整列为 `0`；页面提示数据不足时各词 `trend` 为空数组并附 `note`。
- 最多 5 个关键词，单个词内不能含逗号；CLI 的 `terms` 同样支持逗号分隔写法。
- 每次新建标签页，成功或失败后均保留。

配方验证：`cargo test --workspace` 和 `node --test bridge-core/tests/oldgoogletrends_compare.test.mjs`。

### client 结构

```text
bridge-core/              # 共享库（CLI 与 MCP 复用）
├── transport.rs          # 连接 / 自动拉起 server / 请求 / 可重连 Bridge
├── target.rs             # 元素定位参数（css / text / xpath）
└── recipes/              # 站点配方
    ├── googlesearch.rs   # Google 搜索（选择器 + 编排）
    ├── redditsearch.rs   # Reddit 搜索（选择器 + 编排）
    ├── x_collect.js      # X(Twitter) 时间线采集脚本（四模式共用：边滚边收集，双 UI 兼容）
    ├── x_collect.rs      # x_collect.js 加载器（占位符注入 + 超时/错误约定）
    ├── xsearch.rs        # X 搜索推文（navigate + x_collect 滚动收集）
    ├── xuserinfo.rs      # X 用户资料（头部内联脚本 + 可选最近推文）
    ├── xtweetinfo.rs     # X 推文详情（路径规范化 + 主推文定位 + 可选回复）
    ├── youtubesearch.rs  # YouTube 搜索（解析 ytInitialData + InnerTube 翻页 + sp 筛选）
    ├── youtubeinfo.rs    # YouTube 视频详情（字幕全文 + 点赞/评论/订阅数，InnerTube 接口）
    ├── youtuberinfo.rs   # YouTube 频道视频列表（频道名/订阅数/视频列表，InnerTube 翻页）
    ├── googletrends.rs   # Google Trends（参数校验 + 两阶段编排 + 多词对比）
    ├── googletrends.js   # 新版探索页采集（早挂载 + 状态等待 + 客户端翻页 + SVG 反解）
    ├── oldgoogletrends.rs # 经典版 Trends（参数校验 + 浏览器编排）
    ├── oldgoogletrends.js # 经典版 DOM 读取 + 切换/翻页
    └── oldgoogletrends_compare.js # 经典版多词对比 DOM 读取
client/                   # CLI（薄壳：子命令 + 分发）
bridge-mcp/               # MCP server（stdio，每个指令一个 tool）
```

加新站点搜索只需在 `recipes/` 里加一个文件，并在 `main.rs` 注册子命令，协议与扩展无需改动。

### MCP

`bridge-mcp` 把全部浏览器指令暴露为 MCP tools（stdio 传输），供 Claude / Codex / Cursor 等客户端直接调用。运行：

> 从零构建、加载扩展、配置各客户端（Claude Desktop / Cursor / Claude Code）的完整步骤见 [MCP.md](./MCP.md)。

```sh
./target/release/bridge-mcp        # 或 cargo run -p bridge-mcp
```

- 默认连 `ws://127.0.0.1:9225`，可用 `BRIDGE_SERVER` 覆盖；
- 连接失败会自动拉起 `bridge-server`，断线自动重连；
- Chrome 没在运行会自动拉起默认 Chrome（共享 profile），等扩展连上后重试（最长约 30 秒）；
- 每个 agent（`mcp-` 身份）默认拥有一个**专用浏览器窗口**：标签页默认开在那里，不占你正在看的窗口、不抢焦点；工具也可传 `window_id` 在多个窗口间调度。
- server 全局最多同时执行 3 个任务，同一个窗口同时只执行 1 个任务；站点配方会持有窗口任务租约直到流程结束。
- MCP 结束或断线不会退出共享 Chrome；可按需显式关闭窗口，容量不足时由 server 淘汰。
- 工具列表：`list_tabs` / `close_tab` / `close_auto_tabs` / `close_agent_window` / `new_tab` / `activate_tab` / `navigate` / `click` / `click_at` / `press_key` / `scroll` / `set_value` / `upload_file` / `check` / `select_option` / `clear` / `get_value` / `scrape` / `run_script` / `get_page_content` / `get_page_markdown` / `get_a11y_tree` / `screenshot` / `googlesearch` / `redditsearch` / `xsearch` / `xuserinfo` / `xtweetinfo` / `youtubesearch` / `youtubeinfo` / `youtuberinfo` / `googletrends` / `oldgoogletrends` / `googletrends_compare` / `oldgoogletrends_compare`。

### MCP over HTTP（可选）

`bridge-server` 启动时会额外在 **独立端口** 上提供 Streamable HTTP 传输的 MCP 端点，工具集与 stdio 版 `bridge-mcp` 完全一致（同一套代码、同一套 hub 调度），原来的 WebSocket 协议与端口一字未变。

```text
http://127.0.0.1:9226/mcp     # MCP 端点（POST；GET/DELETE 返回 405）
http://127.0.0.1:9226/health  # 健康检查
```

- 面向支持远程/HTTP 传输的 MCP 客户端（如 `"type": "http"` / `"url": ...` 这类配置），不需要为每个 agent 起一个子进程；
- 工具调用通过本机回环 WebSocket（client 角色）回到同一个 hub，因此调度、并发限额、window/task 语义与 stdio 版完全一致；
- 不自动拉起：HTTP 模式下需要 `bridge-server` 已在运行（stdio 版 `bridge-mcp` 才有自动拉起），推荐 `./scripts/server.sh start` 常驻；
- 只监听回环地址；`BRIDGE_HTTP_PORT=0` 可完全关闭，`BRIDGE_HTTP_BIND` 可改绑定地址（对外暴露请自行加认证/反代）。
- **无状态**：不下发也不校验 `Mcp-Session-Id`，每个请求独立服务。所以不会出现「空闲几分钟后 404 Session not found」，server 重启后客户端也不需要重新 initialize（工具状态本身在 hub 和 `task_id` 里，不依赖 MCP 会话）；代价是不支持 GET 的 SSE 长连接（返回 405，规范允许）。
- 所有 HTTP 会话共享一个内部 client 身份（相当于一个 agent）：共用同一个专用窗口，同一窗口内的工具调用串行执行。需要并行时传不同的 `window_id`，或改用 stdio 版（每个进程一个独立身份/窗口）。

客户端配置示例：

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

验证：

```sh
curl -s http://127.0.0.1:9226/health
curl -s -X POST http://127.0.0.1:9226/mcp \
  -H 'Content-Type: application/json' \
  -H 'Accept: application/json, text/event-stream' \
  -d '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"curl","version":"1"}}}'
```

#### 配置示例

先构建一次 `./scripts/build.sh`，然后把 MCP 服务指向 `target/release/bridge-mcp`（绝对路径）。

Claude Desktop（`claude_desktop_config.json`）：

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

Cursor（`.cursor/mcp.json`）：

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

前提：Chrome 里已加载扩展（`chrome://extensions` 加载 `extension/dist/chrome-mv3`）。Chrome 没开也没关系——MCP 首次调用会自动拉起默认 Chrome 和 bridge-server，扩展会自动连上，无需手动启动任何进程。

## 构建产物（发布）

开发时用 `cargo run` / `pnpm dev`；正式使用前执行一键构建：

```sh
./scripts/build.sh
```

产物：

| 产物 | 路径 | 用途 |
|------|------|------|
| `bridge-server` | `target/release/bridge-server` | 常驻 WebSocket 枢纽，直接运行 |
| `bridge-client` | `target/release/bridge-client` | 发指令的 CLI，直接运行 |
| `bridge-mcp` | `target/release/bridge-mcp` | MCP server，配给 Claude Desktop / Cursor 等 |
| 扩展 | `extension/dist/chrome-mv3` | `chrome://extensions` 加载已解压目录 |

### 后台常驻管理（`scripts/server.sh`）

`bridge-server` 没有空闲退出逻辑：进程活着就一直服务，所有 agent 共享同一个进程（已存在时不会再起新的，抢不到端口的多余进程会自行退出）。所以日常推荐用脚本把它放后台：

```sh
./scripts/server.sh start      # 后台启动；已运行则直接报告，不重复启动
./scripts/server.sh status     # 进程 / 端口 / HTTP 健康（未运行退出码 3）
./scripts/server.sh stop       # 停止
./scripts/server.sh restart    # 重启（改了二进制后用它）
./scripts/server.sh logs       # tail -f 日志
```

- pid 存在 `.run/bridge-server.pid`（已 gitignore），日志写到 `/tmp/bridge-server.log`（`BRIDGE_LOG` 可改，目录不存在会自动创建）；
- `start` 发现端口被占（比如 agent 已自动拉起一个）会拒绝启动并提示先 `stop`，避免两个实例抢 9225；
- `stop` 除了停 pidfile 里的实例，还会清理“未托管”的 bridge-server（只杀命令行确实是 `bridge-server` 且监听该端口的进程）；
- 停止是立即结束进程（不做优雅排空）：在途的浏览器操作结果会丢失，但扩展会保留未完成执行的记录，新 server 起来后会接管并回收额度；
- 端口/绑定通过环境变量传给子进程：`BRIDGE_PORT`（9225）、`BRIDGE_HTTP_PORT`（9226，`0` 关闭）、`BRIDGE_HTTP_BIND`（127.0.0.1）；
- 其它可用环境变量：`BRIDGE_SERVER_BIN`（指定二进制）、`BRIDGE_LOG`（日志路径，默认 `/tmp/bridge-server.log`）、`BRIDGE_RUN_DIR`（pid 目录）、`BRIDGE_START_TIMEOUT`（就绪等待秒数，默认 10）。

```sh
BRIDGE_PORT=9325 BRIDGE_HTTP_PORT=9326 ./scripts/server.sh start
```

### 元素定位

统一支持三种方式，均可加 `--index` 指定第几个匹配：

| `--by` | 含义 | 示例 |
|--------|------|------|
| `css`（默认） | CSS 选择器 | `click '#submit'` |
| `text` | 元素自身可见文本（精确优先，退化为包含） | `click '登录' --by text` |
| `xpath` | XPath 表达式 | `click '//button[@id="x"]' --by xpath` |

### scrape 字段映射

`scrape` 按 CSS 选择器提取结构化数据（静态查询，CSP 安全）。字段语法：`字段名:选择器[@属性]`，默认取文本，`@属性` 取属性值（如 `a@href` 对链接返回绝对 URL）：

```sh
cargo run -- scrape 'div.card' --fields 'name:.name,price:.price,img:img@src'
```

兼容旧写法 `--title h3 --link a --desc .VwiC3b`（对应输出 `title`/`url`/`description`），同时传 `--fields` 时以 `fields` 为准。

### run_script

在页面里执行任意 JS 表达式（可返回 Promise），结果 JSON 序列化返回，用于探索页面结构、复杂提取等场景。实现基于 `chrome.userScripts`（USER_SCRIPT 世界豁免页面 CSP）：Chrome 135+ 走 `userScripts.execute`（当前页面即可用）；低版本退回注册式 user script（Chrome 120+，首次使用后需刷新一次目标标签页）。

完整协议见 [docs/protocol.md](docs/protocol.md)。

## 协议

见 [docs/protocol.md](docs/protocol.md)。client 只要按协议走 WebSocket，语言不限（后续 TS / Python client 直接实现同一协议即可）。

## 配置

| 项 | 默认 | 说明 |
|----|------|------|
| server 端口 | 9225 | 环境变量 `BRIDGE_PORT` |
| server MCP over HTTP 端口 | 9226（`/mcp`） | 环境变量 `BRIDGE_HTTP_PORT`，`0` 关闭 |
| server MCP over HTTP 绑定地址 | `127.0.0.1` | 环境变量 `BRIDGE_HTTP_BIND` |
| server 常驻时间 | 不退出 | 没有空闲退出逻辑；停止请用 `./scripts/server.sh stop`（或直接结束进程） |
| 后台管理 | `scripts/server.sh` | `start` / `stop` / `restart` / `status` / `logs`；pid 在 `.run/`，日志在 `/tmp/bridge-server.log` |
| 插件连接地址 | `ws://127.0.0.1:9225` | 构建时 `WXT_PUBLIC_BRIDGE_URL=ws://... pnpm build` |
| client 服务地址 | `ws://127.0.0.1:9225` | `--server` 或环境变量 `BRIDGE_SERVER` |
| client 自动拉起 | 已构建的 `bridge-server` | `BRIDGE_SERVER_BIN` 指定路径，否则按同目录 / target / PATH 查找 |
| 空闲任务租约回收 | 60 秒 | 仅回收没有在途操作的空闲租约；执行结果未知时继续保留资源 |
| Chrome 版本 | 120+ | `run_script` 需要 `chrome.userScripts`（135+ 体验最佳） |

## 并发回归验证

升级时先构建 Rust 程序和扩展，再在浏览器扩展管理页重新加载新版本；server 与扩展须同时升级。

```sh
cargo test --workspace
pnpm --dir extension test
pnpm --dir extension exec tsc --noEmit
pnpm --dir extension build
cargo build --workspace
node scripts/test-concurrency.mjs
```

端到端脚本启动独立的真实 server / MCP 进程，执行实际 background 源码并用内存 Chrome API 验证并发、超时与断线；不访问用户浏览器。Node 测试需要支持 `node:module.stripTypeScriptTypes` 的版本（Node 22.13+ / 23.2+）。

## 安全说明

- server 只监听 `127.0.0.1`，不要让公网访问。
- 插件声明了 `host_permissions: <all_urls>` 才能操作任意页面——这是个人工具的便利；如果要对外分发，应改成按站点授权。
- 服务端目前接受任意角色的连接；如需更强隔离，可在握手阶段加 token。
- `run_script` / `scrape` 可以读写页面，属于强能力；不要把它暴露给不可信来源。

## License

本项目使用 [MIT License](LICENSE) 开源。Copyright (c) 2026 hanelalo。

你可以自由使用、修改、分发本项目（含商用），但需保留版权声明和许可协议原文。本项目按 "AS IS" 提供，不附带任何明示或默示的担保。
