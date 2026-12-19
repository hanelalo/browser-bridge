import { defineBackground } from '#imports';

const SERVER_URL =
  (import.meta.env as Record<string, string | undefined>).WXT_PUBLIC_BRIDGE_URL ??
  'ws://127.0.0.1:9225';

let ws: WebSocket | null = null;
let reconnectTimer: ReturnType<typeof setTimeout> | null = null;
let pingTimer: ReturnType<typeof setInterval> | null = null;
// pong 看门狗：ping 只发不验时，TCP half-open（如系统睡眠唤醒）会让 send() 静默
// 写进死 socket，readyState 一直是 OPEN，连接"假活"十几分钟才被 TCP 重传超时拆穿。
let pongTimer: ReturnType<typeof setTimeout> | null = null;
let reconnectDelayMs = 500;
let status: 'connecting' | 'connected' | 'disconnected' = 'disconnected';
// Chrome documents a maximum of two captureVisibleTab calls per second. Keep
// the limit across windows so three concurrent tasks cannot trip that quota.
let nextScreenshotAt = 0;

// bridge 自动打开的标签页（new_tab / click --new-tab），tabId -> 创建者 client_id（'' 表示未知/手动场景）。
// close_auto_tabs 支持按 owner 隔离：多 agent 场景下各自只能清理自己创建的标签页。
// 存 chrome.storage.session，service worker 重启也不丢；浏览器重启后自然失效。
let autoTabs: Map<number, string> = new Map();

// click 请求 new_tab 时的捕获窗口：按源标签页记录，允许不同窗口同时点击
// target="_blank" 链接而不会互相覆盖归属。
const newTabClickCaptures: Map<number, { until: number; owner: string }> = new Map();

// MCP agent 专用窗口（client_id -> windowId）：agent 的操作默认落在独立窗口里，
// 不再占用用户当前窗口/当前激活页，也不会抢窗口焦点。
let agentWindows: Map<string, number> = new Map();
const creatingAgentWindows = new Map<string, Promise<number>>();

// bridge 自建的全部窗口（agent 专用窗口 + new_window 显式创建的窗口）。
// server 用它区分"bridge 管理的窗口"与用户自己的窗口，并在连接时对账。
const bridgeWindows: Set<number> = new Set();

async function saveBridgeWindows(): Promise<void> {
  try {
    await chrome.storage.session.set({ bridgeWindows: Array.from(bridgeWindows) });
  } catch {
    // session 存储不可用时退回仅内存记录
  }
}

function trackBridgeWindow(windowId: number | null | undefined): void {
  if (windowId == null) return;
  bridgeWindows.add(windowId);
  void saveBridgeWindows();
}
let extensionInstanceId = '';
type ExecutionRecord = {
  state: 'running' | 'unknown';
  window_ids: number[];
  started_at: number;
};
const executions = new Map<string, ExecutionRecord>();
/** 执行条目最大寿命。server 侧客户端超时上限 600s，再加余量：超过后条目只可能
 *  是挂起或丢失（SW 的 await 链随 worker 死亡，不存在"还在执行"的超龄条目），
 *  继续保留只会永久占用窗口锁与全局并发额度。 */
const EXECUTION_MAX_AGE_MS = 660_000;
let journalWrites: Promise<void> = Promise.resolve();

type WindowTaskSnapshot = {
  window_id: number;
  running: unknown[];
  pending: unknown[];
};
const snapshotWaiters = new Map<string, {
  resolve: (value: WindowTaskSnapshot) => void;
  reject: (error: Error) => void;
  timer: ReturnType<typeof setTimeout>;
}>();

function failSnapshotWaiters(message: string): void {
  for (const waiter of snapshotWaiters.values()) {
    clearTimeout(waiter.timer);
    waiter.reject(new Error(message));
  }
  snapshotWaiters.clear();
}

function requestWindowTasks(windowId: number): Promise<WindowTaskSnapshot> {
  const socket = ws;
  if (!socket || socket.readyState !== WebSocket.OPEN) {
    return Promise.reject(new Error('未连接 bridge server'));
  }
  const id = `window-tasks-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      snapshotWaiters.delete(id);
      reject(new Error('查询任务超时，请确认 bridge-server 已升级'));
    }, 4_000);
    snapshotWaiters.set(id, { resolve, reject, timer });
    send(socket, { id, method: '_window_tasks', params: { window_id: windowId } });
  });
}

function settleSnapshot(msg: {
  id?: unknown;
  success?: unknown;
  result?: unknown;
  error?: unknown;
}): boolean {
  if (typeof msg.id !== 'string') return false;
  const waiter = snapshotWaiters.get(msg.id);
  if (!waiter) return false;
  snapshotWaiters.delete(msg.id);
  clearTimeout(waiter.timer);
  if (msg.success === true) waiter.resolve((msg.result ?? {}) as WindowTaskSnapshot);
  else waiter.reject(new Error(typeof msg.error === 'string' ? msg.error : '查询任务失败'));
  return true;
}

function saveExecutionJournal(): Promise<void> {
  // Only unfinished execution metadata survives worker restarts. Results can
  // contain screenshots or full pages and must never enter session storage.
  const snapshot = Array.from(executions, ([id, record]) => [id, {
    state: record.state, window_ids: record.window_ids,
  }]);
  const write = journalWrites.catch(() => {}).then(() =>
    chrome.storage.session.set({ bridgeExecutions: snapshot }),
  );
  journalWrites = write;
  return write;
}

async function saveAutoTabs(): Promise<void> {
  try {
    await chrome.storage.session.set({ autoTabs: Array.from(autoTabs.entries()) });
  } catch {
    // session 存储不可用时退回仅内存记录
  }
}

async function saveAgentWindows(): Promise<void> {
  try {
    await chrome.storage.session.set({ agentWindows: Array.from(agentWindows.entries()) });
  } catch {
    // session 存储不可用时退回仅内存记录
  }
}

let stateReady: Promise<void>;
async function restoreState(): Promise<void> {
  const saved = await chrome.storage.session.get(['bridgeInstanceId', 'bridgeExecutions']);
  extensionInstanceId = typeof saved.bridgeInstanceId === 'string'
    ? saved.bridgeInstanceId : crypto.randomUUID();
  for (const [id, record] of (saved.bridgeExecutions ?? []) as Array<[string, { state: string; window_ids: number[] }]>) {
    if (record.state === 'running' || record.state === 'unknown') {
      executions.set(id, { state: 'unknown', window_ids: record.window_ids, started_at: Date.now() });
    }
  }
  // Replace the old result cache before any other write, even if it already
  // fills the quota. Preserve unfinished operations so their locks survive.
  await saveExecutionJournal();
  await chrome.storage.session.set({ bridgeInstanceId: extensionInstanceId });
  try {
    const got = await chrome.storage.session.get('autoTabs');
    if (Array.isArray(got.autoTabs)) {
      autoTabs = new Map(
        (got.autoTabs as Array<[number, string]>).map(([id, owner]) => [Number(id), String(owner ?? '')]),
      );
    }
  } catch {
    // ignore
  }
  try {
    const got = await chrome.storage.session.get('agentWindows');
    if (Array.isArray(got.agentWindows)) {
      agentWindows = new Map(
        (got.agentWindows as Array<[string, number]>).map(([cid, wid]) => [
          String(cid),
          Number(wid),
        ]),
      );
    }
  } catch {
    // ignore
  }
  try {
    const got = await chrome.storage.session.get('bridgeWindows');
    if (Array.isArray(got.bridgeWindows)) {
      for (const wid of got.bridgeWindows as number[]) bridgeWindows.add(Number(wid));
    }
  } catch {
    // ignore
  }
  // 清理已失效的窗口记录（例如用户手动关闭了专用窗口）
  await Promise.all(
    Array.from(agentWindows.entries()).map(async ([cid, wid]) => {
      try {
        await chrome.windows.get(wid);
      } catch {
        agentWindows.delete(cid);
        void saveAgentWindows();
      }
    }),
  );
  await Promise.all(
    Array.from(bridgeWindows).map(async (wid) => {
      try {
        await chrome.windows.get(wid);
      } catch {
        bridgeWindows.delete(wid);
        void saveBridgeWindows();
      }
    }),
  );
  chrome.tabs.onCreated.addListener((tab) => {
    const capture = tab.openerTabId != null ? newTabClickCaptures.get(tab.openerTabId) : undefined;
    if (capture && Date.now() <= capture.until && tab.id != null) {
      autoTabs.set(tab.id, capture.owner);
      newTabClickCaptures.delete(tab.openerTabId as number);
      void saveAutoTabs();
    }
    if (ws && tab.id != null && tab.windowId != null && bridgeWindows.has(tab.windowId)) {
      send(ws, { method: '_tab_created', params: { tab_id: tab.id, window_id: tab.windowId } });
    }
  });
  chrome.tabs.onRemoved.addListener((id, removeInfo) => {
    const wasAuto = autoTabs.delete(id);
    if (wasAuto) void saveAutoTabs();
    const inBridge = removeInfo?.windowId != null && bridgeWindows.has(removeInfo.windowId);
    if (ws && (wasAuto || inBridge)) {
      send(ws, { method: '_tab_removed', params: { tab_id: id, window_id: removeInfo?.windowId ?? null } });
    }
  });
  chrome.windows.onRemoved.addListener((windowId) => {
    if (ws) send(ws, { method: '_window_removed', params: { window_id: windowId } });
    void syncExecutions([]).catch(() => {});
    let changed = false;
    for (const [cid, wid] of agentWindows) {
      if (wid === windowId) {
        agentWindows.delete(cid);
        changed = true;
      }
    }
    if (changed) void saveAgentWindows();
    if (bridgeWindows.delete(windowId)) void saveBridgeWindows();
  });
}

function setStatus(next: typeof status): void {
  status = next;
  // 通知 popup（没有打开时静默失败）
  chrome.runtime.sendMessage({ type: 'status_changed', status, url: SERVER_URL }).catch(() => {});
}

function connect(): void {
  if (!extensionInstanceId) {
    void stateReady.then(connect);
    return;
  }
  if (ws && (ws.readyState === WebSocket.OPEN || ws.readyState === WebSocket.CONNECTING)) return;
  if (reconnectTimer) {
    clearTimeout(reconnectTimer);
    reconnectTimer = null;
  }
  setStatus('connecting');
  const socket = new WebSocket(SERVER_URL);
  ws = socket;

  socket.onopen = () => {
    reconnectDelayMs = 1000;
    socket.send(JSON.stringify({ type: 'hello', role: 'extension', name: 'browser-bridge', client_id: extensionInstanceId }));
    setStatus('connected');
    startPing(socket);
    void closeOffscreen();
    // 上报现存 bridge 窗口/标签页清单（server 重启后重建资源队列）
    void pushBridgeInventory(socket).catch(() => {});
  };

  socket.onmessage = (event) => {
    void handleMessage(socket, String(event.data));
  };

  socket.onclose = () => {
    if (ws === socket) ws = null;
    stopPing();
    failSnapshotWaiters('未连接 bridge server');
    setStatus('disconnected');
    scheduleReconnect();
    void ensureOffscreen();
  };

  socket.onerror = () => socket.close();
}

function scheduleReconnect(): void {
  if (reconnectTimer) return;
  reconnectTimer = setTimeout(() => {
    reconnectTimer = null;
    reconnectDelayMs = Math.min(reconnectDelayMs * 2, 5_000);
    connect();
  }, reconnectDelayMs);
}

/** 断开期间创建 offscreen 唤醒源：它每 5 秒发消息把休眠的 worker 叫醒重连。
 *  已连接/连接中不需要它，直接跳过。 */
async function ensureOffscreen(): Promise<void> {
  if (ws && (ws.readyState === WebSocket.OPEN || ws.readyState === WebSocket.CONNECTING)) return;
  try {
    if (await chrome.offscreen.hasDocument()) return;
  } catch {
    // 旧版 Chrome 没有 hasDocument：直接尝试创建，失败即视为已存在
  }
  try {
    await chrome.offscreen.createDocument({
      url: 'offscreen.html',
      reasons: ['DOM_SCRAPING'],
      justification: '断开期间每 5 秒唤醒 service worker 重连 bridge server',
    });
  } catch {
    // 已存在或创建失败：下一次 onclose 会再尝试
  }
}

/** 连上后关闭 offscreen 唤醒源，平时零开销。 */
async function closeOffscreen(): Promise<void> {
  try {
    await chrome.offscreen.closeDocument();
  } catch {
    // 没有文档时忽略
  }
}

function startPing(socket: WebSocket): void {
  stopPing();
  pingTimer = setInterval(() => {
    if (socket.readyState === WebSocket.OPEN) {
      socket.send(JSON.stringify({ id: `ping-${Date.now()}`, method: 'ping', params: {} }));
      // 5 秒内没等到 pong 视为死连接（half-open 时 readyState 一直是 OPEN），
      // 主动 close 触发 onclose，走既有退避重连 + offscreen 唤醒路径。
      if (pongTimer) clearTimeout(pongTimer);
      pongTimer = setTimeout(() => {
        pongTimer = null;
        if (socket.readyState === WebSocket.OPEN) socket.close();
      }, 5_000);
    }
  }, 15_000);
}

function stopPing(): void {
  if (pingTimer) {
    clearInterval(pingTimer);
    pingTimer = null;
  }
  if (pongTimer) {
    clearTimeout(pongTimer);
    pongTimer = null;
  }
}

function send(socket: WebSocket, msg: unknown): void {
  if (socket.readyState === WebSocket.OPEN) socket.send(JSON.stringify(msg));
}

async function handleMessage(socket: WebSocket, raw: string): Promise<void> {
  let msg: {
    id?: unknown;
    method?: unknown;
    params?: Record<string, unknown>;
    client_id?: unknown;
    success?: unknown;
    result?: unknown;
    error?: unknown;
  };
  try {
    msg = JSON.parse(raw);
  } catch {
    return;
  }
  if (!msg || typeof msg !== 'object') return;
  if (settleSnapshot(msg)) return;
  // ping 的 pong 响应（无 method）：喂看门狗
  if (typeof msg.id === 'string' && msg.id.startsWith('ping-')) {
    if (pongTimer) {
      clearTimeout(pongTimer);
      pongTimer = null;
    }
    return;
  }
  if (typeof msg.id !== 'string') return;
  // 没有 method 的是服务端响应（如 pong），忽略
  if (typeof msg.method !== 'string') return;

  if (msg.method === 'ping') {
    send(socket, { id: msg.id, success: true, result: { pong: true } });
    return;
  }

  try {
    await stateReady;
    // 先丢弃超龄执行条目（含通知 server），避免挂起/丢失的记录卡死窗口准入
    expireStaleExecutions();
    const clientId = typeof msg.client_id === 'string' ? msg.client_id : '';
    if (msg.method === '_resolve_target') {
      const p = msg.params ?? {};
      const result = await resolveTarget(String(p.method ?? ''), (p.params ?? {}) as Record<string, unknown>, clientId);
      send(socket, { id: msg.id, success: true, result });
      return;
    }
    if (msg.method === '_sync_executions') {
      const ids = Array.isArray(msg.params?.ids) ? msg.params.ids as string[] : [];
      send(socket, { id: msg.id, success: true, result: await syncExecutions(ids) });
      return;
    }
    if (msg.method === 'list_tabs' || msg.method === 'list_windows') {
      send(socket, { id: msg.id, success: true, result: await execute(msg.method, msg.params ?? {}, clientId) });
      return;
    }
    // server 直发的容量逐出指令：不带 _window_ids、
    // 不经 resolve+admit、不占执行容量。带 _window_ids 的是普通客户端指令，走正常准入。
    const directParams = (msg.params ?? {}) as Record<string, unknown>;
    if (
      !Array.isArray(directParams._window_ids)
      && (msg.method === 'close_tab' || msg.method === 'close_window')
    ) {
      const result = await execute(msg.method, directParams, clientId);
      send(socket, { id: msg.id, success: true, result });
      return;
    }
    if (executions.has(msg.id)) return; // An unfinished dispatch is still occupying its window.
    const windows = msg.params?._window_ids;
    if (!Array.isArray(windows) || windows.some((id) => typeof id !== 'number')) {
      throw new Error('server must resolve and admit the target before execution; update bridge-server');
    }
    if (executions.size >= 3) {
      throw new Error('browser execution capacity is still reserved by running or unresolved operations');
    }
    for (const record of executions.values()) {
      if (record.window_ids.some((id) => windows.includes(id))) {
        throw new Error('window still has an executing or unresolved browser operation');
      }
    }
    // Persist before starting browser code. After a service-worker restart a
    // running entry becomes unknown, never assumed to have stopped.
    const record: ExecutionRecord = { state: 'running', window_ids: windows as number[], started_at: Date.now() };
    executions.set(msg.id, record);
    try {
      await saveExecutionJournal();
    } catch (error) {
      executions.delete(msg.id);
      throw error;
    }
    let response: Record<string, unknown>;
    try {
      await validateExecutionScope(msg.method, msg.params ?? {}, record.window_ids);
      const result = await execute(msg.method, msg.params ?? {}, clientId);
      response = { id: msg.id, success: true, result };
    } catch (error) {
      response = { id: msg.id, success: false, error: error instanceof Error ? error.message : String(error) };
    }
    executions.delete(msg.id);
    await saveExecutionJournal().catch(() => {});
    send(ws?.readyState === WebSocket.OPEN ? ws : socket, response);
  } catch (err) {
    send(socket, {
      id: msg.id,
      success: false,
      error: err instanceof Error ? err.message : String(err),
    });
  }
}

/** Resolve physical resources before the server attempts admission. The
 * returned params pin tabs/windows and freeze cleanup targets. */
async function resolveTarget(
  method: string,
  input: Record<string, unknown>,
  clientId: string,
): Promise<{ window_ids: number[]; params: Record<string, unknown>; needs_default_window?: boolean }> {
  const params = Object.fromEntries(Object.entries(input).filter(([key]) => !key.startsWith('_')));
  for (const field of ['window_id', 'tab_id']) {
    if (params[field] != null && (typeof params[field] !== 'number' || !Number.isInteger(params[field]) || (params[field] as number) < 0)) {
      throw new Error(`${field} must be a non-negative integer`);
    }
  }
  if (method === 'new_window') {
    if (params.task_id != null) throw new Error('new_window must be called outside an existing window task');
    return { window_ids: [], params };
  }
  if (method === 'close_auto_tabs') {
    const owner = typeof params.owner === 'string' && params.owner ? params.owner : null;
    const targetWindow = requestedWindowId(params);
    const tabs = (await Promise.all(Array.from(autoTabs).filter(([, cid]) => owner == null || cid === owner)
      .map(([id]) => chrome.tabs.get(id).catch(() => null))))
      .filter((tab): tab is chrome.tabs.Tab => tab != null && (targetWindow == null || tab.windowId === targetWindow));
    params._tabs = tabs.map((tab) => ({ tab_id: tab.id, window_id: tab.windowId }));
    return { window_ids: Array.from(new Set(tabs.map((tab) => tab.windowId))).sort((a, b) => a - b), params };
  }
  if (method === 'close_agent_window') {
    const owner = typeof params.owner === 'string' && params.owner ? params.owner : clientId;
    const windowId = agentWindows.get(owner);
    params._resolved = true;
    params.window_id = windowId ?? null;
    return { window_ids: windowId == null ? [] : [windowId], params };
  }
  if (method === 'close_window') {
    const windowId = requestedWindowId(params);
    if (windowId == null) throw new Error('close_window requires window_id');
    await chrome.windows.get(windowId);
    return { window_ids: [windowId], params };
  }
  const pageMethods = ['task_begin', 'new_tab', 'close_tab', 'activate_tab', 'navigate', 'click', 'click_at',
    'press_key', 'run_script', 'scroll', 'set_value', 'check', 'select_option', 'clear', 'get_value',
    'upload_file', 'scrape', 'get_page_content', 'get_page_markdown', 'get_a11y_tree', 'screenshot',
    // net_monitor 与页面方法一样落在本 client 的默认窗口：与配方的 new_tab 同窗口，
    // 任务窗口作用域保持一致（空窗口集会触发 server 的 scope mismatch 拒绝）。
    'net_monitor'];
  if (!pageMethods.includes(method)) throw new Error(`unknown method: ${method}`);
  if (method === 'new_tab') {
    const targetWindow = requestedWindowId(params);
    if (targetWindow != null) {
      await chrome.windows.get(targetWindow);
      params.window_id = targetWindow;
      delete params.tab_id;
      return { window_ids: [targetWindow], params };
    }
    if (params.tab_id != null) {
      const tab = await chrome.tabs.get(params.tab_id as number);
      params.window_id = tab.windowId;
      delete params.tab_id;
      return { window_ids: [tab.windowId], params };
    }
    const known = agentWindows.get(clientId);
    const existing = known == null ? null : await chrome.windows.get(known).catch(() => null);
    if (!existing) return { window_ids: [], params, needs_default_window: true };
    const wid = existing.id ?? known!;
    params.window_id = wid;
    delete params.tab_id;
    return { window_ids: [wid], params };
  }
  // Target discovery must stay read-only. Ask the server to schedule default
  // window creation under its global limit, then resolve again.
  // 所有连接（含 CLI）缺省都走自己的 bridge 专用窗口：不指定 tab/window 且
  // 专用窗口还不存在时，让 server 在其容量管理下引导创建默认窗口。
  if (params.tab_id == null && requestedWindowId(params) == null) {
    const known = agentWindows.get(clientId);
    const existing = known == null ? null : await chrome.windows.get(known).catch(() => null);
    if (!existing) return { window_ids: [], params, needs_default_window: true };
  }
  const tab = await resolveTab(params.tab_id as number | undefined, clientId, requestedWindowId(params));
  if (tab.id == null) throw new Error('tab has no id');
  params.tab_id = tab.id;
  params.window_id = tab.windowId;
  return { window_ids: [tab.windowId], params };
}

async function validateExecutionScope(method: string, params: Record<string, unknown>, windows: number[]): Promise<void> {
  if (method === 'new_window' || method === '_ensure_default_window') return;
  if (method === 'close_auto_tabs') {
    for (const target of params._tabs as Array<{ tab_id: number; window_id: number }>) {
      const tab = await chrome.tabs.get(target.tab_id).catch(() => null);
      if (tab && (tab.windowId !== target.window_id || !windows.includes(tab.windowId))) {
        throw new Error('cleanup target moved to another window; resolve again');
      }
    }
    return;
  }
  if (params.window_id == null && method === 'close_agent_window') return;
  const windowId = requestedWindowId(params);
  if (windowId == null || !windows.includes(windowId)) throw new Error('target window does not match execution permit');
  if (method !== 'new_tab' && params.tab_id != null) {
    const tab = await chrome.tabs.get(params.tab_id as number);
    if (tab.windowId !== windowId) throw new Error('target tab moved to another window; resolve again');
  }
}

/** 丢弃超过最大寿命的执行条目，并通知 server 释放对应额度与窗口锁。
 *  超龄条目只可能是挂起或丢失；server 侧对采纳的孤儿执行另有等长租期兜底。 */
function expireStaleExecutions(): string[] {
  const now = Date.now();
  const expired = Array.from(executions.entries())
    .filter(([, record]) => now - record.started_at > EXECUTION_MAX_AGE_MS)
    .map(([id]) => id);
  if (expired.length === 0) return [];
  for (const id of expired) executions.delete(id);
  void saveExecutionJournal().catch(() => {});
  for (const id of expired) {
    if (ws && ws.readyState === WebSocket.OPEN) {
      send(ws, { method: '_execution_expired', params: { id } });
    }
  }
  return expired;
}

async function syncExecutions(ids: string[]): Promise<unknown> {
  expireStaleExecutions();
  const present = new Set((await chrome.windows.getAll()).map((win) => win.id));
  const result: Array<Record<string, unknown>> = [];
  for (const id of new Set([...ids, ...executions.keys()])) {
    const entry = executions.get(id);
    if (entry && entry.window_ids.length > 0 && entry.window_ids.every((wid) => !present.has(wid))) {
      executions.delete(id);
      result.push({ id, state: 'closed' });
    } else if (!entry) {
      // A missing ID has no unfinished execution. The caller may submit a new
      // request; there is no completed result to recover or replay.
      result.push({ id, state: 'finished' });
    } else if (entry.state === 'unknown') {
      // SW 重启恢复的条目：await 链已随旧 worker 死亡，不可能再产出结果。
      // 按 finished 上报并删除，让 server 释放额度，而不是把额度永久占住。
      executions.delete(id);
      result.push({ id, state: 'finished' });
    } else {
      result.push({ id, state: entry.state, window_ids: entry.window_ids });
    }
  }
  await saveExecutionJournal();
  return { executions: result };
}

async function execute(
  method: string,
  params: Record<string, unknown>,
  clientId: string,
): Promise<unknown> {
  switch (method) {
    case '_ensure_default_window': {
      const windowId = await ensureAgentWindow(clientId);
      const tabs = await chrome.tabs.query({ windowId });
      return { window_id: windowId, tab_id: tabs.find((tab) => tab.active)?.id ?? tabs[0]?.id ?? null };
    }
    case 'list_windows':
      return listWindows();
    case 'new_window':
      return newWindow(params, clientId);
    case 'close_window':
      return closeWindow(params);
    case 'list_tabs':
      return listTabs();
    case 'close_tab':
      return closeTab(params, clientId);
    case 'new_tab':
      return newTab(params, clientId);
    case 'activate_tab':
      return activateTab(params, clientId);
    case 'close_auto_tabs':
      return closeAutoTabs(params);
    case 'close_agent_window':
      return closeAgentWindow(params, clientId);
    case 'navigate':
      return navigate(params, clientId);
    case 'click':
      return runPageOp('click', normalizeTarget(params), clientId);
    case 'press_key':
      return pressKey(params, clientId);
    case 'run_script':
      return runScript(params, clientId);
    case 'net_monitor':
      return netMonitor(params, clientId);
    case 'click_at':
    case 'scroll':
    case 'set_value':
    case 'check':
    case 'select_option':
    case 'clear':
    case 'get_value':
    case 'upload_file':
    case 'scrape':
      return runPageOp(method, params, clientId);
    case 'get_page_content':
      return getPageContent(params, clientId);
    case 'get_page_markdown':
      return getPageMarkdown(params, clientId);
    case 'get_a11y_tree':
      return getA11yTree(params, clientId);
    case 'screenshot':
      return screenshot(params, clientId);
    default:
      throw new Error(`unknown method: ${method}`);
  }
}

/** 兼容旧协议：只传 selector 时补成统一的 target 结构。 */
function normalizeTarget(params: Record<string, unknown>): Record<string, unknown> {
  if (params.target == null && typeof params.selector === 'string') {
    return { ...params, target: { by: 'css', value: params.selector } };
  }
  return params;
}

/** 在指定标签页里跑页面级操作（统一入口）。 */
async function runPageOp(
  op: string,
  params: Record<string, unknown>,
  clientId: string,
): Promise<unknown> {
  const tab = await resolveTab(params.tab_id as number | undefined, clientId, requestedWindowId(params));
  if (tab.id == null) throw new Error('tab has no id');
  // 预登记：本次点击要求新开标签页时，开 3 秒窗口等 onCreated 按 openerTabId 捕获
  if ((op === 'click' || op === 'click_at') && params.new_tab === true) {
    newTabClickCaptures.set(tab.id, { until: Date.now() + 3000, owner: clientId });
  }
  try {
    const [result] = await chrome.scripting.executeScript({
      target: { tabId: tab.id },
      func: pageOp,
      args: [op, params],
    });
    const r = (result?.result ?? {}) as { __bridge_error?: string; open_url?: string };
    if (r.__bridge_error) throw new Error(r.__bridge_error);
    // new_tab 锚点：由扩展创建标签页，精确记录并返回新 tab id，便于后续链式操作。
    // 始终开在 bridge 窗口（指定窗口或调用方专用窗口），响应带 window_id 供 server 记账。
    if (typeof r.open_url === 'string' && r.open_url) {
      const targetWindow = requestedWindowId(params);
      const nt = await chrome.tabs.create({
        windowId: targetWindow ?? (await ensureAgentWindow(clientId)),
        url: r.open_url,
        active: true,
      });
      if (nt.id != null) {
        autoTabs.set(nt.id, clientId);
        void saveAutoTabs();
      }
      const { open_url: _openUrl, ...rest } = r;
      return { ...rest, tab_id: nt.id, window_id: nt.windowId ?? null };
    }
    return { ...r, tab_id: tab.id };
  } catch (err) {
    // 操作失败则作废捕获窗口，避免误记
    newTabClickCaptures.delete(tab.id);
    throw err;
  }
}

/** 模拟按键；可选 wait_load：按键触发导航后等页面加载完成。 */
async function pressKey(params: Record<string, unknown>, clientId = ''): Promise<unknown> {
  const result = await runPageOp('press_key', params, clientId);
  if (params.wait_load === true) {
    const tab = await resolveTab(params.tab_id as number | undefined, clientId, requestedWindowId(params));
    if (tab.id != null) await waitTabComplete(tab.id);
  }
  return result;
}

/** 轮询等待标签页加载完成（比监听 onUpdated 更抗竞态）。 */
async function waitTabComplete(tabId: number, timeoutMs = 30_000): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const tab = await chrome.tabs.get(tabId);
    if (tab.status === 'complete') return;
    await new Promise((r) => setTimeout(r, 200));
  }
  throw new Error('tab load timeout');
}

/**
 * 注册在 USER_SCRIPT 世界的求值监听器：收到 bridge_eval 消息后执行任意 JS。
 * 该世界豁免页面 CSP（配合 configureWorld 允许 unsafe-eval），
 * 因此 new Function 不会被页面 CSP 拦截。
 */
const BRIDGE_EVAL_SCRIPT = `
(() => {
  const serialize = (v, seen = new Set()) => {
    if (v === null || v === undefined) return v ?? null;
    const t = typeof v;
    if (t === 'string' || t === 'boolean') return v;
    if (t === 'number') return Number.isFinite(v) ? v : String(v);
    if (t === 'bigint') return v.toString();
    if (v instanceof Element) {
      return {
        __element: v.tagName.toLowerCase(),
        id: v.id || null,
        text: (v.textContent ?? '').trim().slice(0, 300),
      };
    }
    if (Array.isArray(v)) {
      if (seen.has(v)) return '[Circular]';
      seen.add(v);
      return v.map((x) => serialize(x, seen));
    }
    if (t === 'object') {
      if (seen.has(v)) return '[Circular]';
      seen.add(v);
      const out = {};
      for (const [k, x] of Object.entries(v)) out[k] = serialize(x, seen);
      return out;
    }
    return String(v);
  };
  chrome.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
    if (!msg || msg.type !== 'bridge_eval') return;
    try {
      const fn = new Function('"use strict"; return (' + msg.code + ');');
      const value = fn();
      if (value && typeof value.then === 'function') {
        value.then(
          (r) => sendResponse({ ok: true, result: serialize(r) }),
          (e) => sendResponse({ ok: false, error: e && e.message ? e.message : String(e) }),
        );
        return true;
      }
      sendResponse({ ok: true, result: serialize(value) });
    } catch (e) {
      sendResponse({ ok: false, error: e && e.message ? e.message : String(e) });
    }
  });
})();
`;

let userScriptSetup: Promise<void> | null = null;

/** 确保 USER_SCRIPT 世界已配置 unsafe-eval 且监听器已注册。 */
async function ensureEvalUserScript(): Promise<void> {
  if (!chrome.userScripts?.register) {
    throw new Error(
      'chrome.userScripts 不可用：Chrome 138+ 需要在扩展详情页开启「允许用户脚本」开关',
    );
  }
  if (!userScriptSetup) {
    userScriptSetup = (async () => {
      try {
        await chrome.userScripts.configureWorld({
          csp: "script-src 'self' 'unsafe-eval'",
          messaging: true,
        });
      } catch {
        // 低版本没有 configureWorld，沿用默认世界
      }
      const existing = await chrome.userScripts.getScripts();
      if (!existing.some((s) => s.id === 'bridge-eval')) {
        await chrome.userScripts.register([
          {
            id: 'bridge-eval',
            matches: ['<all_urls>'],
            runAt: 'document_start',
            js: [{ code: BRIDGE_EVAL_SCRIPT }],
          },
        ]);
      }
    })();
  }
  return userScriptSetup;
}

/**
 * 在页面里执行任意 JS（返回 JSON 序列化结果）。
 * 优先用 chrome.userScripts.execute（Chrome 135+，无需刷新页面）；
 * 低版本退回注册式 userScript + messaging（Chrome 120+，页面需在注册后加载）。
 */
async function runScript(params: Record<string, unknown>, clientId = ''): Promise<unknown> {
  const tab = await resolveTab(params.tab_id as number | undefined, clientId, requestedWindowId(params));
  if (tab.id == null) throw new Error('tab has no id');
  const code = String(params.code ?? '');
  if (!code) throw new Error('run_script requires params.code');

  // 优先：userScripts.execute 按需注入（当前页面无需刷新）
  if (chrome.userScripts?.execute) {
    await ensureEvalUserScript();
    const injected = `
      (async () => {
        const __serialize = (v, seen = new Set()) => {
          if (v === null || v === undefined) return v ?? null;
          const t = typeof v;
          if (t === 'string' || t === 'boolean') return v;
          if (t === 'number') return Number.isFinite(v) ? v : String(v);
          if (t === 'bigint') return v.toString();
          if (v instanceof Element) {
            return {
              __element: v.tagName.toLowerCase(),
              id: v.id || null,
              text: (v.textContent ?? '').trim().slice(0, 300),
            };
          }
          if (Array.isArray(v)) {
            if (seen.has(v)) return '[Circular]';
            seen.add(v);
            return v.map((x) => __serialize(x, seen));
          }
          if (t === 'object') {
            if (seen.has(v)) return '[Circular]';
            seen.add(v);
            const out = {};
            for (const [k, x] of Object.entries(v)) out[k] = __serialize(x, seen);
            return out;
          }
          return String(v);
        };
        try {
          const __code = ${JSON.stringify(code)};
          const fn = new Function('"use strict"; return (' + __code + ');');
          const value = await fn();
          return { __ok: true, value: __serialize(value) };
        } catch (err) {
          return { __ok: false, error: err && err.message ? err.message : String(err) };
        }
      })()
    `;
    const [result] = await chrome.userScripts.execute({
      target: { tabId: tab.id },
      js: [{ code: injected }],
    });
    const r = (result?.result ?? {}) as { __ok?: boolean; value?: unknown; error?: string };
    if (r.__ok) {
      return { result: r.value, tab_id: tab.id };
    }
    throw new Error(r.error ?? 'run_script failed');
  }

  // 兼容：注册式 userScript + messaging
  await ensureEvalUserScript();
  try {
    const resp = (await chrome.tabs.sendMessage(tab.id, {
      type: 'bridge_eval',
      code,
    })) as { ok?: boolean; result?: unknown; error?: string } | undefined;
    if (resp?.ok) return { result: resp.result, tab_id: tab.id };
    throw new Error(resp?.error ?? 'run_script failed');
  } catch (err) {
    const msg = err instanceof Error ? err.message : String(err);
    if (msg.includes('Receiving end does not exist')) {
      throw new Error('run_script: 当前页面在 user script 注册前已加载，请刷新该标签页后重试');
    }
    throw err;
  }
}

/** net_monitor 采集端（ISOLATED 世界）：向 MAIN world 的 hook 发 postMessage
 *  查询并等待回包；hook 不存在（页面早于注册加载）时返回 hook:false。 */
function netCollectOp(filter: {
  since: number;
  urlRegex: string;
}): Promise<{
  hook: boolean;
  seq: number;
  entries: unknown[];
}> {
  return new Promise((resolve) => {
    const queryId = `q${Date.now()}${Math.random().toString(36).slice(2, 8)}`;
    const timeout = setTimeout(() => {
      window.removeEventListener('message', onMsg);
      resolve({ hook: false, seq: 0, entries: [] });
    }, 3000);
    const onMsg = (ev: MessageEvent) => {
      const d = ev.data as
        | { __bridgeNet?: string; queryId?: string; payload?: { hook: boolean; seq: number; entries: unknown[] } }
        | null;
      if (!d || d.__bridgeNet !== 'data' || d.queryId !== queryId) return;
      clearTimeout(timeout);
      window.removeEventListener('message', onMsg);
      resolve(d.payload ?? { hook: true, seq: 0, entries: [] });
    };
    window.addEventListener('message', onMsg);
    window.postMessage({ __bridgeNet: 'collect', queryId, since: filter.since, urlRegex: filter.urlRegex }, '*');
  });
}

const NET_HOOK_SCRIPT_ID = 'bridge-net-hook';
const NET_HOOK_DEFAULT_PATTERNS = ['*://trends.google.com/*'];

/**
 * 页面网络监听（被动抓取页面自己发出的请求/响应体，不重发任何请求）。
 *   - start：把 page-net-hook.js 以 document_start + MAIN world 注册成动态内容
 *     脚本（先于页面脚本执行，能抓到页面初始化阶段的大请求）；传 tab_id 时对
 *     已加载页面按需补注入，只影响后续请求。
 *   - collect：拉取增量（since_seq 之后的、可选 URL 正则过滤），body 可截断。
 *   - stop：注销动态脚本；已加载页面里的 hook 随文档销毁自然消失。
 */
async function netMonitor(params: Record<string, unknown>, clientId = ''): Promise<unknown> {
  const action = String(params.action ?? '');
  if (action === 'start') {
    const patterns = Array.isArray(params.url_patterns) && params.url_patterns.length
      ? (params.url_patterns as string[])
      : NET_HOOK_DEFAULT_PATTERNS;
    let registered = false;
    let registration_error: string | null = null;
    try {
      await chrome.scripting.unregisterContentScripts({ ids: [NET_HOOK_SCRIPT_ID] });
    } catch {
      // 尚未注册过
    }
    try {
      // 注意：此 Chrome 版本的 registerContentScripts 里 js 只接受 string[]（文件名），
      // 与 chrome.scripting 类型定义（ScriptSource[]）不一致，运行时按字符串数组传。
      await chrome.scripting.registerContentScripts([
        {
          id: NET_HOOK_SCRIPT_ID,
          matches: patterns,
          js: ['page-net-hook.js'] as unknown as chrome.scripting.ScriptSource[],
          runAt: 'document_start',
          world: 'MAIN',
          persistAcrossSessions: false,
        },
      ]);
      registered = true;
    } catch (err) {
      // 注册失败不阻断：按需注入兜底（丢 init 阶段请求，晚发请求仍可抓）
      registration_error = err instanceof Error ? err.message : String(err);
    }
    let injected = false;
    if (params.tab_id != null) {
      const tab = await resolveTab(params.tab_id as number, clientId, requestedWindowId(params));
      if (tab.id != null) {
        await chrome.scripting.executeScript({
          target: { tabId: tab.id },
          files: ['page-net-hook.js'],
          world: 'MAIN',
          injectImmediately: true,
        });
        injected = true;
      }
    }
    return { ok: true, patterns, registered, registration_error, injected, build: 'NET1' };
  }
  if (action === 'stop') {
    try {
      await chrome.scripting.unregisterContentScripts({ ids: [NET_HOOK_SCRIPT_ID] });
    } catch {
      // 尚未注册过
    }
    return { ok: true };
  }
  if (action === 'collect') {
    const tab = await resolveTab(params.tab_id as number | undefined, clientId, requestedWindowId(params));
    if (tab.id == null) throw new Error('net_monitor collect requires tab_id');
    const bodyMax = Number(params.body_max ?? 262144);
    const filter = {
      since: Number(params.since_seq ?? 0),
      urlRegex: typeof params.url_regex === 'string' ? params.url_regex : '',
    };
    const [result] = await chrome.scripting.executeScript({
      target: { tabId: tab.id },
      func: netCollectOp,
      args: [filter],
    });
    const payload = (result?.result ?? { hook: false, seq: 0, entries: [] }) as {
      hook: boolean;
      seq: number;
      entries: Array<Record<string, unknown>>;
    };
    // 出口处再截一次 body，避免把 MB 级响应体原样搬过 WebSocket
    const entries =
      bodyMax > 0
        ? payload.entries.map((e) => {
            const body = typeof e.body === 'string' ? e.body : null;
            if (body == null || body.length <= bodyMax) return e;
            return { ...e, body: body.slice(0, bodyMax), truncated: true };
          })
        : payload.entries;
    return { tab_id: tab.id, hook: payload.hook, seq: payload.seq, entries };
  }
  throw new Error(`net_monitor: unknown action ${action || '(empty)'}`);
}

/** 连接建立后向 server 上报现存 bridge 资源清单：server 重启后据此重建
 *  自建窗口/标签页队列，避免把已有 bridge 窗口误判为用户窗口而拒绝服务。 */
async function pushBridgeInventory(socket: WebSocket): Promise<void> {
  await stateReady;
  const survivingWindows: number[] = [];
  let windowsChanged = false;
  for (const wid of Array.from(bridgeWindows)) {
    try {
      await chrome.windows.get(wid);
      survivingWindows.push(wid);
    } catch {
      bridgeWindows.delete(wid);
      windowsChanged = true;
    }
  }
  if (windowsChanged) void saveBridgeWindows();
  const tabMap = new Map<number, number | null>();
  await Promise.all(
    survivingWindows.map(async (wid) => {
      const winTabs = await chrome.tabs.query({ windowId: wid }).catch(() => []);
      for (const tab of winTabs) {
        if (tab.id != null) tabMap.set(tab.id, tab.windowId ?? wid);
      }
    }),
  );
  const tabs = Array.from(tabMap, ([tab_id, window_id]) => ({ tab_id, window_id }));
  send(socket, {
    id: `inventory-${Date.now()}`,
    method: '_bridge_inventory',
    params: { windows: survivingWindows, tabs },
  });
}

/** 取某个 agent 的专用窗口，不存在则惰性创建（focused:false，不抢 OS 焦点）。 */
async function ensureAgentWindow(clientId: string): Promise<number> {
  await stateReady;
  const pending = creatingAgentWindows.get(clientId);
  if (pending) return pending;
  const create = ensureAgentWindowOnce(clientId);
  creatingAgentWindows.set(clientId, create);
  try { return await create; }
  finally { creatingAgentWindows.delete(clientId); }
}

async function ensureAgentWindowOnce(clientId: string): Promise<number> {
  const existing = agentWindows.get(clientId);
  if (existing != null) {
    try {
      await chrome.windows.get(existing);
      return existing;
    } catch {
      agentWindows.delete(clientId);
    }
  }
  // 用户此刻正在用 Chrome 时（存在聚焦中的非 bridge 窗口），新建窗口即使
  // focused:false 也会被 macOS orderFront 顶到窗口栈最上层，盖住用户正在看的
  // 页面（焦点不丢但视觉被打断）。创建后把用户窗口拉回栈顶，bridge 窗口留在
  // 用户窗口后面。Chrome 整体在后台时新窗口本来就不可见，无需处理。
  let prevFocusedId: number | undefined;
  try {
    const lastFocused = await chrome.windows.getLastFocused();
    if (lastFocused.focused === true && lastFocused.id != null && !bridgeWindows.has(lastFocused.id)) {
      prevFocusedId = lastFocused.id;
    }
  } catch {
    // ignore
  }
  // macOS 上 focused:false 创建仍会把 Chrome 应用激活到最前（Chromium 老 bug，
  // crbug 122541）：先以 minimized 创建避开焦点窃取，再立刻恢复 normal 但不聚焦。
  const win = await chrome.windows.create({
    url: 'chrome://newtab',
    type: 'normal',
    focused: false,
    state: 'minimized',
  });
  if (win?.id == null) throw new Error('failed to create agent window');
  try {
    await chrome.windows.update(win.id, { state: 'normal', focused: false });
  } catch {
    // 恢复失败就留在最小化；screenshot 等需要可见窗口的操作会按需恢复
  }
  trackBridgeWindow(win.id);
  agentWindows.set(clientId, win.id);
  void saveAgentWindows();
  if (prevFocusedId != null) {
    try {
      await chrome.windows.update(prevFocusedId, { focused: true });
    } catch {
      // 用户窗口可能已关闭，忽略
    }
  }
  return win.id;
}

/** 某个窗口是否是某个 agent 的专用窗口。 */
function isAgentWindow(windowId: number | undefined): boolean {
  return windowId != null && Array.from(agentWindows.values()).includes(windowId);
}

function requestedWindowId(params: Record<string, unknown>): number | undefined {
  const value = params.window_id;
  return typeof value === 'number' && Number.isInteger(value) ? value : undefined;
}

async function resolveTab(
  tabId?: number,
  clientId = '',
  requestedWindow?: number,
): Promise<chrome.tabs.Tab> {
  if (typeof tabId === 'number') {
    const tab = await chrome.tabs.get(tabId);
    if (requestedWindow != null && tab.windowId !== requestedWindow) {
      throw new Error(`tab ${tabId} does not belong to window ${requestedWindow}`);
    }
    return tab;
  }
  if (requestedWindow != null) {
    await chrome.windows.get(requestedWindow);
    const tabs = await chrome.tabs.query({ windowId: requestedWindow });
    const active = tabs.find((t) => t.active) ?? tabs[0];
    if (active?.id != null) return active;
    return chrome.tabs.create({ windowId: requestedWindow, active: true });
  }
  // 所有连接（含 CLI）缺省都落在自己的 bridge 专用窗口：用窗口内激活页，
  // 没有就新建。bridge 不触碰用户自己的窗口（server 侧会强制拦截非 bridge 窗口）。
  const windowId = await ensureAgentWindow(clientId);
  const tabs = await chrome.tabs.query({ windowId });
  const active = tabs.find((t) => t.active) ?? tabs[0];
  if (active?.id != null) return active;
  return chrome.tabs.create({ windowId, active: true });
}

function waitForComplete(tabId: number, timeoutMs = 30_000): Promise<void> {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      cleanup();
      reject(new Error('tab load timeout'));
    }, timeoutMs);
    const onUpdated = (id: number, info: chrome.tabs.OnUpdatedInfo): void => {
      if (id === tabId && info.status === 'complete') {
        cleanup();
        resolve();
      }
    };
    function cleanup(): void {
      clearTimeout(timer);
      chrome.tabs.onUpdated.removeListener(onUpdated);
    }
    chrome.tabs.onUpdated.addListener(onUpdated);
  });
}

async function listTabs(): Promise<unknown> {
  const tabs = await chrome.tabs.query({});
  return tabs.map((t) => ({
    tab_id: t.id ?? null,
    url: t.url ?? null,
    title: t.title ?? null,
    active: t.active,
    window_id: t.windowId,
  }));
}

async function listWindows(): Promise<unknown> {
  const windows = await chrome.windows.getAll({ populate: true });
  return windows.map((win) => ({
    window_id: win.id ?? null,
    // 窗口来源：true = bridge 自建（专用窗口 / new_window），false = 用户自己打开
    bridge: win.id != null && bridgeWindows.has(win.id),
    focused: win.focused === true,
    type: win.type ?? null,
    state: win.state ?? null,
    tabs: (win.tabs ?? []).map((tab) => ({
      tab_id: tab.id ?? null,
      url: tab.url ?? null,
      title: tab.title ?? null,
      active: tab.active === true,
    })),
  }));
}

async function newWindow(params: Record<string, unknown>, clientId: string): Promise<unknown> {
  const url = typeof params.url === 'string' && params.url ? params.url : 'chrome://newtab';
  const win = await chrome.windows.create({
    url,
    type: 'normal',
    focused: params.focused === true,
  });
  if (win?.id == null) throw new Error('failed to create window');
  trackBridgeWindow(win.id);
  if (!agentWindows.has(clientId)) {
    agentWindows.set(clientId, win.id);
    void saveAgentWindows();
  }
  const tabs = await chrome.tabs.query({ windowId: win.id });
  return {
    window_id: win.id,
    focused: win.focused === true,
    tab_id: tabs.find((tab) => tab.active)?.id ?? tabs[0]?.id ?? null,
  };
}

async function closeWindow(params: Record<string, unknown>): Promise<unknown> {
  const windowId = requestedWindowId(params);
  if (windowId == null) throw new Error('close_window requires window_id');
  await chrome.windows.remove(windowId);
  return { closed: true, window_id: windowId };
}

async function navigate(params: Record<string, unknown>, clientId = ''): Promise<unknown> {
  const url = String(params.url ?? '');
  if (!url) throw new Error('navigate requires params.url');
  const tab = await resolveTab(params.tab_id as number | undefined, clientId, requestedWindowId(params));
  if (tab.id == null) throw new Error('tab has no id');
  const done = waitForComplete(tab.id);
  await chrome.tabs.update(tab.id, { url });
  await done;
  const updated = await chrome.tabs.get(tab.id);
  return { tab_id: updated.id, url: updated.url, title: updated.title };
}

async function getPageContent(params: Record<string, unknown>, clientId = ''): Promise<unknown> {
  const tab = await resolveTab(params.tab_id as number | undefined, clientId, requestedWindowId(params));
  if (tab.id == null) throw new Error('tab has no id');
  const [result] = await chrome.scripting.executeScript({
    target: { tabId: tab.id },
    func: () => ({
      title: document.title,
      url: location.href,
      text: document.body ? document.body.innerText : '',
    }),
  });
  return { ...(result?.result ?? {}), tab_id: tab.id };
}

/** 把指定页面内容转换成标准 Markdown；可选先导航到 url，可选只转换 selector 命中的容器。 */
async function getPageMarkdown(params: Record<string, unknown>, clientId = ''): Promise<unknown> {
  let tab = await resolveTab(params.tab_id as number | undefined, clientId, requestedWindowId(params));
  const url = typeof params.url === 'string' && params.url ? params.url : '';
  if (url) {
    if (tab.id == null) throw new Error('tab has no id');
    const done = waitForComplete(tab.id);
    await chrome.tabs.update(tab.id, { url });
    await done;
    tab = await chrome.tabs.get(tab.id);
  }
  if (tab.id == null) throw new Error('tab has no id');
  // 先注入 Turndown 转换器（unlisted script，已打包 turndown + gfm 插件），再调用转换
  await chrome.scripting.executeScript({
    target: { tabId: tab.id },
    files: ['page-markdown.js'],
  });
  const [result] = await chrome.scripting.executeScript({
    target: { tabId: tab.id },
    func: pageMarkdownOp,
    args: [params],
  });
  const r = (result?.result ?? {}) as {
    __bridge_error?: string;
    title?: string;
    url?: string;
    markdown?: string;
  };
  if (r.__bridge_error) throw new Error(r.__bridge_error);
  return {
    title: r.title ?? '',
    url: r.url ?? '',
    markdown: r.markdown ?? '',
    tab_id: tab.id,
  };
}

/**
 * 页面级 Markdown 转换器入口：转换核心在 unlisted script
 * (entrypoints/page-markdown.ts，基于开源 Turndown + GFM 插件)注入后定义，
 * 这里只负责在页面隔离世界里转发调用。
 */
function pageMarkdownOp(params: Record<string, unknown>): unknown {
  const fn = (globalThis as Record<string, unknown>).__bridgePageMarkdown as
    | ((p: Record<string, unknown>) => unknown)
    | undefined;
  if (typeof fn !== 'function') {
    return { __bridge_error: 'page-markdown script not injected' };
  }
  return fn(params);
}

/** 读取页面 a11y tree：注入 a11yTreeOp 到目标标签页运行，返回扁平节点列表。 */
async function getA11yTree(params: Record<string, unknown>, clientId = ''): Promise<unknown> {
  const tab = await resolveTab(params.tab_id as number | undefined, clientId, requestedWindowId(params));
  if (tab.id == null) throw new Error('tab has no id');
  const [result] = await chrome.scripting.executeScript({
    target: { tabId: tab.id },
    func: a11yTreeOp,
    args: [params],
  });
  const r = (result?.result ?? {}) as {
    __bridge_error?: string;
    count?: number;
    nodes?: unknown[];
  };
  if (r.__bridge_error) throw new Error(r.__bridge_error);
  const tabInfo = await chrome.tabs.get(tab.id);
  return {
    tab_id: tab.id,
    title: tabInfo.title ?? '',
    url: tabInfo.url ?? '',
    count: r.count ?? 0,
    nodes: r.nodes ?? [],
  };
}

/**
 * 页面内 a11y tree 生成器：注入到目标标签页运行（chrome.scripting 只序列化函数自身，
 * 所有辅助逻辑必须内联在这里）。返回扁平节点列表：每个节点含 role / name / value /
 * states / depth / tag；可交互节点（button / link / textbox / combobox / checkbox 等）
 * 额外带 target（css 选择器），可直接喂给 click / set_value / check / select_option 等指令。
 * 与元素定位行为一致：只遍历 light DOM，不穿透 iframe 与 shadow DOM。
 */
function a11yTreeOp(params: Record<string, unknown>): unknown {
  try {
    const includeHidden = params.include_hidden === true;
    let maxNodes = Number(params.max_nodes ?? 500);
    if (!Number.isFinite(maxNodes)) maxNodes = 500;
    maxNodes = Math.max(10, Math.min(5000, Math.floor(maxNodes)));

    const SKIP_TAGS = new Set([
      'script',
      'style',
      'noscript',
      'template',
      'head',
      'meta',
      'link',
      'title',
    ]);
    const ACTIONABLE = new Set([
      'button',
      'link',
      'textbox',
      'searchbox',
      'checkbox',
      'radio',
      'combobox',
      'listbox',
      'slider',
      'spinbutton',
      'tab',
      'menuitem',
      'menuitemcheckbox',
      'menuitemradio',
      'switch',
      'option',
      'summary',
      'treeitem',
      'scrollbar',
    ]);
    // 名称可以从自身文本推导的角色（其余角色用直接文本节点，避免把整棵子树文本当名称）
    const CONTENT_NAMED = new Set([
      'button',
      'link',
      'heading',
      'summary',
      'menuitem',
      'menuitemcheckbox',
      'menuitemradio',
      'tab',
      'treeitem',
      'option',
      'listitem',
      'switch',
      'checkbox',
      'radio',
      'searchbox',
      'textbox',
    ]);

    const ownText = (el: Element): string =>
      Array.from(el.childNodes)
        .filter((n) => n.nodeType === Node.TEXT_NODE)
        .map((n) => n.textContent ?? '')
        .join('')
        .trim();

    const cssEscape = (s: string): string =>
      typeof CSS !== 'undefined' && typeof CSS.escape === 'function'
        ? CSS.escape(s)
        : s.replace(/[^a-zA-Z0-9_-]/g, '\\$&');

    /** 无障碍角色：优先 Chrome 135+ 的 computedRole，低版本回退到标签/属性推断。 */
    const roleOf = (el: Element): string => {
      const computed = (el as unknown as { computedRole?: unknown }).computedRole;
      if (typeof computed === 'string' && computed && computed !== 'none' && computed !== 'generic') {
        return computed;
      }
      const tag = el.tagName.toLowerCase();
      if (el instanceof HTMLAnchorElement) return el.hasAttribute('href') ? 'link' : 'generic';
      if (tag === 'button') return 'button';
      if (tag === 'textarea') return 'textbox';
      if (tag === 'select') return el.hasAttribute('multiple') ? 'listbox' : 'combobox';
      if (tag === 'img') return el.getAttribute('alt') === '' ? 'presentation' : 'img';
      if (/^h[1-6]$/.test(tag)) return 'heading';
      if (tag === 'ul' || tag === 'ol') return 'list';
      if (tag === 'li') return 'listitem';
      if (tag === 'nav') return 'navigation';
      if (tag === 'main') return 'main';
      if (tag === 'header') return 'banner';
      if (tag === 'footer') return 'contentinfo';
      if (tag === 'aside') return 'complementary';
      if (tag === 'form') return 'form';
      if (tag === 'table') return 'table';
      if (tag === 'tr') return 'row';
      if (tag === 'td') return 'cell';
      if (tag === 'th') return 'columnheader';
      if (tag === 'dialog') return 'dialog';
      if (tag === 'summary') return 'button';
      if (tag === 'input') {
        const t = (el as HTMLInputElement).type;
        if (t === 'checkbox') return 'checkbox';
        if (t === 'radio') return 'radio';
        if (t === 'range') return 'slider';
        if (t === 'number') return 'spinbutton';
        if (t === 'button' || t === 'submit' || t === 'reset' || t === 'image') return 'button';
        if (t === 'hidden') return 'none';
        if (t === 'search') return 'searchbox';
        return 'textbox';
      }
      return 'generic';
    };

    /** 可访问名称：优先 computedName，回退 aria-label / aria-labelledby / alt / title / placeholder / 文本。 */
    const nameOf = (el: Element, role: string): string => {
      const computed = (el as unknown as { computedName?: unknown }).computedName;
      if (typeof computed === 'string' && computed.trim()) return computed.trim().slice(0, 200);
      const ariaLabel = el.getAttribute('aria-label');
      if (ariaLabel) return ariaLabel.trim().slice(0, 200);
      const labelledBy = el.getAttribute('aria-labelledby');
      if (labelledBy) {
        const parts = labelledBy
          .split(/\s+/)
          .map((id) => document.getElementById(id)?.textContent?.trim() ?? '')
          .filter(Boolean);
        if (parts.length > 0) return parts.join(' ').slice(0, 200);
      }
      const alt = el.getAttribute('alt');
      if (alt) return alt.trim().slice(0, 200);
      const title = el.getAttribute('title');
      if (title) return title.trim().slice(0, 200);
      const placeholder = el.getAttribute('placeholder');
      if (placeholder) return placeholder.trim().slice(0, 200);
      const text = CONTENT_NAMED.has(role) ? (el.textContent ?? '').trim() : ownText(el);
      return text ? text.slice(0, 200) : '';
    };

    const valueOf = (el: Element): string | null => {
      if (el instanceof HTMLInputElement || el instanceof HTMLTextAreaElement) {
        const input = el as HTMLInputElement;
        if (input.type === 'checkbox' || input.type === 'radio') return null;
        return input.value || null;
      }
      if (el instanceof HTMLSelectElement) {
        return el.selectedOptions[0]?.text.trim() || null;
      }
      const ariaValue = el.getAttribute('aria-valuetext') ?? el.getAttribute('aria-valuenow');
      return ariaValue || null;
    };

    const statesOf = (el: Element): string[] => {
      const states: string[] = [];
      const input = el as HTMLInputElement;
      if (el instanceof HTMLInputElement) {
        if (input.disabled) states.push('disabled');
        if (input.required) states.push('required');
        if (input.readOnly) states.push('readonly');
        if (input.type === 'checkbox' || input.type === 'radio') {
          states.push(input.checked ? 'checked' : 'unchecked');
        }
      } else if (el instanceof HTMLSelectElement || el instanceof HTMLTextAreaElement) {
        if ((el as HTMLSelectElement).disabled) states.push('disabled');
        if ((el as HTMLSelectElement).required) states.push('required');
        if ((el as HTMLTextAreaElement).readOnly) states.push('readonly');
      } else {
        if (el.getAttribute('disabled') != null) states.push('disabled');
        const map: Record<string, string> = {
          'aria-disabled': 'disabled',
          'aria-expanded': 'expanded',
          'aria-checked': 'checked',
          'aria-selected': 'selected',
          'aria-pressed': 'pressed',
          'aria-required': 'required',
          'aria-readonly': 'readonly',
          'aria-hidden': 'aria-hidden',
        };
        for (const [attr, state] of Object.entries(map)) {
          const v = el.getAttribute(attr);
          if (v === 'true') states.push(state);
          else if (attr === 'aria-expanded' && v === 'false') states.push('collapsed');
          else if (attr === 'aria-checked' && v === 'false') states.push('unchecked');
        }
      }
      if (!states.includes('disabled')) states.unshift('enabled');
      return states;
    };

    /** 生成可直接喂给 click / set_value 的 css 选择器：优先唯一 id，其次唯一 tag.class，最后 nth-of-type 路径。 */
    const uniqueSelector = (el: Element): string | null => {
      if (el.id) {
        const sel = `#${cssEscape(el.id)}`;
        try {
          if (document.querySelectorAll(sel).length === 1) return sel;
        } catch {
          // 非法选择器（罕见），继续尝试其他方式
        }
      }
      if (el instanceof HTMLElement && typeof el.className === 'string' && el.className.trim()) {
        const classes = el.className
          .trim()
          .split(/\s+/)
          .slice(0, 3)
          .map((c) => `.${cssEscape(c)}`);
        const sel = `${el.tagName.toLowerCase()}${classes.join('')}`;
        try {
          if (document.querySelectorAll(sel).length === 1) return sel;
        } catch {
          // ignore
        }
      }
      const parts: string[] = [];
      let node: Element | null = el;
      while (node && node.parentElement && node !== document.body) {
        const parent: HTMLElement = node.parentElement;
        const tag = node.tagName.toLowerCase();
        let nth = 1;
        for (const sib of parent.children) {
          if (sib === node) break;
          if (sib.tagName === node.tagName) nth += 1;
        }
        parts.unshift(`${tag}:nth-of-type(${nth})`);
        node = parent;
      }
      return parts.length > 0 ? parts.join(' > ') : null;
    };

    const isHidden = (el: Element): boolean => {
      if ((el as HTMLElement).hidden) return true;
      if (el.getAttribute('aria-hidden') === 'true') return true;
      const style = getComputedStyle(el);
      if (style.display === 'none' || style.visibility === 'hidden') return true;
      return false;
    };

    const nodes: Array<Record<string, unknown>> = [];

    const walk = (root: Element, depth: number, ancestorHidden: boolean): void => {
      for (const child of Array.from(root.children)) {
        if (nodes.length >= maxNodes) return;
        const el = child as Element;
        const tag = el.tagName.toLowerCase();
        if (SKIP_TAGS.has(tag)) continue;

        const hidden = ancestorHidden || isHidden(el);
        // 隐藏子树的节点全都不可见，直接整棵跳过
        if (hidden && !includeHidden) continue;

        const role = roleOf(el);
        if (role !== 'generic' && role !== 'none' && role !== 'presentation' && role !== 'text') {
          // 收起状态的 <select> 的 option 不渲染（无盒），跳过避免噪音
          if (role === 'option' && !includeHidden && el.getClientRects().length === 0) {
            walk(el, depth + 1, hidden);
            continue;
          }
          const node: Record<string, unknown> = {
            role,
            name: nameOf(el, role),
            value: valueOf(el),
            states: statesOf(el),
            depth,
            tag,
          };
          if (role === 'heading') {
            const lv = Number(el.getAttribute('aria-level'));
            node.level = Number.isInteger(lv) && lv > 0 ? lv : parseInt(tag.slice(1), 10) || 1;
          }
          if (ACTIONABLE.has(role)) {
            node.target = { by: 'css', value: uniqueSelector(el), index: 0 };
          }
          nodes.push(node);
        }
        walk(el, depth + 1, hidden);
      }
    };

    if (!document.body) return { count: 0, nodes: [] };
    walk(document.body, 0, false);
    return { count: nodes.length, nodes };
  } catch (err) {
    return { __bridge_error: err instanceof Error ? err.message : String(err) };
  }
}

/**
 * 截取页面可见区域截图。
 * chrome.tabs.captureVisibleTab 只能捕获窗口激活标签页的可见区域，因此目标标签页
 * 若不是所在窗口的激活页会先激活（不抢 OS 焦点）；窗口被其他应用完全遮挡时，
 * 截到的可能是遮挡内容，需要 foreground: true 先把窗口拉到前台再截。
 * 返回完整 data URL（data:image/png;base64,... / data:image/jpeg;base64,...）。
 */
async function screenshot(params: Record<string, unknown>, clientId = ''): Promise<unknown> {
  const now = Date.now();
  const waitMs = Math.max(0, nextScreenshotAt - now);
  nextScreenshotAt = Math.max(now, nextScreenshotAt) + 500;
  if (waitMs > 0) await new Promise((resolve) => setTimeout(resolve, waitMs));
  const tab = await resolveTab(params.tab_id as number | undefined, clientId, requestedWindowId(params));
  if (tab.id == null) throw new Error('tab has no id');
  const format = params.format === 'jpeg' ? 'jpeg' : 'png';
  let quality: number | undefined;
  if (format === 'jpeg') {
    const q = Number(params.quality ?? 90);
    quality = Number.isFinite(q) ? Math.max(0, Math.min(100, Math.round(q))) : 90;
  }
  // captureVisibleTab 只截窗口的激活标签页：目标 tab 若不是激活页先激活
  if (tab.active !== true) {
    await chrome.tabs.update(tab.id, { active: true });
  }
  // 窗口最小化时 captureVisibleTab 拿不到内容：先恢复成普通窗口（不聚焦）
  if (tab.windowId != null) {
    try {
      const win = await chrome.windows.get(tab.windowId);
      if (win.state === 'minimized') {
        await chrome.windows.update(tab.windowId, {
          state: 'normal',
          focused: params.foreground === true,
        });
      }
    } catch {
      // 窗口可能已关闭，忽略
    }
  }
  // 可选：把窗口拉到前台，避免被其他窗口遮挡时截到别的内容
  if (params.foreground === true && tab.windowId != null) {
    try {
      await chrome.windows.update(tab.windowId, { focused: true });
    } catch {
      // 窗口可能已关闭，忽略
    }
    await new Promise((r) => setTimeout(r, 300));
  }
  // 读取视口尺寸（chrome:// 等受限页面无法注入脚本时返回 null，不影响截图）
  let width: number | null = null;
  let height: number | null = null;
  try {
    const [res] = await chrome.scripting.executeScript({
      target: { tabId: tab.id },
      func: () => ({ width: window.innerWidth, height: window.innerHeight }),
    });
    const r = (res?.result ?? {}) as { width?: unknown; height?: unknown };
    if (typeof r.width === 'number') width = r.width;
    if (typeof r.height === 'number') height = r.height;
  } catch {
    // ignore
  }
  const dataUrl = await chrome.tabs.captureVisibleTab(tab.windowId, {
    format,
    ...(quality != null ? { quality } : {}),
  });
  const mime = format === 'jpeg' ? 'image/jpeg' : 'image/png';
  const base64 = typeof dataUrl === 'string' ? (dataUrl.split(',')[1] ?? '') : '';
  const updated = await chrome.tabs.get(tab.id);
  return {
    tab_id: tab.id,
    url: updated.url ?? null,
    title: updated.title ?? null,
    mime,
    format,
    width,
    height,
    size: base64.length,
    data: dataUrl,
  };
}

/** 关闭标签页（默认当前激活标签页）。 */
async function closeTab(params: Record<string, unknown>, clientId = ''): Promise<unknown> {
  const tab = await resolveTab(params.tab_id as number | undefined, clientId, requestedWindowId(params));
  if (tab.id == null) throw new Error('tab has no id');
  await chrome.tabs.remove(tab.id);
  return { closed: true, tab_id: tab.id };
}

/** 关闭 bridge 自动打开的标签页；params.owner 指定时只关该创建者的（多 agent 隔离）。 */
async function closeAutoTabs(params: Record<string, unknown>): Promise<unknown> {
  const owner = typeof params?.owner === 'string' && params.owner ? params.owner : null;
  const prepared = new Set((params._tabs as Array<{ tab_id: number }> | undefined)?.map((t) => t.tab_id));
  const entries = Array.from(autoTabs.entries()).filter(([id, o]) =>
    (owner === null || o === owner) && (params._tabs == null || prepared.has(id)));
  const ids = entries.map(([id]) => id);
  const existing = (
    await Promise.all(ids.map((id) => chrome.tabs.get(id).catch(() => null)))
  ).filter((t): t is chrome.tabs.Tab => t !== null);
  const closed = existing.map((t) => t.id ?? 0).filter((id) => id > 0);
  if (closed.length > 0) {
    await chrome.tabs.remove(closed);
  }
  entries.forEach(([id]) => {
    autoTabs.delete(id);
  });
  void saveAutoTabs();
  return { closed };
}

/** 关闭某个 agent 的专用窗口（连同窗口内所有标签页），释放资源；窗口不存在时返回 closed: false。 */
async function closeAgentWindow(
  params: Record<string, unknown>,
  clientId = '',
): Promise<unknown> {
  const owner = typeof params?.owner === 'string' && params.owner ? params.owner : clientId;
  const windowId = params._resolved === true ? requestedWindowId(params) : agentWindows.get(owner);
  if (windowId == null) {
    return { closed: false, window_id: null };
  }
  try {
    await chrome.windows.get(windowId);
  } catch {
    // 窗口已被手动关闭：清记录即可
    agentWindows.delete(owner);
    void saveAgentWindows();
    return { closed: false, window_id: null };
  }
  // 窗口内所有标签页会一并关闭；autoTabs 记录由 tabs.onRemoved 监听器逐个清理
  await chrome.windows.remove(windowId);
  agentWindows.delete(owner);
  void saveAgentWindows();
  return { closed: true, window_id: windowId };
}

/** 新建标签页（可指定 URL）。始终开在 bridge 窗口：指定窗口或调用方专用窗口。 */
async function newTab(params: Record<string, unknown>, clientId: string): Promise<unknown> {
  const url = typeof params.url === 'string' && params.url ? params.url : undefined;
  const targetWindow = requestedWindowId(params);
  // macOS 上 active:true 的新标签页会把所在窗口顶到最前并拿走 key focus
  // （Chrome 是活跃应用时实测如此）。先记录用户正在聚焦的窗口，开完页立刻
  // 拉回栈顶，bridge 窗口留在用户窗口后面。用户正在看 bridge 窗口时不回拉。
  let prevFocusedId: number | undefined;
  try {
    const lastFocused = await chrome.windows.getLastFocused();
    if (lastFocused.focused === true && lastFocused.id != null && !bridgeWindows.has(lastFocused.id)) {
      prevFocusedId = lastFocused.id;
    }
  } catch {
    // ignore
  }
  const tab = await chrome.tabs.create({
    windowId: targetWindow ?? (await ensureAgentWindow(clientId)),
    url,
    active: true,
  });
  if (prevFocusedId != null) {
    try {
      await chrome.windows.update(prevFocusedId, { focused: true });
    } catch {
      // 用户窗口可能已关闭，忽略
    }
  }
  if (tab.id != null) {
    autoTabs.set(tab.id, clientId);
    void saveAutoTabs();
  }
  return {
    tab_id: tab.id,
    window_id: tab.windowId ?? null,
    url: tab.url ?? null,
    title: tab.title ?? null,
    active: tab.active,
  };
}

/** 切换到指定标签页并聚焦所在窗口（默认当前激活标签页）。 */
async function activateTab(params: Record<string, unknown>, clientId = ''): Promise<unknown> {
  const tab = await resolveTab(params.tab_id as number | undefined, clientId, requestedWindowId(params));
  if (tab.id == null) throw new Error('tab has no id');
  await chrome.tabs.update(tab.id, { active: true });
  // 专用窗口内的激活不抢 OS 焦点；用户手动指定的普通窗口保持原行为
  if (tab.windowId != null && !isAgentWindow(tab.windowId)) {
    await chrome.windows.update(tab.windowId, { focused: true });
  }
  const updated = await chrome.tabs.get(tab.id);
  return {
    tab_id: updated.id,
    url: updated.url ?? null,
    title: updated.title ?? null,
    active: updated.active,
  };
}

/**
 * 页面内执行器：注入到目标标签页运行。
 * 注意：chrome.scripting 只序列化本函数自身，所有辅助逻辑必须内联在这里。
 */
async function pageOp(op: string, params: Record<string, unknown>): Promise<unknown> {
  {
    const sleep = (ms: number): Promise<void> => new Promise((r) => setTimeout(r, ms));
    const isVisible = (el: Element): boolean =>
      el instanceof HTMLElement &&
      (el.offsetWidth > 0 || el.offsetHeight > 0 || el.getClientRects().length > 0);
    const depth = (el: Element): number => {
      let d = 0;
      let p = el.parentElement;
      while (p) {
        d += 1;
        p = p.parentElement;
      }
      return d;
    };
    const ownText = (el: Element): string =>
      Array.from(el.childNodes)
        .filter((n) => n.nodeType === Node.TEXT_NODE)
        .map((n) => n.textContent ?? '')
        .join('')
        .trim();
    const matchElement = (spec: { by?: string; value?: unknown; index?: unknown }): Element | null => {
      const by = typeof spec?.by === 'string' ? spec.by : 'css';
      const value = String(spec?.value ?? '');
      const index = typeof spec?.index === 'number' ? spec.index : 0;
      let els: Element[] = [];
      if (by === 'css') {
        els = Array.from(document.querySelectorAll(value));
      } else if (by === 'xpath') {
        const snap = document.evaluate(
          value,
          document,
          null,
          XPathResult.ORDERED_NODE_SNAPSHOT_TYPE,
          null,
        );
        for (let i = 0; i < snap.snapshotLength; i += 1) {
          const n = snap.snapshotItem(i);
          if (n instanceof Element) els.push(n);
        }
      } else if (by === 'text') {
        const all = Array.from(document.querySelectorAll('body *')) as Element[];
        const exact = all.filter((el) => isVisible(el) && ownText(el) === value);
        // 没有精确匹配时退化为包含匹配，最深的元素优先（避免点到父容器）
        const pool =
          exact.length > 0
            ? exact
            : all.filter((el) => isVisible(el) && ownText(el).includes(value));
        els = pool.sort((a, b) => depth(b) - depth(a));
      }
      return els[index] ?? null;
    };
    const waitForElement = async (spec: unknown, timeoutMs: number): Promise<Element> => {
      const deadline = Date.now() + timeoutMs;
      while (Date.now() < deadline) {
        const el = matchElement(spec as { by?: string; value?: unknown; index?: unknown });
        if (el) return el;
        await sleep(100);
      }
      throw new Error(`element not found: ${JSON.stringify(spec ?? {})}`);
    };
    const describe = (el: Element): Record<string, unknown> => {
      const htmlEl = el as HTMLElement;
      const inputEl = el as HTMLInputElement;
      return {
        tag: el.tagName.toLowerCase(),
        id: el.id || null,
        class: typeof htmlEl.className === 'string' ? htmlEl.className : null,
        type: el instanceof HTMLInputElement ? inputEl.type : null,
        name: typeof inputEl.name === 'string' ? inputEl.name : null,
        text: (el.textContent ?? '').trim().slice(0, 200),
        href: el instanceof HTMLAnchorElement ? el.href : null,
        visible: Boolean(htmlEl.offsetWidth || htmlEl.offsetHeight),
      };
    };
  const clickElement = (
    el: Element,
    newTab = false,
  ): { info: Record<string, unknown>; open_url?: string } => {
    const info = describe(el);
    el.dispatchEvent(new MouseEvent('mousedown', { bubbles: true, cancelable: true }));
    el.dispatchEvent(new MouseEvent('mouseup', { bubbles: true, cancelable: true }));
    if (el instanceof HTMLAnchorElement) {
      if (newTab) {
        // new_tab：不派发 click，href 交给 background 用 tabs.create 打开，
        // 这样新标签页 id 精确可知，可直接记入 autoTabs 并返回给调用方
        return { info, open_url: el.href };
      }
      // 默认：覆盖 target=_blank 在当前标签页打开，防止流程开新 tab 堆积
      if (el.target === '_blank') {
        el.target = '_self';
        el.click();
        el.target = '_blank';
      } else {
        el.click();
      }
    } else {
      el.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true }));
      if (el instanceof HTMLElement) el.click();
    }
    return { info };
  };
    const setNativeValue = (el: HTMLInputElement | HTMLTextAreaElement, value: string): void => {
      const proto =
        el instanceof HTMLTextAreaElement
          ? HTMLTextAreaElement.prototype
          : HTMLInputElement.prototype;
      const descriptor = Object.getOwnPropertyDescriptor(proto, 'value');
      if (descriptor?.set) descriptor.set.call(el, value);
      else el.value = value;
    };
    const keyToCode = (key: string): string | undefined => {
      const map: Record<string, string> = {
        Enter: 'Enter',
        Escape: 'Escape',
        Tab: 'Tab',
        Backspace: 'Backspace',
        Delete: 'Delete',
        ArrowUp: 'ArrowUp',
        ArrowDown: 'ArrowDown',
        ArrowLeft: 'ArrowLeft',
        ArrowRight: 'ArrowRight',
        Home: 'Home',
        End: 'End',
        PageUp: 'PageUp',
        PageDown: 'PageDown',
        ' ': 'Space',
        Shift: 'ShiftLeft',
        Control: 'ControlLeft',
        Alt: 'AltLeft',
        Meta: 'MetaLeft',
      };
      if (map[key]) return map[key];
      if (/^[a-zA-Z]$/.test(key)) return `Key${key.toUpperCase()}`;
      if (/^[0-9]$/.test(key)) return `Digit${key}`;
      if (/^F\d{1,2}$/.test(key)) return key;
      return undefined;
    };
    const keyCodeOf = (key: string): number | undefined => {
      const map: Record<string, number> = {
        Enter: 13,
        Escape: 27,
        Tab: 9,
        Backspace: 8,
        Delete: 46,
        ArrowUp: 38,
        ArrowDown: 40,
        ArrowLeft: 37,
        ArrowRight: 39,
        Home: 36,
        End: 35,
        PageUp: 33,
        PageDown: 34,
        ' ': 32,
        Shift: 16,
        Control: 17,
        Alt: 18,
        Meta: 91,
      };
      if (map[key] !== undefined) return map[key];
      if (/^[a-zA-Z]$/.test(key)) return key.toUpperCase().charCodeAt(0);
      if (/^[0-9]$/.test(key)) return key.charCodeAt(0);
      if (/^F\d{1,2}$/.test(key)) return 111 + parseInt(key.slice(1), 10);
      return undefined;
    };
    const dispatchKey = (el: Element, key: string, modifiers: string[]): void => {
      const init: KeyboardEventInit & { keyCode?: number; which?: number } = {
        key,
        bubbles: true,
        cancelable: true,
        altKey: modifiers.includes('alt'),
        ctrlKey: modifiers.includes('ctrl') || modifiers.includes('control'),
        metaKey: modifiers.includes('meta'),
        shiftKey: modifiers.includes('shift'),
      };
      const code = keyToCode(key);
      if (code) init.code = code;
      const keyCode = keyCodeOf(key);
      if (keyCode !== undefined) {
        init.keyCode = keyCode;
        init.which = keyCode;
      }
      el.dispatchEvent(new KeyboardEvent('keydown', init));
      // keypress 已废弃，但部分老站点仍监听，仅对单字符和 Enter 派发
      if (key.length === 1 || key === 'Enter') {
        el.dispatchEvent(new KeyboardEvent('keypress', init));
      }
      el.dispatchEvent(new KeyboardEvent('keyup', init));
    };

    try {
      const timeoutMs = typeof params.timeout === 'number' ? params.timeout : 5000;

      if (op === 'click_at') {
        const x = Number(params.x);
        const y = Number(params.y);
        if (!Number.isFinite(x) || !Number.isFinite(y)) {
          throw new Error('click_at requires numeric params.x / params.y');
        }
        const el = document.elementFromPoint(x, y);
        if (!el) throw new Error(`no element at (${x}, ${y})`);
        const { info, open_url } = clickElement(el, params.new_tab === true);
        return open_url ? { clicked: info, x, y, open_url } : { clicked: info, x, y };
      }

      if (op === 'scroll') {
        const dx = Number(params.dx ?? 0);
        const dy = Number(params.dy ?? 0);
        const behavior: ScrollBehavior = params.smooth ? 'smooth' : 'auto';
        if (params.target) {
          const el = await waitForElement(params.target, timeoutMs);
          el.scrollBy({ left: dx, top: dy, behavior });
          return { scrolled: { dx, dy }, element: describe(el) };
        }
        window.scrollBy({ left: dx, top: dy, behavior });
        return { scrolled: { dx, dy } };
      }

      if (op === 'press_key') {
        const key = String(params.key ?? '');
        if (!key) throw new Error('press_key requires params.key');
        const modifiers = Array.isArray(params.modifiers)
          ? params.modifiers.filter((m): m is string => typeof m === 'string')
          : [];
        let el: Element | null = null;
        if (params.target) el = await waitForElement(params.target, timeoutMs);
        const target =
          el ?? (document.activeElement instanceof Element ? document.activeElement : document.body);
        if (el && target instanceof HTMLElement) target.focus();
        dispatchKey(target, key, modifiers);
        return { key, modifiers, element: describe(target) };
      }

      if (op === 'scrape') {
        const itemSel = String(params.item ?? '');
        if (!itemSel) throw new Error('scrape requires params.item');
        type FieldSpec = { key: string; selector: string; attr: string | null };
        const parseSpec = (raw: string): { selector: string; attr: string | null } => {
          const at = raw.indexOf('@');
          if (at > 0) {
            return { selector: raw.slice(0, at), attr: raw.slice(at + 1) || null };
          }
          return { selector: raw, attr: null };
        };
        let fields: FieldSpec[] = [];
        const rawFields = params.fields;
        if (rawFields && typeof rawFields === 'object' && !Array.isArray(rawFields)) {
          // 任意字段映射：{ "name": ".name", "img": "img@src" }
          for (const [key, spec] of Object.entries(rawFields as Record<string, unknown>)) {
            const s = String(spec ?? '');
            if (!key || !s) continue;
            fields.push({ key, ...parseSpec(s) });
          }
        } else {
          // 兼容旧的三字段写法：title/link/desc
          const legacy: Array<[string, string | null, string | null]> = [
            [
              'title',
              typeof params.title === 'string' && params.title ? String(params.title) : null,
              null,
            ],
            [
              'url',
              typeof params.link === 'string' && params.link ? String(params.link) : null,
              'href',
            ],
            [
              'description',
              typeof params.desc === 'string' && params.desc ? String(params.desc) : null,
              null,
            ],
          ];
          for (const [key, selector, attr] of legacy) {
            if (selector) fields.push({ key, selector, attr });
          }
        }
        if (fields.length === 0) {
          throw new Error('scrape requires params.fields 或 title/link/desc 至少一个字段');
        }
        const deadline = Date.now() + timeoutMs;
        let items: Element[] = [];
        while (Date.now() < deadline) {
          items = Array.from(document.querySelectorAll(itemSel));
          if (items.length > 0) break;
          await sleep(100);
        }
        const out = items.map((node) => {
          const row: Record<string, unknown> = {};
          for (const f of fields) {
            const el = node.querySelector(f.selector);
            if (!el) {
              row[f.key] = null;
              continue;
            }
            if (f.attr) {
              row[f.key] =
                el instanceof HTMLAnchorElement && f.attr === 'href'
                  ? el.href
                  : el.getAttribute(f.attr);
            } else {
              row[f.key] = (el.textContent ?? '').trim();
            }
          }
          return row;
        });
        return { count: out.length, items: out };
      }

      if (params.target == null) throw new Error(`${op} requires params.target`);
      const el = await waitForElement(params.target, timeoutMs);

      switch (op) {
        case 'click': {
          const { info, open_url } = clickElement(el, params.new_tab === true);
          return open_url ? { clicked: info, open_url } : { clicked: info };
        }
        case 'set_value': {
          const value = String(params.value ?? '');
          if (el instanceof HTMLInputElement || el instanceof HTMLTextAreaElement) {
            setNativeValue(el, value);
          } else if (el instanceof HTMLElement && el.isContentEditable) {
            el.textContent = value;
          } else {
            throw new Error(`element is not input/textarea/contenteditable: ${describe(el).tag}`);
          }
          el.dispatchEvent(new Event('input', { bubbles: true }));
          el.dispatchEvent(new Event('change', { bubbles: true }));
          const current =
            el instanceof HTMLInputElement || el instanceof HTMLTextAreaElement
              ? el.value
              : el.textContent ?? '';
          return { element: describe(el), value: current };
        }
        case 'upload_file': {
          if (!(el instanceof HTMLInputElement) || el.type !== 'file') {
            throw new Error(`upload_file requires an <input type=file>: ${describe(el).tag}`);
          }
          const rawFiles = Array.isArray(params.files) ? params.files : [];
          if (rawFiles.length === 0) throw new Error('upload_file requires params.files (non-empty array)');
          const MAX_TOTAL = 30 * 1024 * 1024;
          const decodeBase64 = (b64: string): Uint8Array => {
            const bin = atob(b64);
            const bytes = new Uint8Array(bin.length);
            for (let i = 0; i < bin.length; i += 1) bytes[i] = bin.charCodeAt(i);
            return bytes;
          };
          const dt = new DataTransfer();
          let total = 0;
          for (const raw of rawFiles) {
            const f = raw as { name?: unknown; mime?: unknown; data_base64?: unknown };
            if (typeof f?.name !== 'string' || typeof f?.data_base64 !== 'string') {
              throw new Error('each params.files item requires name and data_base64');
            }
            const bytes = decodeBase64(f.data_base64);
            total += bytes.length;
            if (total > MAX_TOTAL) {
              throw new Error('upload_file files exceed the 30 MB total limit');
            }
            const mime = typeof f.mime === 'string' && f.mime ? f.mime : 'application/octet-stream';
            dt.items.add(new File([bytes], f.name, { type: mime }));
          }
          // DataTransfer 构造 FileList 后赋给 input.files，再派发 change 触发表单校验/上传流程
          el.files = dt.files;
          el.dispatchEvent(new Event('input', { bubbles: true }));
          el.dispatchEvent(new Event('change', { bubbles: true }));
          return {
            element: describe(el),
            files: Array.from(el.files).map((f) => ({ name: f.name, size: f.size, mime: f.type })),
          };
        }
        case 'check': {
          if (!(el instanceof HTMLInputElement) || (el.type !== 'checkbox' && el.type !== 'radio')) {
            throw new Error('check requires a checkbox or radio input');
          }
          const checked = params.checked !== false;
          // 模拟浏览器行为：选中 radio 时取消同组其他项
          if (el.type === 'radio' && checked && typeof el.name === 'string' && el.name) {
            document
              .querySelectorAll(`input[type=radio][name="${CSS.escape(el.name)}"]`)
              .forEach((r) => {
                (r as HTMLInputElement).checked = false;
              });
          }
          el.checked = checked;
          el.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true }));
          el.dispatchEvent(new Event('change', { bubbles: true }));
          return { element: describe(el), checked: el.checked };
        }
        case 'select_option': {
          if (!(el instanceof HTMLSelectElement)) {
            throw new Error('select_option requires a <select> element');
          }
          let opt: HTMLOptionElement | null = null;
          if (typeof params.index === 'number') {
            opt = el.options[params.index] ?? null;
          } else if (params.value !== undefined) {
            opt = Array.from(el.options).find((o) => o.value === String(params.value)) ?? null;
          } else if (params.text !== undefined) {
            opt = Array.from(el.options).find((o) => o.text.trim() === String(params.text)) ?? null;
          }
          if (!opt) throw new Error('option not found in <select>');
          el.value = opt.value;
          el.dispatchEvent(new Event('change', { bubbles: true }));
          return { element: describe(el), value: el.value, text: opt.text.trim() };
        }
        case 'clear': {
          if (el instanceof HTMLInputElement || el instanceof HTMLTextAreaElement) {
            setNativeValue(el, '');
          } else if (el instanceof HTMLElement && el.isContentEditable) {
            el.textContent = '';
          } else {
            throw new Error(`element is not input/textarea/contenteditable: ${describe(el).tag}`);
          }
          el.dispatchEvent(new Event('input', { bubbles: true }));
          el.dispatchEvent(new Event('change', { bubbles: true }));
          return { element: describe(el) };
        }
        case 'get_value': {
          if (el instanceof HTMLInputElement) {
            return { element: describe(el), value: el.value, checked: el.checked };
          }
          if (el instanceof HTMLTextAreaElement) {
            return { element: describe(el), value: el.value };
          }
          if (el instanceof HTMLSelectElement) {
            return {
              element: describe(el),
              value: el.value,
              text: el.options[el.selectedIndex]?.text.trim() ?? null,
            };
          }
          return { element: describe(el), value: el.textContent ?? '' };
        }
        default:
          throw new Error(`unknown method: ${op}`);
      }
    } catch (err) {
      // 把页面内错误转成干净的字符串，避免被 executeScript 的包装错误吞掉细节
      return { __bridge_error: err instanceof Error ? err.message : String(err) };
    }
  }
}

chrome.runtime.onMessage.addListener(
  (msg: unknown, _sender: chrome.runtime.MessageSender, sendResponse: (resp: unknown) => void) => {
    const m = msg as { type?: string } | undefined;
    if (m?.type === 'get_status') {
      sendResponse({ status, url: SERVER_URL });
    } else if (m?.type === 'reconnect') {
      connect();
      sendResponse({ status });
    } else if (m?.type === 'wake') {
      // offscreen 唤醒源：worker 可能刚被拉起，直接尝试重连
      connect();
    } else if (m?.type === 'tab_count') {
      chrome.tabs
        .query({})
        .then((tabs) => sendResponse({ count: tabs.length }))
        .catch(() => sendResponse({ count: null }));
      return true; // 异步响应
    } else if (m?.type === 'window_tasks') {
      const windowId = (msg as { window_id?: unknown }).window_id;
      if (typeof windowId !== 'number' || !Number.isInteger(windowId) || windowId < 0) {
        sendResponse({ ok: false, status, url: SERVER_URL, error: 'window_id 无效' });
        return;
      }
      requestWindowTasks(windowId)
        .then((snapshot) => sendResponse({ ok: true, status, url: SERVER_URL, snapshot }))
        .catch((err: unknown) => sendResponse({
          ok: false,
          status,
          url: SERVER_URL,
          error: err instanceof Error ? err.message : String(err),
        }));
      return true;
    }
  },
);

export default defineBackground(() => {
  // 系统从睡眠唤醒：worker 可能已被终止且 onclose 没机会执行（offscreen 唤醒源
  // 不会被创建），socket 也可能是半开的。idle 事件是唯一能精准命中这个场景的
  // 唤醒入口，监听器必须在 worker 启动时同步注册才有资格把它叫醒。
  chrome.idle.onStateChanged.addListener((state) => {
    if (state === 'active') connect();
  });
  stateReady = restoreState();
  void stateReady.then(() => {
    connect();
    void ensureOffscreen();
  }).catch((error) => console.error('bridge state initialization failed', error));
});
