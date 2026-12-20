//! A single-owner scheduler: admission, deadlines and completion are all
//! handled in this actor, never in detached semaphore waiters.
use crate::{Role, WireMessage};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::{sync::mpsc, time::Instant};
use tokio_tungstenite::tungstenite::Message;

const MAX_RUNNING: usize = 3;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
const LEASE_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// 孤儿执行（server 重启后从扩展同步采纳）的最大租期：超过客户端超时上限
/// （600s）加余量仍等不到完成证明，就按丢失处理，释放额度与窗口锁。
/// 扩展侧对执行条目有等长寿命上限，两侧语义一致。
const ORPHAN_LEASE: Duration = Duration::from_secs(660);
/// bridge 自建 tab 的容量上限；打满时新开 tab/窗口前逐出最旧的 5 个
const MAX_TRACKED_TABS: usize = 10;
const TAB_EVICT_COUNT: usize = 5;
/// bridge 自建窗口的容量上限；打满时新建窗口前逐出最旧的 3 个
const MAX_TRACKED_WINDOWS: usize = 5;
const WINDOW_EVICT_COUNT: usize = 3;
/// 逐出指令等待扩展确认的超时时间；超时后释放 pending 标记但保留 tracked 记录，
/// 下次创建/对账时可重试逐出，避免静默脱管。
const EVICT_TIMEOUT: Duration = Duration::from_secs(15);
/// 空闲回收：超过该时长未被任何指令命中的自建标签页由 tick 周期逐出。
/// 容量逐出只在新建资源时触发，任务结束后残留的尾部标签页没有触发源、
/// 会无限滞留；空闲扫描补上这个缺口。窗口内最后一个标签页被逐出后
/// Chrome 连带关窗，经 _window_removed 级联回收窗口记录。
const TAB_IDLE_TIMEOUT: Duration = Duration::from_secs(600);
/// 空闲扫描的最小间隔：tick 每 20ms 一次，扫描按此节流，同时限制
/// 逐出失败后的重试频率（避免逐 tick 重试刷日志）。
const IDLE_SWEEP_INTERVAL: Duration = Duration::from_secs(30);

pub(super) enum HubMsg {
    Register {
        conn_id: u64,
        role: Role,
        name: String,
        client_id: Option<String>,
        tx: mpsc::UnboundedSender<Message>,
    },
    Unregister {
        conn_id: u64,
    },
    Forward {
        conn_id: u64,
        msg: WireMessage,
    },
}

struct Conn {
    role: Role,
    client_id: String,
    tx: mpsc::UnboundedSender<Message>,
}
struct Request {
    conn: u64,
    original: String,
    wire: String,
    msg: WireMessage,
    deadline: Instant,
    replied: bool,
    bootstrap: bool,
    /// server 重启后从扩展同步采纳的孤儿执行：没有客户端等结果，到期
    /// fail-open 释放，不再无限等待完成证明。
    orphan: bool,
}
impl Request {
    fn task_key(&self) -> String {
        if self.bootstrap {
            return format!("bootstrap:{}", self.wire);
        }
        self.public_task_key()
    }
    fn public_task_key(&self) -> String {
        self.msg
            .params
            .as_ref()
            .and_then(|p| p["task_id"].as_str())
            .map(|id| format!("{}:{id}", self.conn))
            .unwrap_or_else(|| format!("request:{}", self.wire))
    }
}
struct Task {
    conn: u64,
    public_id: Option<String>,
    agent_id: Option<String>,
    windows: Vec<i64>,
    tab: Option<i64>,
    started: bool,
    closing: bool,
    inflight: Option<String>,
    queue: VecDeque<Request>,
    touched: Instant,
}

struct Hub {
    conns: HashMap<u64, Conn>,
    extension: Option<u64>,
    extension_instance: Option<String>,
    sync_id: Option<String>,
    completed_during_sync: HashSet<String>,
    resolutions: HashMap<String, Request>,
    inventory: HashMap<String, Request>,
    executing: HashMap<String, (String, Request)>,
    tasks: HashMap<String, Task>,
    order: VecDeque<String>,
    finished: VecDeque<String>,
    /// bridge 自建的标签页：tab_id -> (所属窗口, 最近一次被使用时刻)。
    /// 来源包括 new_tab / new_window 首个 tab / agent 默认窗口 / click --new-tab。
    tracked_tabs: HashMap<i64, (Option<i64>, Instant)>,
    /// bridge 自建的窗口：window_id -> 最近一次被使用时刻。同时是
    /// "bridge 只能操作自建窗口"强制拦截的判定依据。
    tracked_windows: HashMap<i64, Instant>,
    /// 在途逐出关闭请求：wire_id -> (tab_id, 发射时刻)。收到扩展确认或缺失错误后才移出 tracked_tabs。
    pending_evict_tabs: HashMap<String, (i64, Instant)>,
    /// 在途逐出关闭窗口请求：wire_id -> (window_id, 发射时刻)。收到扩展确认或缺失错误后才移出 tracked_windows。
    pending_evict_windows: HashMap<String, (i64, Instant)>,
    /// 上次空闲回收扫描时刻（tick 每 20ms 一次，扫描按 IDLE_SWEEP_INTERVAL 节流）。
    idle_sweep_last: Instant,
    sequence: u64,
    epoch: u128,
    /// 进程启动时刻，用于给日志打相对时间戳（风暴持续时间一目了然）。
    boot: Instant,
}
impl Hub {
    fn new() -> Self {
        Self {
            boot: Instant::now(),
            conns: HashMap::new(),
            extension: None,
            extension_instance: None,
            sync_id: None,
            completed_during_sync: HashSet::new(),
            resolutions: HashMap::new(),
            inventory: HashMap::new(),
            executing: HashMap::new(),
            tasks: HashMap::new(),
            order: VecDeque::new(),
            finished: VecDeque::new(),
            tracked_tabs: HashMap::new(),
            tracked_windows: HashMap::new(),
            pending_evict_tabs: HashMap::new(),
            pending_evict_windows: HashMap::new(),
            // 回退一个周期：启动后首轮扫描立即可用（checked_sub 防止进程早起导致时钟下溢）
            idle_sweep_last: Instant::now()
                .checked_sub(IDLE_SWEEP_INTERVAL)
                .unwrap_or_else(Instant::now),
            sequence: 0,
            epoch: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
        }
    }
    fn id(&mut self, kind: &str) -> String {
        self.sequence += 1;
        format!("{kind}-{}-{}", self.epoch, self.sequence)
    }
    fn send(&self, conn: u64, msg: WireMessage) {
        if let Some(c) = self.conns.get(&conn) {
            let _ = c.tx.send(msg.to_text());
        }
    }
    fn reply(&self, request: &mut Request, result: Result<Value, String>) {
        if request.replied {
            return;
        }
        request.replied = true;
        self.send(
            request.conn,
            match result {
                Ok(value) => WireMessage::ok(&request.original, value),
                Err(error) => WireMessage::err(&request.original, error),
            },
        );
    }
    fn remove_task(&mut self, key: &str) {
        if let Some(task) = self.tasks.remove(key) {
            if task.public_id.is_some() {
                self.finished.push_back(key.into());
                if self.finished.len() > 4096 {
                    self.finished.pop_front();
                }
            }
        }
        self.order.retain(|id| id != key);
    }
    fn close_task(&mut self, key: &str, reason: &str) {
        if let Some(task) = self.tasks.get_mut(key) {
            task.closing = true;
            let requests = std::mem::take(&mut task.queue);
            let idle = task.inflight.is_none();
            for mut request in requests {
                self.reply(&mut request, Err(reason.into()));
            }
            if idle {
                self.remove_task(key);
            }
        }
    }
    fn event(&mut self, event: HubMsg) {
        match event {
            HubMsg::Register {
                conn_id,
                role,
                name,
                client_id,
                tx,
            } => {
                let identity = client_id.unwrap_or_else(|| format!("conn-{conn_id}"));
                if role == Role::Extension {
                    // 实例身份变更（扩展重载/更换 profile）时，原实例的在途执行
                    // 已随其 service worker 消亡：按丢失完成并释放额度，放行新
                    // 实例注册。旧行为是拒绝连接，但被采纳的孤儿执行有 660s
                    // 租期，期间扩展会陷入无限重连循环，整个 bridge 被卡死。
                    if !self.executing.is_empty()
                        && self
                            .extension_instance
                            .as_ref()
                            .is_some_and(|id| id != &identity)
                    {
                        let ids: Vec<_> = self.executing.keys().cloned().collect();
                        for id in ids {
                            self.complete(
                                &id,
                                Err("extension instance changed; execution result unknown".into()),
                            );
                        }
                    }
                    if let Some(old) = self.extension.take() {
                        self.disconnect(old);
                    }
                    self.extension = Some(conn_id);
                    self.extension_instance = Some(identity.clone());
                }
                // client_id 是扩展实例身份：区分"同实例重连"与"多副本互踢重连风暴"
                eprintln!(
                    "[hub {:>8.1}s] #{conn_id} registered as {role:?} {name:?} identity={identity}",
                    self.boot.elapsed().as_secs_f64()
                );
                self.conns.insert(
                    conn_id,
                    Conn {
                        role: role.clone(),
                        client_id: identity,
                        tx,
                    },
                );
                if role == Role::Extension {
                    let id = self.id("sync");
                    self.completed_during_sync.clear();
                    self.sync_id = Some(id.clone());
                    self.send(
                        conn_id,
                        WireMessage {
                            id: Some(id),
                            method: Some("_sync_executions".into()),
                            params: Some(json!({"ids": self.executing.keys().collect::<Vec<_>>()})),
                            ..WireMessage::default()
                        },
                    );
                }
            }
            HubMsg::Unregister { conn_id } => self.disconnect(conn_id),
            HubMsg::Forward { conn_id, msg } => {
                match self.conns.get(&conn_id).map(|c| c.role.clone()) {
                    Some(Role::Client) => self.client(conn_id, msg),
                    Some(Role::Extension) if self.extension == Some(conn_id) => self.browser(msg),
                    _ => {}
                }
            }
        }
        self.schedule();
    }
    fn disconnect(&mut self, conn: u64) {
        let is_extension = self.extension == Some(conn);
        // 之前不打日志，"注册完秒死"的重连风暴完全不可见。
        // 注意被新实例踢掉的旧扩展走 Register 里的 take() 再进来，is_extension 已为 false，
        // 所以按 role 标注而不是按"是否在槽上"。
        if let Some(c) = self.conns.get(&conn) {
            eprintln!(
                "[hub {:>8.1}s] #{conn} disconnected ({:?} {})",
                self.boot.elapsed().as_secs_f64(),
                c.role,
                c.client_id
            );
        }
        self.conns.remove(&conn);
        if is_extension {
            self.extension = None;
            self.sync_id = None;
            self.pending_evict_tabs.clear();
            self.pending_evict_windows.clear();
            let requests = std::mem::take(&mut self.resolutions)
                .into_values()
                .chain(std::mem::take(&mut self.inventory).into_values());
            for mut request in requests {
                self.reply(
                    &mut request,
                    Err("extension disconnected before execution".into()),
                );
            }
            // Browser scripts may outlive the WebSocket or service worker.
            // Closing is a drain state, not permission to release capacity.
            let keys: Vec<_> = self.tasks.keys().cloned().collect();
            for key in keys {
                self.close_task(&key, "extension disconnected; execution result unknown");
            }
            let executions = std::mem::take(&mut self.executing);
            for (id, (key, mut request)) in executions {
                self.reply(
                    &mut request,
                    Err("extension disconnected; execution result unknown".into()),
                );
                self.executing.insert(id, (key, request));
            }
        } else {
            self.resolutions.retain(|_, r| r.conn != conn);
            self.inventory.retain(|_, r| r.conn != conn);
            let keys: Vec<_> = self
                .tasks
                .iter()
                .filter(|(_, t)| t.conn == conn)
                .map(|(k, _)| k.clone())
                .collect();
            for key in keys {
                self.close_task(&key, "client disconnected");
            }
        }
    }
    fn client(&mut self, conn: u64, mut msg: WireMessage) {
        let Some(original) = msg.id.clone().filter(|id| !id.is_empty()) else {
            self.send(conn, WireMessage::err("", "missing id"));
            return;
        };
        let method = msg.method.as_deref().unwrap_or("").to_string();
        if method == "ping" {
            self.send(conn, WireMessage::ok(&original, json!({"pong":true})));
            return;
        }
        if method == "request_cancel" {
            let target = msg
                .params
                .as_ref()
                .and_then(|p| p["request_id"].as_str())
                .unwrap_or("");
            let ids: Vec<_> = self
                .resolutions
                .iter()
                .filter(|(_, r)| r.conn == conn && r.original == target)
                .map(|(id, _)| id.clone())
                .collect();
            for id in ids {
                if let Some(mut r) = self.resolutions.remove(&id) {
                    self.reply(&mut r, Err("request cancelled".into()));
                }
            }
            let keys: Vec<_> = self.tasks.keys().cloned().collect();
            for key in keys {
                let mut cancelled = Vec::new();
                if let Some(task) = self.tasks.get_mut(&key) {
                    let mut live = VecDeque::new();
                    for r in std::mem::take(&mut task.queue) {
                        if r.conn == conn && r.original == target {
                            cancelled.push(r);
                        } else {
                            live.push_back(r);
                        }
                    }
                    task.queue = live;
                }
                for mut r in cancelled {
                    self.reply(&mut r, Err("request cancelled".into()));
                }
                if self.tasks.get(&key).is_some_and(|t| {
                    t.conn == conn && t.queue.is_empty() && t.inflight.is_none() && !t.started
                }) {
                    self.remove_task(&key);
                }
            }
            let ids: Vec<_> = self
                .executing
                .iter()
                .filter(|(_, (_, r))| r.conn == conn && r.original == target)
                .map(|(id, _)| id.clone())
                .collect();
            for id in ids {
                if let Some((key, mut r)) = self.executing.remove(&id) {
                    self.reply(
                        &mut r,
                        Err("request cancelled; browser execution is draining".into()),
                    );
                    self.close_task(&key, "request cancelled");
                    self.executing.insert(id, (key, r));
                }
            }
            self.send(conn, WireMessage::ok(&original, json!({"cancelled":true})));
            return;
        }
        if matches!(method.as_str(), "task_end" | "task_cancel" | "task_status") {
            let task_id = msg
                .params
                .as_ref()
                .and_then(|p| p["task_id"].as_str())
                .unwrap_or("");
            if task_id.is_empty() {
                self.send(conn, WireMessage::err(&original, "task_id is required"));
                return;
            }
            let key = format!("{conn}:{task_id}");
            if method == "task_status" {
                let task = self.tasks.get(&key).or_else(|| {
                    self.tasks.values().find(|t| {
                        t.queue.iter().any(|r| r.public_task_key() == key)
                            || t.inflight
                                .as_ref()
                                .and_then(|id| self.executing.get(id))
                                .is_some_and(|(_, r)| r.public_task_key() == key)
                    })
                });
                let value = task.map(|t| json!({"task_id":task_id,
                    "state":if t.closing {"closing"} else if t.started {"running"} else {"queued"},
                    "window_ids":t.windows, "agent_id":t.agent_id, "inflight":t.inflight.is_some()}))
                    .unwrap_or_else(|| json!({"task_id":task_id,"state":if self.resolutions.values().any(|r|r.task_key()==key) {"resolving"} else {"finished"}}));
                self.send(conn, WireMessage::ok(&original, value));
            } else {
                let ids: Vec<_> = self
                    .resolutions
                    .iter()
                    .filter(|(_, r)| r.task_key() == key)
                    .map(|(id, _)| id.clone())
                    .collect();
                for id in ids {
                    if let Some(mut r) = self.resolutions.remove(&id) {
                        self.reply(&mut r, Err("task cancelled before execution".into()));
                    }
                }
                self.close_task(&key, "task is closing");
                let preparing: Vec<_> = self
                    .tasks
                    .iter()
                    .filter(|(_, t)| {
                        t.queue.iter().any(|r| r.public_task_key() == key)
                            || t.inflight
                                .as_ref()
                                .and_then(|id| self.executing.get(id))
                                .is_some_and(|(_, r)| r.public_task_key() == key)
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                for id in preparing {
                    self.close_task(&id, "task is closing");
                }
                if !self.finished.contains(&key) {
                    self.finished.push_back(key.clone());
                }
                if self.finished.len() > 4096 {
                    self.finished.pop_front();
                }
                let draining = self.tasks.contains_key(&key)
                    || self
                        .executing
                        .values()
                        .any(|(_, r)| r.public_task_key() == key);
                self.send(
                    conn,
                    WireMessage::ok(
                        &original,
                        json!({"task_id":task_id,"ended":!draining,
                    "state":if draining{"closing"}else{"finished"}}),
                    ),
                );
            }
            return;
        }
        let Some(ext) = self.extension else {
            self.send(conn, WireMessage::err(&original, "no extension connected"));
            return;
        };
        if self.sync_id.is_some() {
            self.send(
                conn,
                WireMessage::err(
                    &original,
                    "extension is reconciling executions; retry when ready",
                ),
            );
            return;
        }
        if method.starts_with('_') {
            self.send(
                conn,
                WireMessage::err(&original, "internal method is not callable by clients"),
            );
            return;
        }
        if msg.params.as_ref().is_some_and(|p| !p.is_object()) {
            self.send(
                conn,
                WireMessage::err(&original, "params must be an object"),
            );
            return;
        }
        let wire = self.id("request");
        if msg.params.is_none() {
            msg.params = Some(json!({}));
        }
        if msg
            .params
            .as_ref()
            .and_then(|p| p.get("task_id"))
            .is_some_and(|id| !id.is_null() && id.as_str().is_none_or(str::is_empty))
        {
            self.send(
                conn,
                WireMessage::err(&original, "task_id must be a non-empty string"),
            );
            return;
        }
        if method == "task_begin"
            && msg
                .params
                .as_ref()
                .and_then(|p| p["task_id"].as_str())
                .is_none()
        {
            msg.params.as_mut().unwrap()["task_id"] = json!(wire);
        }
        msg.client_id = self.conns.get(&conn).map(|c| c.client_id.clone());
        let remaining = msg.deadline_ms.map(|deadline| {
            deadline.saturating_sub(
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis()
                    .min(u64::MAX as u128) as u64,
            )
        });
        let timeout = Duration::from_millis(
            msg.timeout_ms
                .unwrap_or(DEFAULT_TIMEOUT.as_millis() as u64)
                .clamp(1, 600_000)
                .min(remaining.unwrap_or(u64::MAX)),
        );
        if timeout.is_zero() {
            self.send(
                conn,
                WireMessage::err(&original, "request expired before receipt"),
            );
            return;
        }
        let mut request = Request {
            conn,
            original,
            wire: wire.clone(),
            msg,
            deadline: Instant::now() + timeout,
            replied: false,
            bootstrap: false,
            orphan: false,
        };
        if matches!(method.as_str(), "list_tabs" | "list_windows") {
            let mut outgoing = request.msg.clone();
            outgoing.id = Some(wire.clone());
            self.inventory.insert(wire, request);
            self.send(ext, outgoing);
            return;
        }
        let key = request.task_key();
        if self.finished.contains(&key) {
            self.reply(&mut request, Err("task already finished".into()));
            return;
        }
        if let Some(task) = self.tasks.get(&key) {
            if task.closing {
                self.reply(&mut request, Err("task is closing".into()));
                return;
            }
            let params = request.msg.params.as_mut().unwrap();
            if params["window_id"].is_null() && task.windows.len() == 1 {
                params["window_id"] = json!(task.windows[0]);
            }
            if params["tab_id"].is_null() && method != "new_tab" {
                if let Some(tab) = task.tab {
                    params["tab_id"] = json!(tab);
                }
            }
        }
        // 资源容量管理：新开 tab / 窗口前先看 bridge 的 tab/window 队列是否打满，
        // 打满则先逐出最旧的若干条目（异步确认关闭，不阻塞本次创建）。
        let creates_window = method == "new_window";
        if creates_window
            || method == "new_tab"
            || (matches!(method.as_str(), "click" | "click_at")
                && request
                    .msg
                    .params
                    .as_ref()
                    .is_some_and(|p| p["new_tab"].as_bool() == Some(true)))
        {
            self.evict_before_create(creates_window);
        }
        self.resolve(request);
    }
    fn resolve(&mut self, mut request: Request) {
        let Some(ext) = self.extension else {
            self.reply(&mut request, Err("no extension connected".into()));
            return;
        };
        let method = request.msg.method.clone();
        let resolve_id = self.id("resolve");
        self.send(
            ext,
            WireMessage {
                id: Some(resolve_id.clone()),
                method: Some("_resolve_target".into()),
                client_id: request.msg.client_id.clone(),
                params: Some(json!({"method":method,"params":request.msg.params})),
                ..WireMessage::default()
            },
        );
        self.resolutions.insert(resolve_id, request);
    }
    fn browser(&mut self, msg: WireMessage) {
        if msg.method.as_deref() == Some("ping") {
            if let (Some(ext), Some(id)) = (self.extension, msg.id.as_deref()) {
                self.send(ext, WireMessage::ok(id, json!({"pong":true})));
            }
            return;
        }
        if msg.method.as_deref() == Some("_window_tasks") {
            self.reply_window_tasks(&msg);
            return;
        }
        if msg.method.as_deref() == Some("_bridge_inventory") {
            if let Some(params) = msg.params.as_ref() {
                self.reconcile_inventory(params);
            }
            return;
        }
        if msg.method.as_deref() == Some("_execution_expired") {
            // 扩展丢弃超龄执行条目时通知：按丢失完成处理，释放额度与窗口锁。
            if let Some(id) = msg.params.as_ref().and_then(|p| p["id"].as_str()) {
                self.complete(id, Err("execution expired without completion".into()));
            }
            return;
        }
        if msg.method.as_deref() == Some("_window_removed") {
            if let Some(window) = msg.params.as_ref().and_then(|p| p["window_id"].as_i64()) {
                // 关闭指令可能先触发窗口移除通知（包括关闭最后一个标签页）。
                // 保留这些指令等待真实响应，避免将正常清理误报为窗口丢失。
                let ids: Vec<_> = self
                    .executing
                    .iter()
                    .filter(|(_, (_, r))| {
                        r.msg.params.as_ref().and_then(|p| p["window_id"].as_i64()) == Some(window)
                            && !matches!(
                                r.msg.method.as_deref(),
                                Some(
                                    "close_window"
                                        | "close_agent_window"
                                        | "close_tab"
                                        | "close_auto_tabs"
                                )
                            )
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                for id in ids {
                    self.complete(&id, Err("target window was closed".into()));
                }
                // 取消该窗口的排队任务，close_task 会等待仍在执行的指令结束。
                let keys: Vec<_> = self
                    .tasks
                    .iter()
                    .filter(|(_, t)| t.windows.contains(&window))
                    .map(|(k, _)| k.clone())
                    .collect();
                for key in keys {
                    self.close_task(&key, "target window was closed");
                }
                // 级联清理：窗口没了，bridge 记录里的窗口与其标签页一并移除
                //（覆盖逐出连带的窗口自关、用户手动关闭 bridge 窗口等场景）
                self.remove_tracked_window(window);
            }
            return;
        }
        if msg.method.as_deref() == Some("_tab_created") {
            if let (Some(tab_id), Some(window_id)) = (
                msg.params.as_ref().and_then(|p| p["tab_id"].as_i64()),
                msg.params.as_ref().and_then(|p| p["window_id"].as_i64()),
            ) {
                if self.tracked_windows.contains_key(&window_id) {
                    self.tracked_tabs
                        .entry(tab_id)
                        .or_insert((Some(window_id), Instant::now()));
                    self.evict_tabs_if_needed(0);
                }
            }
            return;
        }
        if msg.method.as_deref() == Some("_tab_removed") {
            if let Some(tab_id) = msg.params.as_ref().and_then(|p| p["tab_id"].as_i64()) {
                self.tracked_tabs.remove(&tab_id);
            }
            return;
        }
        let Some(id) = msg.id.as_deref() else {
            return;
        };
        if self.sync_id.as_deref() == Some(id) {
            if msg.success != Some(true) {
                return;
            } // Fail closed with an old extension.
            self.sync_id = None;
            for entry in msg
                .result
                .as_ref()
                .and_then(|r| r["executions"].as_array())
                .into_iter()
                .flatten()
            {
                let Some(wire) = entry["id"].as_str() else {
                    continue;
                };
                if matches!(entry["state"].as_str(), Some("finished" | "completed")) {
                    self.complete(
                        wire,
                        Err(
                            "execution finished without a retained result; submit a new request"
                                .into(),
                        ),
                    );
                } else if entry["state"] == "closed" {
                    self.complete(wire, Err("target window was closed".into()));
                } else if matches!(entry["state"].as_str(), Some("running" | "unknown"))
                    && !self.executing.contains_key(wire)
                    && !self.completed_during_sync.contains(wire)
                {
                    // Adopt orphaned executions after a server restart. Their
                    // capacity stays reserved until a completion/closed proof,
                    // the extension reports them expired, or ORPHAN_LEASE runs
                    // out (fail-open; see the tick() sweep).
                    let windows = window_ids(&entry["window_ids"]).unwrap_or_default();
                    let key = format!("orphan:{wire}");
                    self.tasks.insert(
                        key.clone(),
                        Task {
                            conn: 0,
                            public_id: None,
                            agent_id: None,
                            windows,
                            tab: None,
                            started: true,
                            closing: true,
                            inflight: Some(wire.into()),
                            queue: VecDeque::new(),
                            touched: Instant::now(),
                        },
                    );
                    self.executing.insert(
                        wire.into(),
                        (
                            key,
                            Request {
                                conn: 0,
                                original: wire.into(),
                                wire: wire.into(),
                                msg: WireMessage::default(),
                                deadline: Instant::now() + ORPHAN_LEASE,
                                replied: true,
                                bootstrap: false,
                                orphan: true,
                            },
                        ),
                    );
                }
            }
            self.completed_during_sync.clear();
            return;
        }
        if let Some(mut request) = self.inventory.remove(id) {
            self.reply(&mut request, wire_result(&msg));
            return;
        }
        if let Some(mut request) = self.resolutions.remove(id) {
            if request.deadline <= Instant::now() {
                self.reply(&mut request, Err("request expired before execution".into()));
                return;
            }
            let result = match wire_result(&msg) {
                Ok(v) => v,
                Err(e) => {
                    self.reply(&mut request, Err(e));
                    return;
                }
            };
            let Some(windows) = window_ids(&result["window_ids"]) else {
                self.reply(
                    &mut request,
                    Err("extension returned invalid window scope".into()),
                );
                return;
            };
            if !result["params"].is_object() {
                self.reply(
                    &mut request,
                    Err("extension returned invalid target params".into()),
                );
                return;
            }
            request.bootstrap = result["needs_default_window"] == true;
            // 默认窗口引导即将新建 window+tab（若原请求自身也建 tab 则一并计入）：放行前先做容量逐出
            if request.bootstrap {
                self.evict_windows_if_needed(1);
                let extra_tab = usize::from(Self::request_creates_tab_itself(&request));
                self.evict_tabs_if_needed(1 + extra_tab);
            }
            let method = request.msg.method.as_deref().unwrap_or("");
            if windows.is_empty()
                && !request.bootstrap
                && !matches!(
                    method,
                    "new_window" | "close_auto_tabs" | "close_agent_window" | "net_monitor"
                )
            {
                self.reply(
                    &mut request,
                    Err("extension did not resolve a browser window".into()),
                );
                return;
            }
            request.msg.params = Some(result["params"].clone());
            // 隔离强制：bridge 只能操作自己创建的窗口。引导流程（默认窗口尚未
            // 落地登记）与本身即创建/清理入口的指令豁免；list_tabs/list_windows
            // 走 inventory 路径，到不了这里。
            let exempt = (request.bootstrap && windows.is_empty())
                || matches!(
                    method,
                    "new_window" | "close_auto_tabs" | "close_agent_window"
                );
            if !exempt
                && windows
                    .iter()
                    .any(|w| !self.tracked_windows.contains_key(w))
            {
                self.reply(
                    &mut request,
                    Err(
                        "bridge may only operate on windows it created; omit window_id to use a bridge window, or create one with new_window".into(),
                    ),
                );
                return;
            }
            // 命中自建窗口/标签页：刷新最近使用时间（逐出按此排序）
            let now = Instant::now();
            for w in &windows {
                if let Some(last_used) = self.tracked_windows.get_mut(w) {
                    *last_used = now;
                }
            }
            if let Some(tab_id) = request
                .msg
                .params
                .as_ref()
                .and_then(|p| p["tab_id"].as_i64())
            {
                if let Some(entry) = self.tracked_tabs.get_mut(&tab_id) {
                    entry.1 = now;
                }
            }
            let key = request.task_key();
            if self.finished.contains(&key) {
                self.reply(&mut request, Err("task already finished".into()));
                return;
            }
            if let Some(task) = self.tasks.get(&key) {
                if task.closing || task.windows != windows {
                    self.reply(
                        &mut request,
                        Err("task is closing or target window differs from task scope".into()),
                    );
                    return;
                }
            } else {
                let public_id = request
                    .msg
                    .params
                    .as_ref()
                    .and_then(|p| p["task_id"].as_str())
                    .filter(|_| !request.bootstrap)
                    .map(str::to_string);
                let agent_id = request
                    .msg
                    .params
                    .as_ref()
                    .and_then(|p| p["agent_id"].as_str())
                    .map(str::to_string);
                self.tasks.insert(
                    key.clone(),
                    Task {
                        conn: request.conn,
                        public_id,
                        agent_id,
                        windows,
                        tab: result["params"]["tab_id"].as_i64(),
                        started: false,
                        closing: false,
                        inflight: None,
                        queue: VecDeque::new(),
                        touched: Instant::now(),
                    },
                );
                self.order.push_back(key.clone());
            }
            let task = self.tasks.get_mut(&key).unwrap();
            task.touched = Instant::now();
            task.queue.push_back(request);
            return;
        }
        if let Some((tab_id, _)) = self.pending_evict_tabs.remove(id) {
            match wire_result(&msg) {
                Ok(_) => {
                    self.tracked_tabs.remove(&tab_id);
                }
                Err(err) if is_missing_tab_error(&err) => {
                    self.tracked_tabs.remove(&tab_id);
                }
                Err(err) => {
                    eprintln!(
                        "[hub {:>8.1}s] evict close_tab failed (tab_id={tab_id}): {err}; retaining in tracked_tabs for retry",
                        self.boot.elapsed().as_secs_f64()
                    );
                }
            }
            return;
        }
        if let Some((window_id, _)) = self.pending_evict_windows.remove(id) {
            match wire_result(&msg) {
                Ok(_) => {
                    self.remove_tracked_window(window_id);
                }
                Err(err) if is_missing_window_error(&err) => {
                    self.remove_tracked_window(window_id);
                }
                Err(err) => {
                    eprintln!(
                        "[hub {:>8.1}s] evict close_window failed (window_id={window_id}): {err}; retaining in tracked_windows for retry",
                        self.boot.elapsed().as_secs_f64()
                    );
                }
            }
            return;
        }
        self.complete(id, wire_result(&msg));
    }
    fn complete(&mut self, wire: &str, result: Result<Value, String>) {
        if self.sync_id.is_some() {
            self.completed_during_sync.insert(wire.to_string());
        }
        let Some((key, mut request)) = self.executing.remove(wire) else {
            return;
        };
        if request.bootstrap {
            let closing = self.tasks.get(&key).is_none_or(|task| task.closing);
            self.remove_task(&key);
            match result {
                Ok(value) if !closing && !request.replied && request.deadline > Instant::now() => {
                    // 默认窗口落地：登记 bridge 自建窗口与其初始标签页，
                    // 后续对该窗口的强制拦截放行依赖这条记录
                    if let Some(w) = value["window_id"].as_i64() {
                        let now = Instant::now();
                        self.tracked_windows.insert(w, now);
                        if let Some(t) = value["tab_id"].as_i64() {
                            self.tracked_tabs.insert(t, (Some(w), now));
                        }
                    }
                    request.bootstrap = false;
                    request.wire = self.id("request");
                    if Self::request_creates_tab_itself(&request) {
                        self.evict_tabs_if_needed(1);
                    }
                    self.resolve(request);
                }
                Err(error) => self.reply(&mut request, Err(error)),
                _ => self.reply(
                    &mut request,
                    Err("request expired or cancelled during window setup".into()),
                ),
            }
            return;
        }
        if let Some(task) = self.tasks.get_mut(&key) {
            task.inflight = None;
            task.touched = Instant::now();
            if let Ok(value) = &result {
                if let Some(tab) = value["tab_id"].as_i64() {
                    task.tab = Some(tab);
                }
            }
        }
        // bridge 自建资源登记/回收：创建类指令成功后登记，关闭类指令成功后回收。
        // 容量逐出时 server 直发的 close 在 browser() 中单独确认回包。
        let method = request.msg.method.as_deref().unwrap_or("").to_string();
        if let Ok(value) = &result {
            match method.as_str() {
                "new_window" => {
                    if let Some(w) = value["window_id"].as_i64() {
                        let now = Instant::now();
                        self.tracked_windows.insert(w, now);
                        if let Some(t) = value["tab_id"].as_i64() {
                            self.tracked_tabs.insert(t, (Some(w), now));
                        }
                    }
                }
                "new_tab" => {
                    if let Some(t) = value["tab_id"].as_i64() {
                        let w = value["window_id"].as_i64().or_else(|| {
                            request
                                .msg
                                .params
                                .as_ref()
                                .and_then(|p| p["window_id"].as_i64())
                        });
                        self.tracked_tabs.insert(t, (w, Instant::now()));
                    }
                }
                // click/click_at 的 --new-tab 流程由扩展代开标签页，响应带
                // window_id 表示本次新开了 tab（普通 click 响应无 window_id 字段）
                "click" | "click_at" => {
                    if let (Some(t), Some(w)) =
                        (value["tab_id"].as_i64(), value["window_id"].as_i64())
                    {
                        self.tracked_tabs.insert(t, (Some(w), Instant::now()));
                    }
                }
                "close_tab" if value["closed"].as_bool() == Some(true) => {
                    if let Some(t) = value["tab_id"].as_i64() {
                        self.tracked_tabs.remove(&t);
                    }
                }
                "close_window" | "close_agent_window"
                    if value["closed"].as_bool() == Some(true) =>
                {
                    if let Some(w) = value["window_id"].as_i64() {
                        self.remove_tracked_window(w);
                    }
                }
                "close_auto_tabs" => {
                    if let Some(closed) = value["closed"].as_array() {
                        for tab_id in closed.iter().filter_map(Value::as_i64) {
                            self.tracked_tabs.remove(&tab_id);
                        }
                    }
                }
                _ => {}
            }
        }
        self.reply(&mut request, result);
        if self
            .tasks
            .get(&key)
            .is_some_and(|t| t.closing || t.public_id.is_none())
        {
            self.close_task(&key, "task finished");
        }
    }
    fn tick(&mut self) {
        let now = Instant::now();
        let ids: Vec<_> = self
            .resolutions
            .iter()
            .filter(|(_, r)| r.deadline <= now)
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            if let Some(mut r) = self.resolutions.remove(&id) {
                self.reply(&mut r, Err("request expired resolving target".into()));
            }
        }
        let ids: Vec<_> = self
            .inventory
            .iter()
            .filter(|(_, r)| r.deadline <= now)
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            if let Some(mut r) = self.inventory.remove(&id) {
                self.reply(&mut r, Err("request timed out".into()));
            }
        }
        let ids: Vec<_> = self
            .executing
            .iter()
            .filter(|(_, (_, r))| !r.replied && r.deadline <= now)
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            if let Some((key, mut r)) = self.executing.remove(&id) {
                self.reply(
                    &mut r,
                    Err("request timed out; browser execution is draining".into()),
                );
                self.close_task(&key, "task timed out");
                self.executing.insert(id, (key, r));
            }
        }
        // 孤儿执行的最大租期兜底：超过 ORPHAN_LEASE 仍等不到完成证明（扩展
        // 也没上报 _execution_expired）的，按丢失 fail-open 释放，避免扩展
        // 挂起时永久占用全局额度与窗口锁。迟到的真实响应因不在 executing
        // 里会被 complete() 自然忽略。
        let ids: Vec<_> = self
            .executing
            .iter()
            .filter(|(_, (_, r))| r.orphan && r.deadline <= now)
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            if let Some((key, _)) = self.executing.remove(&id) {
                self.remove_task(&key);
            }
        }
        let keys: Vec<_> = self.tasks.keys().cloned().collect();
        for key in keys {
            let mut expired = Vec::new();
            if let Some(task) = self.tasks.get_mut(&key) {
                let mut live = VecDeque::new();
                for r in std::mem::take(&mut task.queue) {
                    if r.deadline <= now {
                        expired.push(r);
                    } else {
                        live.push_back(r);
                    }
                }
                task.queue = live;
            }
            let had_expired = !expired.is_empty();
            for mut r in expired {
                self.reply(&mut r, Err("request expired in queue; not executed".into()));
            }
            if self.tasks.get(&key).is_some_and(|t| {
                t.inflight.is_none()
                    && t.queue.is_empty()
                    && (!t.started
                        || had_expired
                        || now.duration_since(t.touched) >= LEASE_IDLE_TIMEOUT)
            }) {
                self.close_task(&key, "task lease expired");
            }
        }
        let timed_out_tabs: Vec<_> = self
            .pending_evict_tabs
            .iter()
            .filter(|(_, (_, sent_at))| now.duration_since(*sent_at) >= EVICT_TIMEOUT)
            .map(|(wire, (tab_id, _))| (wire.clone(), *tab_id))
            .collect();
        for (wire, tab_id) in timed_out_tabs {
            self.pending_evict_tabs.remove(&wire);
            eprintln!(
                "[hub {:>8.1}s] eviction close_tab timed out (tab_id={tab_id}); retaining in tracked_tabs for retry",
                self.boot.elapsed().as_secs_f64()
            );
        }
        let timed_out_windows: Vec<_> = self
            .pending_evict_windows
            .iter()
            .filter(|(_, (_, sent_at))| now.duration_since(*sent_at) >= EVICT_TIMEOUT)
            .map(|(wire, (window_id, _))| (wire.clone(), *window_id))
            .collect();
        for (wire, window_id) in timed_out_windows {
            self.pending_evict_windows.remove(&wire);
            eprintln!(
                "[hub {:>8.1}s] eviction close_window timed out (window_id={window_id}); retaining in tracked_windows for retry",
                self.boot.elapsed().as_secs_f64()
            );
        }
        // 空闲回收：补上"任务结束后尾部标签页无人回收"的缺口（容量逐出只在新建时触发）
        self.evict_idle_tabs(now);
        self.schedule();
    }
    /// Read-only snapshot for the extension side panel. Does not admit work.
    fn reply_window_tasks(&self, msg: &WireMessage) {
        let Some(ext) = self.extension else {
            return;
        };
        let Some(id) = msg.id.as_deref().filter(|id| !id.is_empty()) else {
            return;
        };
        match msg
            .params
            .as_ref()
            .and_then(|params| params["window_id"].as_i64())
        {
            Some(window_id) if window_id >= 0 => {
                self.send(ext, WireMessage::ok(id, self.window_tasks(window_id)));
            }
            _ => self.send(
                ext,
                WireMessage::err(id, "window_id must be a non-negative integer"),
            ),
        }
    }
    fn window_tasks(&self, window_id: i64) -> Value {
        let mut keys: Vec<String> = self.order.iter().cloned().collect();
        for key in self.tasks.keys() {
            if !keys.iter().any(|existing| existing == key) {
                keys.push(key.clone());
            }
        }
        let mut running = Vec::new();
        let mut pending = Vec::new();
        for key in keys {
            let Some(task) = self.tasks.get(&key) else {
                continue;
            };
            if !task.windows.contains(&window_id) {
                continue;
            }
            let view = self.task_view(&key, task);
            if task.started {
                running.push(view);
            } else {
                pending.push(view);
            }
        }
        json!({ "window_id": window_id, "running": running, "pending": pending })
    }
    fn task_view(&self, key: &str, task: &Task) -> Value {
        let inflight = task
            .inflight
            .as_deref()
            .and_then(|id| self.executing.get(id))
            .map(|(_, request)| step_view(request));
        let queued: Vec<_> = task.queue.iter().map(step_view).collect();
        json!({
            "key": key,
            "task_id": task.public_id,
            "agent_id": task.agent_id,
            "client_id": self.conns.get(&task.conn).map(|conn| conn.client_id.clone()),
            "state": if task.closing { "closing" } else if task.started { "running" } else { "queued" },
            "window_ids": task.windows,
            "tab_id": task.tab,
            "inflight": inflight,
            "queued": queued,
        })
    }
    fn schedule(&mut self) {
        let Some(ext) = self.extension else {
            return;
        };
        if self.sync_id.is_some() {
            return;
        }
        let mut running = self.tasks.values().filter(|t| t.started).count();
        let mut occupied: HashSet<i64> = self
            .tasks
            .values()
            .filter(|t| t.started)
            .flat_map(|t| t.windows.iter().copied())
            .collect();
        for key in self.order.clone() {
            let Some(task) = self.tasks.get_mut(&key) else {
                continue;
            };
            if task.closing || task.inflight.is_some() || task.queue.is_empty() {
                continue;
            }
            // Check expiration at admission too, not just on the periodic tick.
            if task
                .queue
                .front()
                .is_some_and(|r| r.deadline <= Instant::now())
            {
                continue;
            }
            if !task.started {
                if running >= MAX_RUNNING || task.windows.iter().any(|w| occupied.contains(w)) {
                    continue;
                }
                task.started = true;
                running += 1;
                occupied.extend(task.windows.iter().copied());
            }
            let mut request = task.queue.pop_front().unwrap();
            task.touched = Instant::now();
            if request.msg.method.as_deref() == Some("task_begin") {
                let value = json!({"task_id":task.public_id,"state":"running","window_ids":task.windows,"window_id":task.windows.first(),"tab_id":task.tab});
                self.reply(&mut request, Ok(value));
                continue;
            }
            task.inflight = Some(request.wire.clone());
            let mut outgoing = request.msg.clone();
            outgoing.id = Some(request.wire.clone());
            if request.bootstrap {
                outgoing.method = Some("_ensure_default_window".into());
            }
            outgoing.params.as_mut().unwrap()["_window_ids"] = json!(task.windows);
            self.executing.insert(request.wire.clone(), (key, request));
            self.send(ext, outgoing);
        }
    }

    /// 逐出标签页时直接向扩展发送关闭指令，并登记 pending_evict_tabs 等待确认。
    /// 扩展对直发的 close_tab 豁免 `_window_ids` 准入检查；仅在收到成功响应或
    /// "标签页不存在"错误时才移出 tracked_tabs，瞬态失败保留记录供后续重试。
    fn send_close_tab(&mut self, tab_id: i64) {
        let Some(ext) = self.extension else {
            return;
        };
        let wire = self.id("close");
        self.pending_evict_tabs
            .insert(wire.clone(), (tab_id, Instant::now()));
        self.send(
            ext,
            WireMessage {
                id: Some(wire),
                method: Some("close_tab".into()),
                params: Some(json!({ "tab_id": tab_id })),
                ..WireMessage::default()
            },
        );
    }

    /// 向扩展发送窗口逐出关闭指令，并登记 pending_evict_windows 等待确认。
    /// 确认关闭（或窗口已不存在）后才级联移除窗口及其标签页记录。
    fn send_close_window(&mut self, window_id: i64) {
        let Some(ext) = self.extension else {
            return;
        };
        let wire = self.id("close");
        self.pending_evict_windows
            .insert(wire.clone(), (window_id, Instant::now()));
        self.send(
            ext,
            WireMessage {
                id: Some(wire),
                method: Some("close_window".into()),
                params: Some(json!({ "window_id": window_id })),
                ..WireMessage::default()
            },
        );
    }

    /// 移除一个 bridge 窗口的全部记录；窗口内标签页记录级联移除
    ///（窗口关闭时 Chrome 会连带关闭其中所有标签页）。
    fn remove_tracked_window(&mut self, window_id: i64) {
        self.tracked_windows.remove(&window_id);
        self.tracked_tabs.retain(|_, (w, _)| *w != Some(window_id));
    }

    fn request_creates_tab_itself(req: &Request) -> bool {
        matches!(req.msg.method.as_deref(), Some("new_tab" | "new_window"))
            || (matches!(req.msg.method.as_deref(), Some("click" | "click_at"))
                && req
                    .msg
                    .params
                    .as_ref()
                    .is_some_and(|p| p["new_tab"].as_bool() == Some(true)))
    }

    fn inflight_tab_creates(&self) -> usize {
        self.resolutions
            .values()
            .chain(self.tasks.values().flat_map(|t| t.queue.iter()))
            .chain(self.executing.values().map(|(_, r)| r))
            .map(|r| usize::from(r.bootstrap) + usize::from(Self::request_creates_tab_itself(r)))
            .sum()
    }

    fn inflight_window_creates(&self) -> usize {
        self.resolutions
            .values()
            .chain(self.tasks.values().flat_map(|t| t.queue.iter()))
            .chain(self.executing.values().map(|(_, r)| r))
            .filter(|r| r.bootstrap || r.msg.method.as_deref() == Some("new_window"))
            .count()
    }

    /// tab 队列超限时，逐出最近使用时间最旧的若干个（至少 TAB_EVICT_COUNT，
    /// 若计入在途创建与本次 incoming 后仍超过上限则按实际超出量逐出）。
    /// 跳过已在 pending_evict_tabs / pending_evict_windows 中的条目，避免重复下发或双重扣减。
    fn evict_tabs_if_needed(&mut self, incoming: usize) {
        let evicting_tabs: HashSet<i64> = self
            .pending_evict_tabs
            .values()
            .map(|(tab_id, _)| *tab_id)
            .collect();
        let evicting_windows: HashSet<i64> = self
            .pending_evict_windows
            .values()
            .map(|(window_id, _)| *window_id)
            .collect();
        let mut candidates: Vec<(Instant, i64)> = self
            .tracked_tabs
            .iter()
            .filter(|(tab_id, (window_id, _))| {
                !evicting_tabs.contains(tab_id)
                    && !window_id.is_some_and(|wid| evicting_windows.contains(&wid))
            })
            .map(|(tab_id, (_, last_used))| (*last_used, *tab_id))
            .collect();
        let inflight = self.inflight_tab_creates();
        let effective = candidates.len() + inflight;
        if effective + incoming <= MAX_TRACKED_TABS {
            return;
        }
        let over = (effective + incoming).saturating_sub(MAX_TRACKED_TABS);
        let count = TAB_EVICT_COUNT.max(over);
        candidates.sort_by_key(|(last_used, tab_id)| (*last_used, *tab_id));
        candidates.truncate(count);
        let victims: Vec<i64> = candidates.into_iter().map(|(_, tab_id)| tab_id).collect();
        if victims.is_empty() {
            return;
        }
        eprintln!(
            "[hub {:>8.1}s] evicting {} tab(s): {:?} (tracked={}, pending_evict={}, inflight={}, incoming={})",
            self.boot.elapsed().as_secs_f64(),
            victims.len(),
            victims,
            self.tracked_tabs.len(),
            self.pending_evict_tabs.len(),
            inflight,
            incoming,
        );
        for tab_id in victims {
            self.send_close_tab(tab_id);
        }
    }

    /// 窗口队列超限时，逐出最近使用时间最旧的若干个（至少 WINDOW_EVICT_COUNT，
    /// 超出更多时按实际超出量逐出）。
    fn evict_windows_if_needed(&mut self, incoming: usize) {
        let evicting: HashSet<i64> = self
            .pending_evict_windows
            .values()
            .map(|(window_id, _)| *window_id)
            .collect();
        let mut candidates: Vec<(Instant, i64)> = self
            .tracked_windows
            .iter()
            .filter(|(window_id, _)| !evicting.contains(window_id))
            .map(|(window_id, last_used)| (*last_used, *window_id))
            .collect();
        let inflight = self.inflight_window_creates();
        let effective = candidates.len() + inflight;
        if effective + incoming <= MAX_TRACKED_WINDOWS {
            return;
        }
        let over = (effective + incoming).saturating_sub(MAX_TRACKED_WINDOWS);
        let count = WINDOW_EVICT_COUNT.max(over);
        candidates.sort_by_key(|(last_used, window_id)| (*last_used, *window_id));
        candidates.truncate(count);
        let victims: Vec<i64> = candidates
            .into_iter()
            .map(|(_, window_id)| window_id)
            .collect();
        if victims.is_empty() {
            return;
        }
        eprintln!(
            "[hub {:>8.1}s] evicting {} window(s): {:?} (tracked={}, pending_evict={}, inflight={}, incoming={})",
            self.boot.elapsed().as_secs_f64(),
            victims.len(),
            victims,
            self.tracked_windows.len(),
            self.pending_evict_windows.len(),
            inflight,
            incoming,
        );
        for window_id in victims {
            self.send_close_window(window_id);
        }
    }

    /// 扩展连接时上报现存 bridge 资源清单：server 重启后据此重建队列，
    /// 避免把已存在的 agent 窗口误判为用户窗口而拒绝服务。
    /// 全量对账：以上报为准替换本地图表，保留存活条目的最近使用时间，
    /// 清掉已失效记录；若重建后已超上限则立即补触发逐出。
    fn reconcile_inventory(&mut self, params: &Value) {
        let now = Instant::now();
        self.pending_evict_tabs.clear();
        self.pending_evict_windows.clear();
        let mut windows = HashMap::new();
        if let Some(list) = params["windows"].as_array() {
            for window_id in list.iter().filter_map(Value::as_i64) {
                let last_used = self.tracked_windows.get(&window_id).copied().unwrap_or(now);
                windows.insert(window_id, last_used);
            }
        }
        let mut tabs = HashMap::new();
        if let Some(list) = params["tabs"].as_array() {
            for tab in list {
                if let Some(tab_id) = tab["tab_id"].as_i64() {
                    let last_used = self
                        .tracked_tabs
                        .get(&tab_id)
                        .map(|(_, ts)| *ts)
                        .unwrap_or(now);
                    tabs.insert(tab_id, (tab["window_id"].as_i64(), last_used));
                }
            }
        }
        self.tracked_windows = windows;
        self.tracked_tabs = tabs;
        self.evict_windows_if_needed(0);
        self.evict_tabs_if_needed(0);
    }

    /// 创建入口（new_tab / new_window / click --new-tab / click_at --new-tab）在放行前
    /// 检查容量并逐出。先逐出窗口，再逐出标签页，避免为即将被关窗口里的 tab 重复发关闭。
    fn evict_before_create(&mut self, creates_window: bool) {
        if creates_window {
            self.evict_windows_if_needed(1);
        }
        self.evict_tabs_if_needed(1);
    }

    /// 空闲回收扫描（tick 周期调用）：逐出超过 TAB_IDLE_TIMEOUT 未被任何指令
    /// 命中的自建标签页，回收任务结束后残留的尾部资源。豁免：活跃任务占用的
    /// 窗口整体（窗口锁语义，运行中任务可能在窗口内换页）、任务当前标签页、
    /// 在途/解析中的指令引用的标签页，以及已在逐出中的条目。走 send_close_tab
    /// 的确认机制，失败保留记录待下轮扫描重试。
    fn evict_idle_tabs(&mut self, now: Instant) {
        if self.extension.is_none() || self.sync_id.is_some() {
            return;
        }
        if now.duration_since(self.idle_sweep_last) < IDLE_SWEEP_INTERVAL {
            return;
        }
        self.idle_sweep_last = now;
        let busy_windows: HashSet<i64> = self
            .tasks
            .values()
            .flat_map(|t| t.windows.iter().copied())
            .collect();
        let mut busy_tabs: HashSet<i64> = self.tasks.values().filter_map(|t| t.tab).collect();
        for r in self
            .executing
            .values()
            .map(|(_, r)| r)
            .chain(self.resolutions.values())
        {
            if let Some(tab_id) = r.msg.params.as_ref().and_then(|p| p["tab_id"].as_i64()) {
                busy_tabs.insert(tab_id);
            }
        }
        let evicting_tabs: HashSet<i64> = self
            .pending_evict_tabs
            .values()
            .map(|(tab_id, _)| *tab_id)
            .collect();
        let evicting_windows: HashSet<i64> = self
            .pending_evict_windows
            .values()
            .map(|(window_id, _)| *window_id)
            .collect();
        let victims: Vec<i64> = self
            .tracked_tabs
            .iter()
            .filter(|(tab_id, (window_id, last_used))| {
                now.duration_since(*last_used) >= TAB_IDLE_TIMEOUT
                    && !busy_tabs.contains(tab_id)
                    && !window_id.is_some_and(|w| busy_windows.contains(&w))
                    && !evicting_tabs.contains(tab_id)
                    && !window_id.is_some_and(|w| evicting_windows.contains(&w))
            })
            .map(|(tab_id, _)| *tab_id)
            .collect();
        if victims.is_empty() {
            return;
        }
        eprintln!(
            "[hub {:>8.1}s] evicting {} idle tab(s): {:?} (idle >= {}s)",
            self.boot.elapsed().as_secs_f64(),
            victims.len(),
            victims,
            TAB_IDLE_TIMEOUT.as_secs(),
        );
        for tab_id in victims {
            self.send_close_tab(tab_id);
        }
    }
}

fn is_missing_tab_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("no tab") || lower.contains("not found")
}

fn is_missing_window_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("no window") || lower.contains("not found")
}

fn step_view(request: &Request) -> Value {
    json!({
        "id": request.original,
        "method": request.msg.method.clone().unwrap_or_default(),
        "detail": step_detail(request),
    })
}

fn step_detail(request: &Request) -> Option<String> {
    let params = request.msg.params.as_ref()?;
    let method = request.msg.method.as_deref().unwrap_or("");
    let raw = match method {
        "navigate" | "new_tab" => params["url"].as_str(),
        "press_key" => params["key"].as_str(),
        "scrape" => params["item"].as_str(),
        "run_script" | "screenshot" | "get_page_content" | "get_page_markdown"
        | "get_a11y_tree" | "task_begin" | "close_tab" | "close_auto_tabs" | "close_window"
        | "close_agent_window" => None,
        _ => params
            .get("target")
            .and_then(|target| target.get("value"))
            .and_then(Value::as_str)
            .or_else(|| params.get("url").and_then(Value::as_str)),
    }?;
    let text = raw.trim();
    if text.is_empty() {
        None
    } else {
        Some(truncate_chars(text, 96))
    }
}

fn truncate_chars(text: &str, max: usize) -> String {
    let mut chars = text.chars();
    let truncated: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        format!("{truncated}…")
    } else {
        truncated
    }
}

fn window_ids(value: &Value) -> Option<Vec<i64>> {
    let mut ids = value
        .as_array()?
        .iter()
        .map(Value::as_i64)
        .collect::<Option<Vec<_>>>()?;
    if ids.iter().any(|id| *id < 0) {
        return None;
    }
    ids.sort_unstable();
    ids.dedup();
    Some(ids)
}
fn wire_result(msg: &WireMessage) -> Result<Value, String> {
    if msg.success == Some(true) {
        Ok(msg.result.clone().unwrap_or(Value::Null))
    } else {
        Err(msg
            .error
            .clone()
            .unwrap_or_else(|| "extension request failed".into()))
    }
}
pub(super) async fn hub_loop(mut rx: mpsc::UnboundedReceiver<HubMsg>) {
    let mut hub = Hub::new();
    let mut ticker = tokio::time::interval(Duration::from_millis(20));
    loop {
        tokio::select! {
            event=rx.recv()=>match event{Some(event)=>hub.event(event),None=>break},
            _=ticker.tick()=>hub.tick(),
        }
    }
}

#[cfg(test)]
mod tests;
