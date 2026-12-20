# Browser Bridge 协议

传输层为 WebSocket，默认地址 `ws://127.0.0.1:9225`。所有消息均为 JSON 文本帧。单条消息上限 64 MiB（`upload_file` 的大 payload 需要：30 MB 文件 base64 后约 40 MB），WebSocket 帧大小不设限（tungstenite 默认帧上限 16 MiB 会挡住大消息）。

> 本文件描述的 WebSocket 协议与端口未因 MCP over HTTP 发生任何改变。`bridge-server` 额外在 `127.0.0.1:9226/mcp` 提供 MCP（Streamable HTTP）端点，内部以一个普通 client 连接回到同一个 hub。

## 连接握手

连接建立后，第一条消息必须是 hello：

```json
{ "type": "hello", "role": "extension", "name": "chrome-main", "client_id": "browser-session-instance-id" }
{ "type": "hello", "role": "client", "name": "bridge-client" }
```

- `role: "extension"`：浏览器插件连接。一个 server 同时只服务一个 extension。扩展的 `client_id` 保存在 `chrome.storage.session`，WebSocket 和 service worker 重连时保持不变；仍有未确认执行时拒绝其他浏览器实例接管。
- `role: "client"`：指令发起方，可以有多个。

## 并发与窗口

server 对所有 client 统一调度：最多同时执行 3 个任务；同一个浏览器窗口同时只能执行 1 个任务。等待窗口空闲的任务不占用全局执行名额，因此一个忙窗口不会阻塞其他空闲窗口。

请求可以带 `window_id` 或 `tab_id`。server 先让扩展解析真实窗口和标签页，再按物理窗口排队。不同 client 指向同一标签页、默认窗口或显式窗口都会使用同一把窗口锁。任何 client 省略窗口时都落在自己的 bridge 专用窗口（不存在则由 server 在容量管理下引导创建），不会触碰用户自己的窗口：

```json
{ "id": "w1", "method": "list_tabs", "params": { "window_id": 5 } }
```

多步流程（包括 MCP 和 CLI 站点配方）携带同一个 `task_id`。server 首次看到它时建立租约，在获得全局额度和窗口后开始执行；同一任务的指令也逐条执行。后续请求默认固定到任务窗口和最近返回的标签页，显式改用其他窗口会报错。流程结束发送：

```json
{ "id": "end-1", "method": "task_end", "params": { "task_id": "task-123" } }
```

单条指令没有 `task_id` 时，server 自动包装为短任务。超时、取消和连接断开都会取消尚未执行的工作；已发给浏览器的操作进入 `closing` 状态，继续占用窗口和全局额度，收到实际完成响应后自动释放。`task_end` 在有在途指令时返回 `ended:false,state:"closing"`，可以幂等调用；不会提前释放，也不需要在迟到响应后再调用一次。

任务管理方法：`task_begin` 申请窗口租约并返回 `task_id`、`window_id`、`tab_id`；`task_status` 查询状态；`task_end` 结束；`task_cancel` 取消。后三者接收 `{ "task_id": "..." }`。租约绑定发起连接，`agent_id` 可选，用于标记同一 MCP 会话下的逻辑 agent。已获得额度但没有在途操作的租约空闲 60 秒后回收。

server 内部使用 `_resolve_target` 固定执行目标、`_sync_executions` 核对执行记录、`_window_tasks` 查询某个窗口的调度快照。扩展在丢弃超龄执行条目时用 `_execution_expired`（`{ id }`）通知 server 按丢失释放额度。客户端不能调用这些内部方法。

`_window_tasks` 只读，不参与准入。扩展侧边栏用它显示当前窗口里正在执行和排队的任务：

```json
{ "id": "snap-1", "method": "_window_tasks", "params": { "window_id": 5 } }
```

result：`{ window_id, running[], pending[] }`。`running` 是已经占用该窗口的任务（含收尾中），`pending` 是已经解析到该窗口、还在等额度或等窗口空闲的任务。每项含 `task_id` / `agent_id` / `client_id` / `state`（`running` / `closing` / `queued`）/ `window_ids` / `tab_id` / `inflight` / `queued`。`inflight` 是当前这条浏览器指令，`queued` 是同一任务里还没开始的指令；单条指令没有 `task_id` 时 `task_id` 为 `null`。扩展仅持久化未完成操作的请求 ID、窗口和运行状态，操作完成后删除记录，不缓存结果。断线导致结果丢失时，由调用方重新发起请求；重连同步仅用于核对窗口占用和释放额度。server 重启后也会接管扩展报告的未完成操作，保留对应额度。执行条目有 660 秒最大寿命（超过客户端 600s 超时上限加余量）：service worker 重启恢复的条目在重连同步时按 `finished` 上报并删除，超龄未完成的条目由扩展主动上报 `_execution_expired`，server 对采纳的孤儿执行也有等长租期兜底——三者都保证"执行已死则额度必释放"，不会把窗口锁永久占住。

客户端传输重连后，旧连接签发或使用过的任务不能继续执行新指令，必须重新申请任务；不会把旧 `task_id` 静默绑定到默认窗口。新任务仍需等待旧操作实际结束后才能获得资源。默认专用窗口的首次创建也经过全局额度调度。

`close_auto_tabs` 会固定本次清理涉及的标签页，并同时取得所有涉及窗口的锁；等待期间不会占用部分窗口。`close_agent_window` 同样按真实窗口调度。排队过程中标签页移到其他窗口会报错，不会越过原有许可操作新窗口。

窗口管理方法：`list_windows`、`new_window`、`close_window`。`list_windows` 返回窗口及其标签页；`new_window` 返回 `window_id`，之后可把它传给任意支持窗口路由的工具。每个窗口结果额外带 `bridge: true/false`，标识该窗口是 bridge 自建（专用窗口 / `new_window`）还是用户自己打开的。

## bridge 自建资源队列与隔离

server 为 bridge 自建的窗口和标签页维护资源队列（只统计经由 bridge 创建的资源，不含用户自己的窗口）：

- **窗口队列**：容量 5，记录 `window_id` 与最近一次使用时间（任何指令解析命中该窗口即刷新）。来源包括 agent/CLI 专用窗口、`new_window`。
- **标签页队列**：容量 10，记录 `tab_id`、所属 `window_id` 与最近一次使用时间。来源包括 `new_tab`、`new_window` 的首个标签页、默认窗口引导的初始标签页、`click --new-tab`、`click_at --new-tab` 以及 bridge 窗口内新建的标签页。
- **逐出**：`new_tab` / `new_window` / `click --new-tab` / `click_at --new-tab`（以及默认窗口引导）放行前检查容量——有效占用计入在途创建请求，并剔除已在逐出中的条目。标签页预计超过 10 时逐出最旧的 `max(5, effective + incoming - 10)` 个标签页；窗口预计超过 5 时（新建窗口场景）逐出最旧的 `max(3, effective + incoming - 5)` 个窗口。逐出使用直发 `close_tab` / `close_window`，不占用任务调度额度，严格按最旧逐出（不做"在用保护"，正被任务使用的资源被逐出时该任务会收到失败）。server 在**收到扩展关闭成功或目标已不存在错误后**才移出资源记录；其他瞬态失败保留记录并打告警日志，待下次创建或对账重试。在途逐出超过 15 秒未回包时释放 pending 标记，同样保留记录供重试。
- **空闲回收**：容量逐出只在新建资源时有触发源，任务结束后残留的尾部标签页会无限滞留；server 在 tick 里按 30 秒周期补扫，把**空闲超过 10 分钟**（未被任何指令命中，按最近使用时间判定）的自建标签页直发 `close_tab` 逐出。豁免：活跃任务占用的窗口整体（窗口锁语义，运行中任务可能在窗口内换页）、任务当前标签页、在途/解析中指令引用的标签页、已在逐出中的条目。窗口内最后一个标签页被回收后 Chrome 连带关窗，经 `_window_removed` 级联回收窗口记录；确认机制与容量逐出一致。扩展离线或重连同步进行中时跳过扫描。
- **`new_tab` 解析**：`new_tab` 的目标解析与执行校验只绑定 `window_id`，不绑定窗口内现存的 `tab_id`，避免与并发逐出旧标签页发生竞态。
- **配方结束与重试**：无论采集成功、失败还是换页重试，配方都保留已打开的标签页。释放任务租约不影响资源登记。已登记的标签页和窗口仍受容量限制，也可由调用方显式关闭。
- **级联与实时同步**：标签页被关闭后其所在窗口可能随之关闭（Chrome 行为）。扩展通过 `_window_removed` 通知 server，server 把该窗口连同其标签页记录一并移除；对 bridge 窗口内的标签页创建/移除，扩展实时发送内部通知 `_tab_created`（`{ tab_id, window_id }`）与 `_tab_removed`（`{ tab_id, window_id }`），server 据此同步账本，且 `_tab_created` 导致超出上限时立即补触发逐出。客户端不能调用这些内部方法。
- **隔离强制**：除 `new_window`、`close_auto_tabs`、`close_agent_window` 外，任何指令解析命中的窗口都必须是 bridge 自建窗口，否则报错 `bridge may only operate on windows it created...`。这意味着 bridge 不能读写或关闭用户自己的窗口与标签页；指定 `tab_id` 时其所在窗口也必须是 bridge 自建的。
- **对账**：扩展连接建立后发送内部消息 `_bridge_inventory`（`{ windows: [...], tabs: [{ tab_id, window_id }] }`），上报所有存活 bridge 窗口内的**全部真实标签页**（不限于 `autoTabs`）。server 据此**全量重建**资源队列（保留存活条目的最近使用时间，清掉已失效记录）；若重建后数量已超上限，立即补触发逐出。客户端不能调用该内部方法。

`new_tab` 与 `click --new-tab` 的响应带 `window_id`（新标签页所在窗口），供 server 记账。

agent 显式清理时，server 根据 `close_tab` / `close_auto_tabs` 的成功响应移除已关闭的标签页。收到 `close_window` / `close_agent_window` 的成功响应（`closed: true`）或扩展的 `_window_removed` 通知时，server 移除窗口和所属标签页的记录。两者先到先回收，重复通知不影响其他窗口。通知先到时，关闭指令仍等待扩展返回执行结果。

## 请求

```json
{ "id": "abc-123", "method": "navigate", "params": { "url": "https://example.com" }, "timeout_ms": 35000 }
```

- `id`：字符串，客户端自定义，用于配对响应。
- `method`：指令名。
- `params`：指令参数（可省略）。
- `timeout_ms`：可选，请求总预算，包含目标解析、排队和执行；旧 client 省略时使用 60 秒。
- `deadline_ms`：可选，Unix 毫秒绝对截止时间；bridge-core 自动填写，避免排队和重连后执行调用方已超时的请求。server 使用它和 `timeout_ms` 中较早的期限。

升级此版本时须同时重建 Rust 二进制和扩展，并在浏览器中重新加载扩展。server 在扩展完成执行记录核对前暂停新执行；不支持目标解析/记录核对的旧扩展不能执行浏览器指令。

## 响应

成功：

```json
{ "id": "abc-123", "success": true, "result": { "tab_id": 7, "url": "https://example.com", "title": "Example" } }
```

失败：

```json
{ "id": "abc-123", "success": false, "error": "no extension connected" }
```

## 指令表

### 元素定位 target

`click`、`press_key`、`scroll`、`set_value`、`check`、`select_option`、`clear`、`get_value`、`upload_file` 都支持统一的元素定位，通过 `params.target` 指定：

```json
{ "by": "css", "value": "#submit", "index": 0 }
{ "by": "text", "value": "登录" }
{ "by": "xpath", "value": "//button[@id='submit']" }
```

- `by`：`css`（默认）/ `text` / `xpath`。
  - `text` 按元素自身的可见文本匹配，精确匹配优先，没有则退化为包含匹配（最深元素优先）。
  - `xpath` 使用 `document.evaluate`。
- `index`：第几个匹配（从 0 开始，默认 0）。
- 不穿透 iframe 与 shadow DOM。

### ping

心跳，任意端可发，server 直接回 pong。

```json
{ "id": "p1", "method": "ping", "params": {} }
```

### list_tabs

列出所有标签页。

params：`{}`

result：

```json
{
  "tabs": [
    { "tab_id": 7, "url": "https://example.com", "title": "Example", "active": true, "window_id": 1 }
  ]
}
```

### close_tab

关闭标签页（默认当前激活标签页）。

params：

```json
{ "tab_id": 7 }
```

`tab_id` 可选。

result：

```json
{ "closed": true, "tab_id": 7 }
```

### close_auto_tabs

关闭 bridge 自动打开（`new_tab` / `click --new-tab` 创建）的标签页，不碰手动开的标签页。

params：

```json
{ "owner": "mcp-1234-abcd" }
```

`owner` 可选：指定时只关闭该创建者的标签页（server 会为每个连接盖章 `client_id`，多 agent 场景各自隔离）；省略时关闭全部（CLI 手动清理入口）。

`new_tab` / `click --new-tab` 创建的标签页会记录创建者身份（请求的 `client_id`，由 server 在转发时盖章）。

result：

```json
{ "closed": [7, 9] }
```

### close_agent_window

关闭某个 agent 的专用窗口（连同窗口内所有标签页），释放资源。任务执行完毕后由 agent 调用本方法关闭自己的窗口，避免窗口堆积。

params：

```json
{ "owner": "mcp-1234-abcd" }
```

`owner` 可选：指定时只关闭该创建者的专用窗口（多 agent 场景各自隔离）；省略时按连接盖章的 `client_id` 关闭当前会话自己的窗口。

result：

```json
{ "closed": true, "window_id": 5 }
```

窗口不存在（未创建过或已被手动关闭）时返回 `{ "closed": false, "window_id": null }`。

### new_tab

新建标签页，可指定打开 URL。该标签页会被记录为"自动打开的标签页"，可用 `close_auto_tabs` 清理。

params：

```json
{ "url": "https://example.com" }
```

`url` 可选，省略为空白页。

result：

```json
{ "tab_id": 8, "window_id": 5, "url": "https://example.com", "title": "Example", "active": true }
```

### activate_tab

切换到指定标签页并聚焦所在窗口（默认当前激活标签页）。

params：

```json
{ "tab_id": 7 }
```

`tab_id` 可选。

result：

```json
{ "tab_id": 7, "url": "https://example.com", "title": "Example", "active": true }
```

### navigate

导航标签页（默认当前激活标签页），并等待页面加载完成。

params：

```json
{ "url": "https://example.com", "tab_id": 7 }
```

`tab_id` 可选。

result：

```json
{ "tab_id": 7, "url": "https://example.com", "title": "Example" }
```

### click

点击匹配定位的元素（默认当前激活标签页），最多等待 `timeout` 毫秒。

params：

```json
{ "target": { "by": "css", "value": "#submit" }, "tab_id": 7, "timeout": 5000, "new_tab": false }
```

`timeout` 可选，默认 5000。
`new_tab` 可选，默认 `false`：点击锚点链接时默认在当前标签页打开（覆盖 `target="_blank"`，避免流程开新标签页堆积）；设为 `true` 时由扩展创建新标签页打开（记录为自动打开的标签页，响应中的 `tab_id` 是新标签页的 id，可被 `close_auto_tabs` 清理）。

result：

```json
{ "clicked": { "tag": "button", "id": "submit", "text": "提交" }, "tab_id": 7 }
```

兼容旧协议：只传 `{ "selector": "#submit" }` 等价于 `{ "target": { "by": "css", "value": "#submit" } }`。

### click_at

按页面坐标点击（默认当前激活标签页）。用 `document.elementFromPoint(x, y)` 找到元素后走与 `click` 相同的点击逻辑。

params：

```json
{ "x": 120, "y": 340, "tab_id": 7 }
```

result：

```json
{ "clicked": { "tag": "button", "text": "提交" }, "x": 120, "y": 340, "tab_id": 7 }
```

### press_key

模拟按键（默认当前激活标签页），派发 keydown → keypress（仅单字符/Enter）→ keyup。只能触发页面 JS 按键处理，不能触发浏览器级快捷键。

params：

```json
{
  "key": "Enter",
  "modifiers": ["ctrl", "shift"],
  "target": { "by": "css", "value": "#search" },
  "tab_id": 7
}
```

- `key`：KeyboardEvent.key 规范值，如 `"Enter"`、`"Escape"`、`"a"`、`"F5"`、`"ArrowDown"`。
- `modifiers`：可选数组，取值 `alt` / `ctrl` / `shift` / `meta`。
- `target`：可选；指定则先 focus 再派发，省略则派发到当前聚焦元素（没有则 body）。
- `wait_load`：可选；为 `true` 时按键派发后等待标签页加载完成（适用于 Enter 回车触发导航的场景）。

事件同时携带 `keyCode`/`which`（兼容依赖旧字段的页面处理函数）。注意：合成事件 `isTrusted` 为 false，浏览器级快捷键与原生表单提交不保证触发。

result：

```json
{ "key": "Enter", "modifiers": [], "element": { "tag": "input" }, "tab_id": 7 }
```

### run_script

在页面里执行一段 JS 表达式（可返回 Promise），并把结果 JSON 序列化返回。用于探索页面结构、提取结构化数据等通用场景。

实现上通过 `chrome.userScripts` 注入到 USER_SCRIPT 世界，该世界豁免页面 CSP，因此不会像 `executeScript` 那样被 `script-src 'unsafe-eval'` 拦截。Chrome 135+ 走 `userScripts.execute`（当前页面即可用）；低版本退回注册式 user script + messaging（Chrome 120+，首次使用后需刷新一次目标标签页）。

params：

```json
{
  "code": "Array.from(document.querySelectorAll('a')).slice(0, 3).map(a => ({ text: a.textContent.trim(), href: a.href }))",
  "tab_id": 7
}
```

result：

```json
{ "result": [ { "text": "Example", "href": "https://example.com/" } ], "tab_id": 7 }
```

序列化规则：`null`/字符串/布尔原样，数字转字符串（若超精度），`BigInt` 转字符串，DOM 元素转 `{ __element, id, class, text }`，循环引用标记为 `[Circular]`。

### scrape

按 CSS 选择器提取结构化数据。与 `run_script` 不同，它不执行任意代码（页面内只有静态选择器查询），天然 CSP 安全。

params：

```json
{
  "item": "div.g",
  "fields": {
    "title": "h3",
    "url": "a@href",
    "description": ".VwiC3b"
  },
  "timeout": 5000,
  "tab_id": 7
}
```

- `item`：必填，每条结果的容器选择器。
- `fields`：可选，任意字段映射 `{ 字段名: "选择器[@属性]" }`。字段值默认取匹配元素文本；`@属性`（如 `a@href`、`img@src`）取该属性值，其中 `a@href` 对 `<a>` 返回绝对 URL。
- `timeout`：等待结果出现的最长时间，默认 5000。
- 兼容旧写法：`title` / `link` / `desc`（对应输出 `title` / `url` / `description`）仍然可用；同时传 `fields` 时以 `fields` 为准。

result：

```json
{
  "count": 10,
  "items": [
    { "title": "Example", "url": "https://example.com/", "description": "..." }
  ],
  "tab_id": 7
}
```

### scroll

滚动窗口或指定滚动容器（默认当前激活标签页）。

params：

```json
{ "dx": 0, "dy": 800, "target": { "by": "css", "value": "#list" }, "smooth": true, "tab_id": 7 }
```

- `dx` / `dy`：滚动量，默认 0。
- `target`：可选；省略则滚动整个窗口，指定则滚动该容器元素。
- `smooth`：可选，默认 `false`（瞬间滚动）。

result：

```json
{ "scrolled": { "dx": 0, "dy": 800 }, "element": { "tag": "div", "id": "list" }, "tab_id": 7 }
```

### set_value

设置 input / textarea / contenteditable 的值并派发 input、change 事件（React 受控组件可用）。

params：

```json
{ "target": { "by": "css", "value": "#username" }, "value": "alice", "tab_id": 7 }
```

result：

```json
{ "element": { "tag": "input", "type": "text" }, "value": "alice", "tab_id": 7 }
```

### upload_file

把本地文件填入 `<input type=file>` 并派发 input、change 事件（触发表单校验与上传流程）。
客户端（CLI / MCP）负责读取本地文件并 base64 编码进 `params.files`；单次调用文件总大小上限 30 MB，超出会被 client / 扩展两侧拒绝。仅支持标准文件选择器，拖拽区等自定义上传控件不支持。

params：

```json
{
  "target": { "by": "css", "value": "#avatar" },
  "files": [
    { "name": "avatar.png", "mime": "image/png", "size": 12345, "data_base64": "iVBORw0KG..." }
  ],
  "tab_id": 7
}
```

- `files[].mime`：可省略，省略时按 `application/octet-stream` 处理。
- `files[].size`：解码后字节数，由客户端填写，扩展端用于限额校验（以实际解码结果为准）。

result：

```json
{
  "element": { "tag": "input", "type": "file" },
  "files": [{ "name": "avatar.png", "size": 12345, "mime": "image/png" }],
  "tab_id": 7
}
```

### check

勾选/取消勾选 checkbox 或 radio（默认勾选）。选中 radio 时会取消同组其他选项。

params：

```json
{ "target": { "by": "css", "value": "#agree" }, "checked": true, "tab_id": 7 }
```

result：

```json
{ "element": { "tag": "input", "type": "checkbox" }, "checked": true, "tab_id": 7 }
```

### select_option

选中 `<select>` 的某个选项，按 `value` / `text` / `index` 三选一匹配。

params：

```json
{ "target": { "by": "css", "value": "#city" }, "text": "北京", "tab_id": 7 }
```

result：

```json
{ "element": { "tag": "select" }, "value": "beijing", "text": "北京", "tab_id": 7 }
```

### clear

清空 input / textarea / contenteditable 并派发 input、change 事件。

params：

```json
{ "target": { "by": "css", "value": "#keyword" }, "tab_id": 7 }
```

result：

```json
{ "element": { "tag": "input", "type": "search" }, "tab_id": 7 }
```

### get_value

读取元素当前值，用于验证操作结果。

params：

```json
{ "target": { "by": "css", "value": "#username" }, "tab_id": 7 }
```

result（input 类型会附带 `checked`，select 会附带选中文本）：

```json
{ "element": { "tag": "input", "type": "text" }, "value": "alice", "tab_id": 7 }
```

### get_page_content

读取页面文本、标题和 URL（默认当前激活标签页）。

params：

```json
{ "tab_id": 7 }
```

result：

```json
{ "title": "Example", "url": "https://example.com", "text": "..." }
```

### get_page_markdown

把指定页面内容转换成标准 Markdown（GFM：标题 / 段落 / 列表 / 表格 / 代码块 / 引用块 / 链接 / 图片 / 加粗 / 斜体 / 删除线 / 行内代码），默认当前激活标签页。转换在页面内直接遍历渲染后的 DOM，因此 SPA 动态渲染的内容也会包含在内。默认用 Readability 自动提取主内容（去掉导航 / 页脚 / 相关文章等噪音），提取不到或内容过少时退回整页转换。

自动跳过：`script` / `style` / `noscript` / `template`、隐藏元素（`hidden` / `aria-hidden="true"` / `display:none` / `visibility:hidden`）、表单控件、iframe 等非正文内容。

params：

```json
{
  "tab_id": 7,
  "url": "https://example.com/docs",
  "selector": "article",
  "full": false
}
```

- `tab_id`：可选，目标标签页（默认当前激活页）。
- `url`：可选，先导航到该 URL 并等待加载完成，再转换。
- `selector`：可选，只转换匹配该 CSS 选择器的容器（如 `article` / `#content`），优先级最高。
- `full`：可选，默认 `false`；为 `true` 时跳过正文自动提取，转换整个页面。

result：

```json
{
  "tab_id": 7,
  "title": "Example",
  "url": "https://example.com/docs",
  "markdown": "# Example\n\n正文..."
}
```

图片与链接会转成绝对 URL；代码块语言从 `language-*` / `lang-*` / `highlight-*` class 或 `data-lang` 识别。

### get_a11y_tree

读取页面 a11y tree（无障碍树），返回扁平节点列表。适合需要与页面交互（点击 / 填表 / 选择 / 勾选）前先了解页面结构、找出可交互元素的场景：每个可交互节点带 `target`，可直接喂给 `click` / `set_value` / `check` / `select_option` / `clear` / `get_value`。

params：

```json
{
  "tab_id": 7,
  "include_hidden": false,
  "max_nodes": 500
}
```

- `tab_id`：可选，目标标签页（默认当前激活页）。
- `include_hidden`：可选，默认 `false`；为 `true` 时包含隐藏元素（`hidden` / `display:none` / `visibility:hidden` / `aria-hidden`）。
- `max_nodes`：可选，最多返回节点数，默认 500（范围 10-5000），防止大页面输出过大。

result：

```json
{
  "tab_id": 7,
  "title": "Example",
  "url": "https://example.com",
  "count": 42,
  "nodes": [
    { "role": "button", "name": "提交", "value": null, "states": ["enabled"], "depth": 3, "tag": "button", "target": { "by": "css", "value": "#submit", "index": 0 } },
    { "role": "textbox", "name": "用户名", "value": "alice", "states": ["enabled"], "depth": 2, "tag": "input", "target": { "by": "css", "value": "#username", "index": 0 } },
    { "role": "heading", "name": "文档", "value": null, "states": ["enabled"], "depth": 1, "level": 1, "tag": "h1" }
  ]
}
```

- `role` / `name`：无障碍角色与可访问名称，优先用 Chrome 的 `computedRole` / `computedName`，低版本回退到标签/属性推断。
- `value`：输入类元素的当前值（select 为选中项文本），无则为 `null`。
- `states`：状态数组（`enabled` / `disabled` / `checked` / `unchecked` / `expanded` / `collapsed` / `required` / `readonly` / `selected` / `pressed` 等）。
- `level`：仅 heading 角色，标题层级。
- `depth`：DOM 深度（可据此还原树形结构）。
- `target`：仅可交互节点（button / link / textbox / checkbox / radio / combobox / select / slider 等）带定位，可直接喂给 `click` 等指令。

与元素定位行为一致：只遍历 light DOM，不穿透 iframe 与 shadow DOM。

### screenshot

截取页面可见区域截图（默认当前激活标签页），返回 base64 图片 data URL。基于 `chrome.tabs.captureVisibleTab`，捕获的是目标标签页所在窗口的**可见区域**（viewport）。

params：

```json
{
  "tab_id": 7,
  "format": "png",
  "quality": 90,
  "foreground": false
}
```

- `tab_id`：可选，目标标签页（默认当前激活页 / agent 专用窗口激活页）。目标标签页若不是其窗口的激活页会先激活（不抢 OS 焦点）。
- `format`：可选，`png`（默认）/ `jpeg`。
- `quality`：可选，JPEG 质量 0-100（默认 90，仅 `jpeg` 有效）。
- `foreground`：可选，默认 `false`；为 `true` 时先把目标窗口拉到 OS 前台再截图。窗口被其他应用完全遮挡时，截到的可能是遮挡内容，需要此参数。

result：

```json
{
  "tab_id": 7,
  "url": "https://example.com",
  "title": "Example",
  "mime": "image/png",
  "format": "png",
  "width": 1280,
  "height": 720,
  "size": 18760,
  "data": "data:image/png;base64,iVBORw0KGgo..."
}
```

- `data`：完整 data URL（`data:image/png;base64,...` / `data:image/jpeg;base64,...`），`size` 为 base64 字节数。
- `width` / `height`：视口尺寸；`chrome://` 等无法注入脚本的受限页面为 `null`（截图本身不受影响）。
- 只截可见区域，不包含滚动到视口外的内容；需要看页面其他部分时先 `scroll` 再截。

### net_monitor

页面网络监听（被动）：把页面**自己发出**的请求/响应体记录进环形 buffer，供配方直接解析
响应拿数据，而不是解析 DOM。hook 从不发起任何请求，响应只经 `response.clone()` tee 一份，
页面完全无感。

实现：`page-net-hook.js` 以 `document_start` + `world: 'MAIN'` 注入（`chrome.scripting`
动态内容脚本，先于页面脚本执行，能抓到页面初始化阶段的大请求）；ISOLATED 世界经
`window.postMessage` 查询 hook 拉取增量。站点无关，不解析任何业务数据。

三个 action：

**start** —— 注册动态内容脚本（幂等，重复 start 会先注销再注册）：

```json
{ "action": "start", "url_patterns": ["*://trends.google.com/*"], "tab_id": 7 }
```

- `url_patterns`：match pattern 列表，默认 `["*://trends.google.com/*"]`。
- `tab_id`（可选）：对**已加载**页面按需补注入 hook（只影响后续请求；页面初始化阶段的
  请求抓不到，配方应在 `new_tab` 之前 start）。
- result：`{ "ok": true, "patterns": [...], "registered": true, "registration_error": null, "injected": false, "build": "NET1" }`
- 注册失败（`registered: false` + `registration_error`）不视为错误：按需注入兜底仍然可用。
  实测本 Chrome 版本的 `registerContentScripts` 里 `js` 只接受 `string[]`（文件名数组），
  与 `chrome.scripting` 类型定义（`ScriptSource[]`）不一致，扩展按字符串数组传。
- 窗口归属：`net_monitor` 与页面方法一样落在本 client 的默认窗口（参与任务窗口作用域，
  空窗口集会触发 server 的 scope mismatch 拒绝）。

**collect** —— 拉取增量：

```json
{ "action": "collect", "tab_id": 7, "since_seq": 0, "url_regex": "batchexecute", "body_max": 262144 }
```

- `since_seq`：只返回 `seq` 大于该值的条目（分页轮询用）。
- `url_regex`：URL 过滤（JS 正则，非法则忽略）。
- `body_max`：出口截断，默认 262144 字节，`0` 表示不截断（单条上限 2MB，环形共 64 条）。
- result：`{ "tab_id": 7, "hook": true, "seq": 12, "entries": [ { "seq": 1, "url": "...", "method": "POST", "status": 200, "mime": "text/plain", "at": 2345, "bytes": 1638400, "body": "...", "truncated": false, "note": null } ] }`

`hook: false` 表示页面里没有 hook（页面早于注册加载且未补注入）；`note` 说明响应体为何
缺失（`mime-skipped` / `tee-failed` / `fetch-error` / `responseType:...`）。

**stop** —— 注销动态脚本：`{ "action": "stop" }` → `{ "ok": true }`。

约束：二进制 mime（image/audio/video/font/octet-stream）只记元信息不存体；注册窗口期内
匹配 pattern 的所有标签页（含用户自己的）都会被记录，数据只进内存、随文档销毁，配方结束
必须 stop。

## 服务端错误

| error | 场景 |
|-------|------|
| `missing id` | 请求没有 id |
| `no extension connected` | 没有插件连接时收到 client 请求 |
| `timeout: extension did not respond in 30s` | 插件 30 秒未响应 |
| `expected hello message` / `hello must declare role` / `invalid hello` | 握手不合法 |

## 扩展方向

- 多 extension：握手增加 `browser_id`，请求通过 `params.browser_id` 指定。
- 鉴权：握手增加 `token`。
