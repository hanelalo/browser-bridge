use super::*;

struct Fixture {
    hub: Hub,
    browser: mpsc::UnboundedReceiver<Message>,
    a: mpsc::UnboundedReceiver<Message>,
    b: mpsc::UnboundedReceiver<Message>,
}
fn recv(rx: &mut mpsc::UnboundedReceiver<Message>) -> WireMessage {
    let Message::Text(text) = rx.try_recv().expect("expected outgoing message") else {
        panic!("expected text")
    };
    serde_json::from_str(&text).unwrap()
}
impl Fixture {
    fn new() -> Self {
        let mut hub = Hub::new();
        let (tx, browser) = mpsc::unbounded_channel();
        hub.event(HubMsg::Register {
            conn_id: 1,
            role: Role::Extension,
            name: "test".into(),
            client_id: Some("instance".into()),
            tx,
        });
        let (tx, a) = mpsc::unbounded_channel();
        hub.event(HubMsg::Register {
            conn_id: 2,
            role: Role::Client,
            name: "a".into(),
            client_id: Some("mcp-a".into()),
            tx,
        });
        let (tx, b) = mpsc::unbounded_channel();
        hub.event(HubMsg::Register {
            conn_id: 3,
            role: Role::Client,
            name: "b".into(),
            client_id: Some("mcp-b".into()),
            tx,
        });
        let mut f = Self { hub, browser, a, b };
        let sync = recv(&mut f.browser);
        f.respond(&sync, json!({"executions":[]}));
        f
    }
    fn request(&mut self, conn: u64, id: &str, method: &str, params: Value) {
        self.hub.event(HubMsg::Forward {
            conn_id: conn,
            msg: WireMessage {
                id: Some(id.into()),
                method: Some(method.into()),
                params: Some(params),
                ..WireMessage::default()
            },
        });
    }
    /// 模拟扩展连接时上报 `_bridge_inventory`：强制拦截只放行 bridge 自建窗口。
    fn track(&mut self, window: i64) {
        self.hub.event(HubMsg::Forward {
            conn_id: self.hub.extension.expect("extension connected"),
            msg: WireMessage {
                id: None,
                method: Some("_bridge_inventory".into()),
                params: Some(json!({
                    "windows": [window],
                    "tabs": [{"tab_id": window * 10, "window_id": window}],
                })),
                ..WireMessage::default()
            },
        });
    }
    fn resolve(&mut self, window: i64) -> WireMessage {
        let resolve = recv(&mut self.browser);
        assert_eq!(resolve.method.as_deref(), Some("_resolve_target"));
        let mut params = resolve.params.as_ref().unwrap()["params"].clone();
        params["window_id"] = json!(window);
        if params["tab_id"].is_null() {
            params["tab_id"] = json!(window * 10);
        }
        self.track(window);
        self.respond(&resolve, json!({"window_ids":[window],"params":params}));
        resolve
    }
    fn submit(&mut self, conn: u64, id: &str, window: i64, task: Option<&str>) {
        self.request(
            conn,
            id,
            "run_script",
            json!({"window_id":window,"task_id":task}),
        );
        self.resolve(window);
    }
    fn respond(&mut self, msg: &WireMessage, result: Value) {
        self.hub.event(HubMsg::Forward {
            conn_id: self.hub.extension.expect("extension connected"),
            msg: WireMessage::ok(msg.id.as_deref().unwrap(), result),
        });
    }
    fn respond_err(&mut self, msg: &WireMessage, error: &str) {
        self.hub.event(HubMsg::Forward {
            conn_id: self.hub.extension.expect("extension connected"),
            msg: WireMessage::err(msg.id.as_deref().unwrap(), error),
        });
    }
    fn window_tasks(&mut self, window: i64) -> Value {
        self.hub.event(HubMsg::Forward {
            conn_id: 1,
            msg: WireMessage {
                id: Some(format!("snap-{window}")),
                method: Some("_window_tasks".into()),
                params: Some(json!({ "window_id": window })),
                ..WireMessage::default()
            },
        });
        let snap = recv(&mut self.browser);
        assert_eq!(snap.success, Some(true));
        snap.result.expect("snapshot")
    }
    fn expire_execution(&mut self, command: &WireMessage) {
        self.hub
            .executing
            .get_mut(command.id.as_deref().unwrap())
            .unwrap()
            .1
            .deadline = Instant::now() - Duration::from_millis(1);
        self.hub.tick();
    }
    /// 注销旧扩展并以新连接注册，返回扩展收到的第一条消息（sync 请求）。
    /// 后续发给扩展的消息走 f.browser 新 channel。
    fn reconnect_extension(&mut self, conn_id: u64) -> WireMessage {
        self.hub.event(HubMsg::Unregister { conn_id: 1 });
        let (tx, rx) = mpsc::unbounded_channel();
        self.hub.event(HubMsg::Register {
            conn_id,
            role: Role::Extension,
            name: "reconnect".into(),
            client_id: Some("instance".into()),
            tx,
        });
        self.browser = rx;
        recv(&mut self.browser)
    }
}

#[test]
fn global_capacity_is_three_and_busy_windows_do_not_take_slots() {
    let mut f = Fixture::new();
    f.submit(2, "a", 1, None);
    let first = recv(&mut f.browser);
    f.submit(3, "busy", 1, None);
    assert!(f.browser.try_recv().is_err());
    f.submit(2, "b", 2, None);
    let _ = recv(&mut f.browser);
    f.submit(2, "c", 3, None);
    let _ = recv(&mut f.browser);
    f.submit(2, "d", 4, None);
    assert!(f.browser.try_recv().is_err());
    assert_eq!(f.hub.executing.len(), 3);
    f.respond(&first, json!({}));
    let _ = recv(&mut f.browser);
    assert_eq!(f.hub.executing.len(), 3);
}

#[test]
fn tab_only_and_window_requests_share_the_same_physical_lock() {
    let mut f = Fixture::new();
    f.submit(2, "by-window", 7, None);
    let first = recv(&mut f.browser);
    f.request(3, "by-tab", "click", json!({"tab_id":70}));
    f.resolve(7);
    assert!(f.browser.try_recv().is_err());
    f.respond(&first, json!({}));
    let _ = recv(&mut f.browser);
}

#[test]
fn commands_inside_one_task_are_serialized_and_lease_survives_replies() {
    let mut f = Fixture::new();
    f.submit(2, "first", 7, Some("t"));
    let first = recv(&mut f.browser);
    for id in ["second", "third", "fourth"] {
        f.submit(2, id, 7, Some("t"));
    }
    f.submit(3, "other-agent", 7, None);
    assert!(f.browser.try_recv().is_err());
    assert_eq!(f.hub.executing.len(), 1);
    f.respond(&first, json!({"tab_id":70}));
    let second = recv(&mut f.browser);
    assert_eq!(f.hub.executing.len(), 1);
    f.request(2, "end", "task_end", json!({"task_id":"t"}));
    assert!(f.browser.try_recv().is_err());
    f.respond(&second, json!({}));
    let _ = recv(&mut f.browser); // other agent now runs
    assert!(!f.hub.tasks.contains_key("2:t"));
}

#[test]
fn single_command_timeout_keeps_window_and_global_slot_until_actual_reply() {
    let mut f = Fixture::new();
    f.submit(2, "slow", 7, None);
    let first = recv(&mut f.browser);
    f.expire_execution(&first);
    assert_eq!(recv(&mut f.a).success, Some(false));
    f.submit(3, "next", 7, None);
    assert!(f.browser.try_recv().is_err());
    assert_eq!(f.hub.tasks.values().filter(|t| t.started).count(), 1);
    f.respond(&first, json!({}));
    let _ = recv(&mut f.browser);
    assert!(f.a.try_recv().is_err()); // no duplicate late response
}

#[test]
fn client_disconnect_drains_active_task_but_cancels_queued_work() {
    let mut f = Fixture::new();
    f.submit(2, "active", 7, Some("t"));
    let first = recv(&mut f.browser);
    f.submit(2, "queued", 8, None);
    let another = recv(&mut f.browser); // another active task, must drain too
    f.hub.event(HubMsg::Unregister { conn_id: 2 });
    f.submit(3, "next", 7, None);
    assert!(f.browser.try_recv().is_err());
    f.respond(&first, json!({}));
    let _ = recv(&mut f.browser);
    f.respond(&another, json!({}));
}

#[test]
fn expired_queued_request_is_never_executed_or_given_a_lease() {
    let mut f = Fixture::new();
    f.submit(2, "block", 7, None);
    let first = recv(&mut f.browser);
    f.submit(3, "expired", 7, Some("queued"));
    f.hub.tasks.get_mut("3:queued").unwrap().queue[0].deadline =
        Instant::now() - Duration::from_millis(1);
    f.hub.tick();
    assert_eq!(recv(&mut f.b).success, Some(false));
    f.respond(&first, json!({}));
    assert!(f.browser.try_recv().is_err());
    assert!(!f.hub.tasks.contains_key("3:queued"));
}

#[test]
fn late_response_finishes_timed_out_lease_without_needing_another_end() {
    let mut f = Fixture::new();
    f.submit(2, "slow", 7, Some("t"));
    let first = recv(&mut f.browser);
    f.expire_execution(&first);
    f.request(2, "end", "task_end", json!({"task_id":"t"}));
    assert!(f.hub.tasks.contains_key("2:t"));
    f.submit(3, "next", 7, None);
    assert!(f.browser.try_recv().is_err());
    f.respond(&first, json!({}));
    let _ = recv(&mut f.browser);
    assert!(!f.hub.tasks.contains_key("2:t"));
}

#[test]
fn cancellation_while_resolving_prevents_a_late_admission() {
    let mut f = Fixture::new();
    f.request(
        2,
        "pending",
        "run_script",
        json!({"window_id":7,"task_id":"t"}),
    );
    let resolution = recv(&mut f.browser);
    f.request(2, "cancel", "task_cancel", json!({"task_id":"t"}));
    f.respond(
        &resolution,
        json!({"window_ids":[7],"params":{"window_id":7,"task_id":"t"}}),
    );
    assert!(f.hub.tasks.is_empty());
    assert!(f.browser.try_recv().is_err());
}

#[test]
fn reconnect_releases_finished_execution_without_recovering_a_result() {
    let mut f = Fixture::new();
    f.submit(2, "old", 7, Some("t"));
    let first = recv(&mut f.browser);
    f.hub.event(HubMsg::Unregister { conn_id: 1 });
    assert!(f.hub.tasks.contains_key("2:t"));
    let (tx, rx) = mpsc::unbounded_channel();
    f.hub.event(HubMsg::Register {
        conn_id: 4,
        role: Role::Extension,
        name: "reconnect".into(),
        client_id: Some("instance".into()),
        tx,
    });
    f.browser = rx;
    let sync = recv(&mut f.browser);
    assert_eq!(sync.method.as_deref(), Some("_sync_executions"));
    f.hub.event(HubMsg::Forward {
        conn_id: 4,
        msg: WireMessage::ok(
            sync.id.as_deref().unwrap(),
            json!({"executions":[{
                "id":first.id,"state":"finished"
            }]}),
        ),
    });
    assert!(f.hub.tasks.is_empty());
    assert!(f.hub.executing.is_empty());
    let failure = recv(&mut f.a);
    assert_eq!(failure.success, Some(false));
    assert!(failure.result.is_none());
    assert!(
        f.a.try_recv().is_err(),
        "reconnect must not reply a second time"
    );
    f.submit(3, "retry", 7, None);
    let retry = recv(&mut f.browser);
    assert_eq!(retry.method.as_deref(), Some("run_script"));
}

#[test]
fn server_restart_adopts_browser_executions_before_new_admissions() {
    let mut f = Fixture::new();
    f.hub.event(HubMsg::Unregister { conn_id: 1 });
    let (tx, mut rx) = mpsc::unbounded_channel();
    f.hub.event(HubMsg::Register {
        conn_id: 4,
        role: Role::Extension,
        name: "reconnect".into(),
        client_id: Some("instance".into()),
        tx,
    });
    let sync = recv(&mut rx);
    f.hub.event(HubMsg::Forward {
        conn_id: 4,
        msg: WireMessage::ok(
            sync.id.as_deref().unwrap(),
            json!({"executions":[
                {"id":"orphan-a","state":"running","window_ids":[1]},
                {"id":"orphan-b","state":"unknown","window_ids":[2]},
                {"id":"orphan-c","state":"running","window_ids":[3]}
            ]}),
        ),
    });
    assert_eq!(f.hub.tasks.values().filter(|t| t.started).count(), 3);
    assert_eq!(f.hub.executing.len(), 3);
}

#[test]
fn task_cannot_switch_windows_and_other_clients_cannot_end_it() {
    let mut f = Fixture::new();
    f.submit(2, "first", 7, Some("t"));
    let _ = recv(&mut f.browser);
    f.submit(2, "wrong-window", 8, Some("t"));
    assert_eq!(recv(&mut f.a).success, Some(false));
    f.request(3, "foreign-end", "task_end", json!({"task_id":"t"}));
    assert!(f.hub.tasks.contains_key("2:t"));
    assert!(f.browser.try_recv().is_err());
}

#[test]
fn cleanup_reserves_all_affected_windows_atomically() {
    let mut f = Fixture::new();
    f.submit(2, "active", 7, None);
    let first = recv(&mut f.browser);
    f.request(3, "cleanup", "close_auto_tabs", json!({}));
    let resolve = recv(&mut f.browser);
    f.respond(
        &resolve,
        json!({"window_ids":[7,8],"params":{"tab_ids":[70,80]}}),
    );
    assert!(f.browser.try_recv().is_err());
    f.submit(2, "other", 8, None);
    let other = recv(&mut f.browser); // cleanup waiting on 7 must not reserve 8
    f.respond(&first, json!({}));
    assert!(f.browser.try_recv().is_err());
    f.respond(&other, json!({}));
    let cleanup = recv(&mut f.browser);
    assert_eq!(cleanup.method.as_deref(), Some("close_auto_tabs"));
}

#[test]
fn three_timed_out_operations_still_block_a_fourth_window() {
    let mut f = Fixture::new();
    let mut active = Vec::new();
    for window in 1..=3 {
        f.submit(2, &format!("w{window}"), window, None);
        active.push(recv(&mut f.browser));
    }
    for command in &active {
        f.expire_execution(command);
    }
    f.submit(3, "fourth", 4, None);
    assert!(f.browser.try_recv().is_err());
    f.respond(&active[0], json!({}));
    let _ = recv(&mut f.browser);
    assert_eq!(f.hub.tasks.values().filter(|t| t.started).count(), 3);
}

#[test]
fn expired_absolute_deadlines_are_rejected_before_target_resolution() {
    let mut f = Fixture::new();
    f.hub.event(HubMsg::Forward {
        conn_id: 2,
        msg: WireMessage {
            id: Some("expired".into()),
            method: Some("click".into()),
            params: Some(json!({})),
            deadline_ms: Some(1),
            ..WireMessage::default()
        },
    });
    assert_eq!(recv(&mut f.a).success, Some(false));
    assert!(f.browser.try_recv().is_err());
}

#[test]
fn task_begin_returns_context_and_next_step_is_pinned_to_it() {
    let mut f = Fixture::new();
    f.request(2, "begin", "task_begin", json!({"window_id":7}));
    f.resolve(7);
    let response = recv(&mut f.a);
    let task_id = response.result.unwrap()["task_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(f.hub.executing.len(), 0);
    f.request(2, "step", "click", json!({"task_id":task_id}));
    let resolution = recv(&mut f.browser);
    let p = &resolution.params.as_ref().unwrap()["params"];
    assert_eq!(p["window_id"], 7);
    assert_eq!(p["tab_id"], 70);
}

#[test]
fn request_cancellation_removes_queued_work_without_releasing_active_work() {
    let mut f = Fixture::new();
    f.submit(2, "first", 7, None);
    let first = recv(&mut f.browser);
    f.submit(3, "queued", 7, None);
    f.request(
        3,
        "cancel",
        "request_cancel",
        json!({"request_id":"queued"}),
    );
    f.respond(&first, json!({}));
    assert!(f.browser.try_recv().is_err());
    assert!(f.hub.tasks.is_empty());
}

#[test]
fn identical_client_request_ids_do_not_overwrite_each_other() {
    let mut f = Fixture::new();
    f.submit(2, "same", 7, None);
    let first = recv(&mut f.browser);
    f.submit(3, "same", 8, None);
    let second = recv(&mut f.browser);
    assert_ne!(first.id, second.id);
    f.respond(&second, json!({"owner":"b"}));
    f.respond(&first, json!({"owner":"a"}));
    assert_eq!(recv(&mut f.a).result.unwrap()["owner"], "a");
    assert_eq!(recv(&mut f.b).result.unwrap()["owner"], "b");
}

#[test]
fn completion_arriving_before_a_running_sync_snapshot_cannot_create_a_ghost() {
    let mut f = Fixture::new();
    f.hub.event(HubMsg::Unregister { conn_id: 1 });
    let (tx, mut rx) = mpsc::unbounded_channel();
    f.hub.event(HubMsg::Register {
        conn_id: 4,
        role: Role::Extension,
        name: "reconnect".into(),
        client_id: Some("instance".into()),
        tx,
    });
    let sync = recv(&mut rx);
    f.hub.event(HubMsg::Forward {
        conn_id: 4,
        msg: WireMessage::ok("already-completed", json!({})),
    });
    f.hub.event(HubMsg::Forward {
        conn_id: 4,
        msg: WireMessage::ok(
            sync.id.as_deref().unwrap(),
            json!({"executions":[
                {"id":"already-completed","state":"running","window_ids":[7]}
            ]}),
        ),
    });
    assert!(f.hub.tasks.is_empty());
    assert!(f.hub.executing.is_empty());
}

#[test]
fn default_window_creation_also_waits_for_global_capacity() {
    let mut f = Fixture::new();
    let mut active = Vec::new();
    for window in 1..=3 {
        f.submit(2, &format!("w{window}"), window, None);
        active.push(recv(&mut f.browser));
    }
    f.request(3, "needs-window", "click", json!({"task_id":"new-task"}));
    let resolution = recv(&mut f.browser);
    f.respond(
        &resolution,
        json!({"window_ids":[],"needs_default_window":true,"params":{"task_id":"new-task"}}),
    );
    assert!(f.browser.try_recv().is_err());
    f.respond(&active[0], json!({}));
    let setup = recv(&mut f.browser);
    assert_eq!(setup.method.as_deref(), Some("_ensure_default_window"));
    f.respond(&setup, json!({"window_id":8,"tab_id":80}));
    f.resolve(8);
    let actual = recv(&mut f.browser);
    assert_eq!(actual.method.as_deref(), Some("click"));
    assert_ne!(actual.id, setup.id);
    assert_eq!(f.hub.executing.len(), 3);
}

#[test]
fn window_task_snapshot_splits_running_and_pending_for_one_window() {
    let mut f = Fixture::new();
    f.submit(2, "run", 7, Some("lease"));
    let _running = recv(&mut f.browser);
    f.submit(2, "next", 7, Some("lease"));
    assert!(
        f.browser.try_recv().is_err(),
        "follow-up stays behind the inflight command"
    );
    f.submit(3, "wait", 7, None);
    assert!(
        f.browser.try_recv().is_err(),
        "a second task waits for the busy window"
    );
    f.submit(2, "other", 8, None);
    let _other = recv(&mut f.browser);

    let here = f.window_tasks(7);
    assert_eq!(here["window_id"], 7);
    assert_eq!(here["running"].as_array().unwrap().len(), 1);
    assert_eq!(here["pending"].as_array().unwrap().len(), 1);
    let running = &here["running"][0];
    assert_eq!(running["state"].as_str(), Some("running"));
    assert_eq!(running["task_id"].as_str(), Some("lease"));
    assert_eq!(running["client_id"].as_str(), Some("mcp-a"));
    assert_eq!(running["inflight"]["id"].as_str(), Some("run"));
    assert_eq!(running["inflight"]["method"].as_str(), Some("run_script"));
    assert!(running["inflight"]["detail"].is_null());
    assert_eq!(running["queued"][0]["id"].as_str(), Some("next"));
    let pending = &here["pending"][0];
    assert_eq!(pending["state"].as_str(), Some("queued"));
    assert!(pending["task_id"].is_null());
    assert_eq!(pending["client_id"].as_str(), Some("mcp-b"));
    assert!(pending["inflight"].is_null());
    assert_eq!(pending["queued"][0]["id"].as_str(), Some("wait"));

    let elsewhere = f.window_tasks(8);
    assert_eq!(elsewhere["running"].as_array().unwrap().len(), 1);
    assert_eq!(
        elsewhere["running"][0]["inflight"]["id"].as_str(),
        Some("other")
    );
    assert!(elsewhere["pending"].as_array().unwrap().is_empty());
    let empty = f.window_tasks(99);
    assert!(empty["running"].as_array().unwrap().is_empty());
    assert!(empty["pending"].as_array().unwrap().is_empty());
}

#[test]
fn agent_tab_cleanup_frees_only_closed_slots_before_admission() {
    let mut f = Fixture::new();
    let tabs: Vec<_> = (70..80)
        .map(|id| json!({"tab_id":id,"window_id":7}))
        .collect();
    f.hub
        .reconcile_inventory(&json!({"windows":[7],"tabs":tabs}));
    f.request(2, "cleanup", "close_auto_tabs", json!({"owner":"mcp-a"}));
    let resolve = recv(&mut f.browser);
    f.respond(
        &resolve,
        json!({"window_ids":[7],"params":{"owner":"mcp-a","_tabs":[
            {"tab_id":70,"window_id":7},{"tab_id":71,"window_id":7}
        ]}}),
    );
    let cleanup = recv(&mut f.browser);
    assert_eq!(f.hub.tracked_tabs.len(), 10);
    f.respond(&cleanup, json!({"closed":[70,71]}));
    assert!(recv(&mut f.a).success.unwrap());
    assert_eq!(f.hub.tracked_tabs.len(), 8);
    assert!(!f.hub.tracked_tabs.contains_key(&70));
    assert!(!f.hub.tracked_tabs.contains_key(&71));
    // 空出的名额可直接使用，不应再触发一轮逐出。
    f.request(3, "next", "new_tab", json!({"window_id":7}));
    assert_eq!(
        recv(&mut f.browser).method.as_deref(),
        Some("_resolve_target")
    );
}

#[test]
fn agent_window_cleanup_reclaims_capacity_in_either_event_order() {
    for notification_first in [false, true] {
        let mut f = Fixture::new();
        f.hub.reconcile_inventory(&json!({"windows":[7,8],"tabs":[
            {"tab_id":70,"window_id":7},{"tab_id":71,"window_id":7},{"tab_id":80,"window_id":8}
        ]}));
        f.request(2, "cleanup", "close_agent_window", json!({"owner":"mcp-a"}));
        let resolve = recv(&mut f.browser);
        f.respond(
            &resolve,
            json!({"window_ids":[7],"params":{"window_id":7,"owner":"mcp-a","_resolved":true}}),
        );
        let cleanup = recv(&mut f.browser);
        let result = json!({"closed":true,"window_id":7});
        for notify in [notification_first, !notification_first] {
            if notify {
                f.request(1, "removed", "_window_removed", json!({"window_id":7}));
            } else {
                f.respond(&cleanup, result.clone());
            }
            assert_eq!(f.hub.tracked_windows.len(), 1);
            assert!(f.hub.tracked_windows.contains_key(&8));
            assert_eq!(f.hub.tracked_tabs.len(), 1);
            assert!(f.hub.tracked_tabs.contains_key(&80));
        }
        assert_eq!(recv(&mut f.a).result, Some(result));
        assert!(f.a.try_recv().is_err());
        assert!(f.hub.tasks.is_empty());
    }
}

#[test]
fn requests_targeting_non_bridge_windows_are_rejected() {
    let mut f = Fixture::new();
    // 未先对账登记窗口 7：解析命中用户窗口 → 强制拦截
    f.request(2, "r1", "run_script", json!({}));
    let resolve = recv(&mut f.browser);
    assert_eq!(resolve.method.as_deref(), Some("_resolve_target"));
    let mut params = resolve.params.as_ref().unwrap()["params"].clone();
    params["window_id"] = json!(7);
    if params["tab_id"].is_null() {
        params["tab_id"] = json!(70);
    }
    f.respond(&resolve, json!({"window_ids":[7],"params":params}));
    let reply = recv(&mut f.a);
    assert_eq!(reply.success, Some(false));
    assert!(reply
        .error
        .as_deref()
        .unwrap()
        .contains("bridge may only operate on windows it created"));
    // 对账登记后同一窗口放行
    f.track(7);
    f.request(2, "r2", "run_script", json!({}));
    let resolve = recv(&mut f.browser);
    f.respond(
        &resolve,
        json!({"window_ids":[7],"params":{"tab_id":70,"window_id":7}}),
    );
    let admitted = recv(&mut f.browser);
    assert_eq!(admitted.method.as_deref(), Some("run_script"));
}

#[test]
fn new_tab_admission_evicts_five_oldest_tracked_tabs() {
    let mut f = Fixture::new();
    // 登记 10 个自建 tab（窗口 9），last_used 随 tab_id 递增变旧：105..=109 最旧
    let tabs: Vec<Value> = (100..110)
        .map(|t| json!({"tab_id": t, "window_id": 9}))
        .collect();
    f.hub.event(HubMsg::Forward {
        conn_id: 1,
        msg: WireMessage {
            id: None,
            method: Some("_bridge_inventory".into()),
            params: Some(json!({"windows": [9], "tabs": tabs})),
            ..WireMessage::default()
        },
    });
    let base = Instant::now();
    for (&tab_id, entry) in f.hub.tracked_tabs.iter_mut() {
        entry.1 = base - Duration::from_millis((tab_id - 100) as u64);
    }

    f.request(2, "nt", "new_tab", json!({}));
    // 放行前先直发 5 个 close_tab（无 _window_ids）；收到扩展确认后才移出 tracked_tabs
    let mut close_msgs = Vec::new();
    let mut evicted = Vec::new();
    for _ in 0..5 {
        let close = recv(&mut f.browser);
        assert_eq!(close.method.as_deref(), Some("close_tab"));
        assert!(close.params.as_ref().unwrap()["_window_ids"].is_null());
        evicted.push(close.params.as_ref().unwrap()["tab_id"].as_i64().unwrap());
        close_msgs.push(close);
    }
    evicted.sort();
    assert_eq!(evicted, vec![105, 106, 107, 108, 109]);
    assert_eq!(f.hub.tracked_tabs.len(), 10);
    assert_eq!(f.hub.pending_evict_tabs.len(), 5);
    for (msg, tab_id) in close_msgs.iter().zip(
        close_msgs
            .iter()
            .map(|m| m.params.as_ref().unwrap()["tab_id"].as_i64().unwrap())
            .collect::<Vec<_>>(),
    ) {
        f.respond(msg, json!({"closed": true, "tab_id": tab_id}));
    }
    assert_eq!(f.hub.tracked_tabs.len(), 5);
    assert!(f.hub.pending_evict_tabs.is_empty());
    // 之后 new_tab 正常解析放行
    let resolve = recv(&mut f.browser);
    assert_eq!(resolve.method.as_deref(), Some("_resolve_target"));
    f.respond(&resolve, json!({"window_ids":[9],"params":{"window_id":9}}));
    let admitted = recv(&mut f.browser);
    assert_eq!(admitted.method.as_deref(), Some("new_tab"));
}

#[test]
fn new_window_admission_evicts_three_oldest_tracked_windows() {
    let mut f = Fixture::new();
    let windows: Vec<i64> = (0..5).map(|i| 50 + i).collect();
    let tabs: Vec<Value> = windows
        .iter()
        .map(|w| json!({"tab_id": w * 10, "window_id": w}))
        .collect();
    f.hub.event(HubMsg::Forward {
        conn_id: 1,
        msg: WireMessage {
            id: None,
            method: Some("_bridge_inventory".into()),
            params: Some(json!({"windows": windows, "tabs": tabs})),
            ..WireMessage::default()
        },
    });
    let base = Instant::now();
    for (&window_id, last_used) in f.hub.tracked_windows.iter_mut() {
        // 50 最旧、54 最新
        *last_used = base - Duration::from_millis((60 - window_id) as u64);
    }

    f.request(2, "nw", "new_window", json!({}));
    // 窗口队列满 5：先直发 3 个 close_window，逐出最旧的 50/51/52；确认关闭后才回收
    let mut close_msgs = Vec::new();
    let mut evicted = Vec::new();
    for _ in 0..3 {
        let close = recv(&mut f.browser);
        assert_eq!(close.method.as_deref(), Some("close_window"));
        evicted.push(
            close.params.as_ref().unwrap()["window_id"]
                .as_i64()
                .unwrap(),
        );
        close_msgs.push(close);
    }
    evicted.sort();
    assert_eq!(evicted, vec![50, 51, 52]);
    assert_eq!(f.hub.tracked_windows.len(), 5);
    assert_eq!(f.hub.pending_evict_windows.len(), 3);
    for msg in &close_msgs {
        let wid = msg.params.as_ref().unwrap()["window_id"].as_i64().unwrap();
        f.respond(msg, json!({"closed": true, "window_id": wid}));
    }
    assert_eq!(f.hub.tracked_windows.len(), 2);
    assert!(f.hub.pending_evict_windows.is_empty());
    // 被逐出窗口的标签页记录级联移除
    assert!(!f.hub.tracked_tabs.contains_key(&500));
    assert!(!f.hub.tracked_tabs.contains_key(&520));
    assert!(f.hub.tracked_tabs.contains_key(&530));
    // 之后 new_window 正常解析放行（new_window 解析豁免窗口范围，直接执行）
    let resolve = recv(&mut f.browser);
    assert_eq!(resolve.method.as_deref(), Some("_resolve_target"));
    f.respond(&resolve, json!({"window_ids":[],"params":{}}));
    let admitted = recv(&mut f.browser);
    assert_eq!(admitted.method.as_deref(), Some("new_window"));
    // 执行成功后新窗口 60 登记为 bridge 自建
    f.respond(
        &admitted,
        json!({"window_id":60,"tab_id":600,"focused":false}),
    );
    assert!(f.hub.tracked_windows.contains_key(&60));
    assert!(f.hub.tracked_tabs.contains_key(&600));
}

#[test]
fn window_removed_notification_cascades_tab_records() {
    let mut f = Fixture::new();
    f.hub.event(HubMsg::Forward {
        conn_id: 1,
        msg: WireMessage {
            id: None,
            method: Some("_bridge_inventory".into()),
            params: Some(json!({
                "windows": [9, 8],
                "tabs": [
                    {"tab_id": 60, "window_id": 9},
                    {"tab_id": 61, "window_id": 9},
                    {"tab_id": 80, "window_id": 8},
                ],
            })),
            ..WireMessage::default()
        },
    });
    f.hub.event(HubMsg::Forward {
        conn_id: 1,
        msg: WireMessage {
            id: None,
            method: Some("_window_removed".into()),
            params: Some(json!({"window_id": 9})),
            ..WireMessage::default()
        },
    });
    assert!(!f.hub.tracked_windows.contains_key(&9));
    assert!(f.hub.tracked_windows.contains_key(&8));
    assert!(!f.hub.tracked_tabs.contains_key(&60));
    assert!(!f.hub.tracked_tabs.contains_key(&61));
    assert!(f.hub.tracked_tabs.contains_key(&80));
}

#[test]
fn execution_expired_notification_releases_window_and_capacity() {
    let mut f = Fixture::new();
    f.submit(2, "first", 7, None);
    let command = recv(&mut f.browser);
    let wire = command.id.clone().unwrap();
    f.hub.event(HubMsg::Forward {
        conn_id: 1,
        msg: WireMessage {
            id: None,
            method: Some("_execution_expired".into()),
            params: Some(json!({"id": wire})),
            ..WireMessage::default()
        },
    });
    // 扩展宣告丢失：在途执行按失败完成，额度与窗口锁立即释放
    let failure = recv(&mut f.a);
    assert_eq!(failure.success, Some(false));
    assert!(f.hub.executing.is_empty());
    assert!(f.hub.tasks.is_empty());
    f.submit(2, "second", 7, None);
    assert_eq!(recv(&mut f.browser).method.as_deref(), Some("run_script"));
}

#[test]
fn sync_finished_report_releases_drained_capacity() {
    let mut f = Fixture::new();
    f.submit(2, "first", 7, None);
    let command = recv(&mut f.browser);
    let wire = command.id.clone().unwrap();
    // 客户端超时进入 draining：额度仍被保留，直到拿到完成证明
    f.expire_execution(&command);
    assert_eq!(recv(&mut f.a).success, Some(false));
    assert_eq!(f.hub.executing.len(), 1);
    // 扩展重连后上报 finished（SW 重启恢复的 unknown 条目按此上报）：
    // 释放额度，窗口可立即复用
    let sync = f.reconnect_extension(4);
    f.hub.event(HubMsg::Forward {
        conn_id: 4,
        msg: WireMessage::ok(
            sync.id.as_deref().unwrap(),
            json!({"executions":[{"id":wire,"state":"finished"}]}),
        ),
    });
    assert!(f.hub.executing.is_empty());
    assert!(f.hub.tasks.is_empty());
    f.submit(2, "second", 7, None);
    assert_eq!(recv(&mut f.browser).method.as_deref(), Some("run_script"));
}

#[test]
fn orphan_lease_expiry_fails_open_after_deadline() {
    let mut f = Fixture::new();
    let sync = f.reconnect_extension(4);
    f.hub.event(HubMsg::Forward {
        conn_id: 4,
        msg: WireMessage::ok(
            sync.id.as_deref().unwrap(),
            json!({"executions":[{"id":"orphan-a","state":"running","window_ids":[7]}]}),
        ),
    });
    assert_eq!(f.hub.executing.len(), 1);
    // 租期未到：占用保持
    f.hub.tick();
    assert_eq!(f.hub.executing.len(), 1);
    // 租期到期且始终没有完成证明：fail-open 释放，窗口可复用
    f.hub.executing.get_mut("orphan-a").unwrap().1.deadline =
        Instant::now() - Duration::from_millis(1);
    f.hub.tick();
    assert!(f.hub.executing.is_empty());
    assert!(f.hub.tasks.is_empty());
    f.submit(2, "retry", 7, None);
    assert_eq!(recv(&mut f.browser).method.as_deref(), Some("run_script"));
}

#[test]
fn eviction_close_keeps_record_on_transient_failure_and_retries_later() {
    let mut f = Fixture::new();
    f.track(7);
    assert!(f.hub.tracked_tabs.contains_key(&70));

    f.hub.send_close_tab(70);
    let close1 = recv(&mut f.browser);
    assert_eq!(close1.method.as_deref(), Some("close_tab"));
    assert!(f.hub.tracked_tabs.contains_key(&70));
    assert_eq!(f.hub.pending_evict_tabs.len(), 1);

    // 瞬态失败：释放 pending，保留 tracked_tabs，避免静默脱管
    f.respond_err(&close1, "Tabs cannot be edited right now");
    assert!(f.hub.tracked_tabs.contains_key(&70));
    assert!(f.hub.pending_evict_tabs.is_empty());

    // 补满 10 个 tab（70 最旧），下一次 new_tab 应重试逐出 70
    let mut tabs: Vec<Value> = (100..109)
        .map(|t| json!({"tab_id": t, "window_id": 7}))
        .collect();
    tabs.push(json!({"tab_id": 70, "window_id": 7}));
    f.hub
        .reconcile_inventory(&json!({"windows": [7], "tabs": tabs}));
    let base = Instant::now();
    for (&tab_id, entry) in f.hub.tracked_tabs.iter_mut() {
        entry.1 = if tab_id == 70 {
            base - Duration::from_secs(60)
        } else {
            base - Duration::from_millis((120 - tab_id) as u64)
        };
    }

    f.request(2, "nt", "new_tab", json!({"window_id": 7}));
    let mut close_70 = None;
    for _ in 0..5 {
        let close = recv(&mut f.browser);
        assert_eq!(close.method.as_deref(), Some("close_tab"));
        if close.params.as_ref().unwrap()["tab_id"].as_i64() == Some(70) {
            close_70 = Some(close);
        }
    }
    let close_70 = close_70.expect("tab 70 must be retried");
    assert_eq!(
        recv(&mut f.browser).method.as_deref(),
        Some("_resolve_target")
    );
    // "No tab with id" 视为已不存在，正式移出账本
    f.respond_err(&close_70, "No tab with id: 70.");
    assert!(!f.hub.tracked_tabs.contains_key(&70));

    // 窗口逐出同样只在确认成功后级联回收
    f.hub.send_close_window(7);
    let close_win = recv(&mut f.browser);
    assert_eq!(close_win.method.as_deref(), Some("close_window"));
    assert!(f.hub.tracked_windows.contains_key(&7));
    f.respond_err(&close_win, "temporary window failure");
    assert!(f.hub.tracked_windows.contains_key(&7));
    f.hub.send_close_window(7);
    let close_win2 = recv(&mut f.browser);
    f.respond(&close_win2, json!({"closed": true, "window_id": 7}));
    assert!(!f.hub.tracked_windows.contains_key(&7));
    assert!(f.hub.tracked_tabs.is_empty());
}

#[test]
fn concurrent_new_tabs_account_for_inflight_creates_and_evict_dynamically() {
    let mut f = Fixture::new();
    let tabs: Vec<Value> = (100..114)
        .map(|t| json!({"tab_id": t, "window_id": 9}))
        .collect();
    f.hub
        .reconcile_inventory(&json!({"windows": [9], "tabs": tabs}));
    // 对账 14 个 tab：超过 10 上限 4 个，至少逐出 TAB_EVICT_COUNT (5) 个
    let mut first_batch = Vec::new();
    for _ in 0..5 {
        let close = recv(&mut f.browser);
        assert_eq!(close.method.as_deref(), Some("close_tab"));
        first_batch.push(close);
    }
    assert!(f.browser.try_recv().is_err());
    for msg in &first_batch {
        let tab_id = msg.params.as_ref().unwrap()["tab_id"].as_i64().unwrap();
        f.respond(msg, json!({"closed": true, "tab_id": tab_id}));
    }
    assert_eq!(f.hub.tracked_tabs.len(), 9);

    // 连续并发发起两个 new_tab：第一个计入 in-flight (9+1=10 不逐出)，
    // 第二个计入第一个 in-flight 后预计 11 > 10，应触发 5 个逐出
    f.request(2, "nt1", "new_tab", json!({"window_id": 9}));
    let resolve1 = recv(&mut f.browser);
    assert_eq!(resolve1.method.as_deref(), Some("_resolve_target"));

    f.request(3, "nt2", "new_tab", json!({"window_id": 9}));
    let mut evicted = 0;
    for _ in 0..5 {
        let close = recv(&mut f.browser);
        assert_eq!(close.method.as_deref(), Some("close_tab"));
        evicted += 1;
    }
    assert_eq!(evicted, 5);
    assert_eq!(
        recv(&mut f.browser).method.as_deref(),
        Some("_resolve_target")
    );
}

#[test]
fn tab_created_and_tab_removed_sync_bridge_window_tabs_and_enforce_cap() {
    let mut f = Fixture::new();
    let tabs: Vec<Value> = (100..110)
        .map(|t| json!({"tab_id": t, "window_id": 9}))
        .collect();
    f.hub
        .reconcile_inventory(&json!({"windows": [9], "tabs": tabs}));
    assert_eq!(f.hub.tracked_tabs.len(), 10);
    assert!(f.browser.try_recv().is_err());

    // 非 bridge 窗口（99）的 _tab_created 被忽略
    f.hub.event(HubMsg::Forward {
        conn_id: 1,
        msg: WireMessage {
            id: None,
            method: Some("_tab_created".into()),
            params: Some(json!({"tab_id": 999, "window_id": 99})),
            ..WireMessage::default()
        },
    });
    assert!(!f.hub.tracked_tabs.contains_key(&999));
    assert!(f.browser.try_recv().is_err());

    // bridge 窗口（9）内新增第 11 个 tab：入账并立刻触发逐出
    f.hub.event(HubMsg::Forward {
        conn_id: 1,
        msg: WireMessage {
            id: None,
            method: Some("_tab_created".into()),
            params: Some(json!({"tab_id": 120, "window_id": 9})),
            ..WireMessage::default()
        },
    });
    assert!(f.hub.tracked_tabs.contains_key(&120));
    assert_eq!(f.hub.tracked_tabs.len(), 11);
    for _ in 0..5 {
        assert_eq!(recv(&mut f.browser).method.as_deref(), Some("close_tab"));
    }

    // _tab_removed 实时回收记录
    f.hub.event(HubMsg::Forward {
        conn_id: 1,
        msg: WireMessage {
            id: None,
            method: Some("_tab_removed".into()),
            params: Some(json!({"tab_id": 120, "window_id": 9})),
            ..WireMessage::default()
        },
    });
    assert!(!f.hub.tracked_tabs.contains_key(&120));
}

#[test]
fn reconcile_inventory_evicts_when_restored_tabs_exceed_cap() {
    let mut f = Fixture::new();
    let tabs_10: Vec<Value> = (100..110)
        .map(|t| json!({"tab_id": t, "window_id": 9}))
        .collect();
    f.hub
        .reconcile_inventory(&json!({"windows": [9], "tabs": tabs_10}));
    assert_eq!(f.hub.tracked_tabs.len(), 10);
    assert!(f.browser.try_recv().is_err());

    let tabs_13: Vec<Value> = (100..113)
        .map(|t| json!({"tab_id": t, "window_id": 9}))
        .collect();
    f.hub
        .reconcile_inventory(&json!({"windows": [9], "tabs": tabs_13}));
    assert_eq!(f.hub.tracked_tabs.len(), 13);
    for _ in 0..5 {
        assert_eq!(recv(&mut f.browser).method.as_deref(), Some("close_tab"));
    }
    assert!(f.browser.try_recv().is_err());
}

#[test]
fn eviction_timeout_releases_pending_slot_for_retry() {
    let mut f = Fixture::new();
    f.track(7);
    f.hub.send_close_tab(70);
    let _close = recv(&mut f.browser);
    let wire = f.hub.pending_evict_tabs.keys().next().unwrap().clone();
    f.hub.pending_evict_tabs.get_mut(&wire).unwrap().1 =
        Instant::now() - EVICT_TIMEOUT - Duration::from_secs(1);
    f.hub.tick();
    assert!(f.hub.pending_evict_tabs.is_empty());
    assert!(f.hub.tracked_tabs.contains_key(&70));
}

#[test]
fn idle_tick_evicts_stale_tabs_but_spares_fresh_and_busy_windows() {
    let mut f = Fixture::new();
    // 一次对账登记两个窗口：7 将被任务占用，8 自由
    let tabs: Vec<Value> = [(701, 7), (801, 8), (802, 8), (803, 8)]
        .iter()
        .map(|(tab_id, window_id)| json!({"tab_id": tab_id, "window_id": window_id}))
        .collect();
    f.hub
        .reconcile_inventory(&json!({"windows": [7, 8], "tabs": tabs}));

    // 窗口 7 上起一个运行中任务（不回包，保持 started + inflight）
    f.request(
        2,
        "run",
        "run_script",
        json!({"window_id": 7, "task_id": "lease"}),
    );
    let resolve = recv(&mut f.browser);
    assert_eq!(resolve.method.as_deref(), Some("_resolve_target"));
    let mut params = resolve.params.as_ref().unwrap()["params"].clone();
    params["window_id"] = json!(7);
    params["tab_id"] = json!(701);
    f.respond(&resolve, json!({"window_ids":[7],"params":params}));
    let cmd = recv(&mut f.browser);
    assert_eq!(cmd.method.as_deref(), Some("run_script"));

    // 701/801/802 全部置为空闲超时（701 故意过期，验证窗口锁保护而非新鲜度救它），803 保持新鲜
    let stale = Instant::now() - TAB_IDLE_TIMEOUT - Duration::from_secs(1);
    for tab_id in [701, 801, 802] {
        f.hub.tracked_tabs.get_mut(&tab_id).unwrap().1 = stale;
    }

    f.hub.tick();
    let mut close_msgs = Vec::new();
    for _ in 0..2 {
        let close = recv(&mut f.browser);
        assert_eq!(close.method.as_deref(), Some("close_tab"));
        close_msgs.push(close);
    }
    let mut evicted: Vec<_> = close_msgs
        .iter()
        .map(|m| m.params.as_ref().unwrap()["tab_id"].as_i64().unwrap())
        .collect();
    evicted.sort();
    assert_eq!(evicted, vec![801, 802]);
    assert!(f.browser.try_recv().is_err());
    assert!(f.hub.tracked_tabs.contains_key(&701));
    assert!(f.hub.tracked_tabs.contains_key(&803));

    // 确认关闭后移出账本
    for msg in &close_msgs {
        let tab_id = msg.params.as_ref().unwrap()["tab_id"].as_i64().unwrap();
        f.respond(msg, json!({"closed": true, "tab_id": tab_id}));
    }
    assert!(!f.hub.tracked_tabs.contains_key(&801));
    assert!(!f.hub.tracked_tabs.contains_key(&802));

    // 30s 节流：803 变过期后立刻 tick 不重扫
    f.hub.tracked_tabs.get_mut(&803).unwrap().1 = stale;
    f.hub.tick();
    assert!(f.browser.try_recv().is_err());

    // 到期后下一轮补逐
    f.hub.idle_sweep_last = Instant::now() - IDLE_SWEEP_INTERVAL;
    f.hub.tick();
    let close = recv(&mut f.browser);
    assert_eq!(close.method.as_deref(), Some("close_tab"));
    assert_eq!(close.params.as_ref().unwrap()["tab_id"].as_i64(), Some(803));
    f.respond(&close, json!({"closed": true, "tab_id": 803}));
    assert!(!f.hub.tracked_tabs.contains_key(&803));
    assert!(f.hub.tracked_tabs.contains_key(&701));
}

#[test]
fn idle_sweep_is_throttled_and_skipped_while_syncing() {
    let mut f = Fixture::new();
    let tabs: Vec<Value> = (901..903)
        .map(|t| json!({"tab_id": t, "window_id": 9}))
        .collect();
    f.hub
        .reconcile_inventory(&json!({"windows": [9], "tabs": tabs}));
    let stale = Instant::now() - TAB_IDLE_TIMEOUT - Duration::from_secs(1);
    f.hub.tracked_tabs.get_mut(&901).unwrap().1 = stale;
    f.hub.tracked_tabs.get_mut(&902).unwrap().1 = stale;

    // 首轮扫描：立即逐出两个过期 tab
    f.hub.tick();
    for _ in 0..2 {
        let close = recv(&mut f.browser);
        assert_eq!(close.method.as_deref(), Some("close_tab"));
        let tab_id = close.params.as_ref().unwrap()["tab_id"].as_i64().unwrap();
        f.respond(&close, json!({"closed": true, "tab_id": tab_id}));
    }
    assert!(f.browser.try_recv().is_err());

    // 新增一个过期 tab：30s 节流内不重扫
    f.hub.event(HubMsg::Forward {
        conn_id: 1,
        msg: WireMessage {
            id: None,
            method: Some("_tab_created".into()),
            params: Some(json!({"tab_id": 903, "window_id": 9})),
            ..WireMessage::default()
        },
    });
    f.hub.tracked_tabs.get_mut(&903).unwrap().1 = stale;
    f.hub.tick();
    assert!(f.browser.try_recv().is_err());

    // 到期但重连同步进行中：跳过扫描
    f.hub.idle_sweep_last = Instant::now() - IDLE_SWEEP_INTERVAL;
    f.hub.sync_id = Some("sync".into());
    f.hub.tick();
    assert!(f.browser.try_recv().is_err());

    // sync 结束后恢复扫描
    f.hub.sync_id = None;
    f.hub.tick();
    let close = recv(&mut f.browser);
    assert_eq!(close.method.as_deref(), Some("close_tab"));
    assert_eq!(close.params.as_ref().unwrap()["tab_id"].as_i64(), Some(903));
}

#[test]
fn inventory_reconcile_replaces_stale_records_instead_of_accumulating() {
    let mut f = Fixture::new();
    f.track(7);
    assert!(f.hub.tracked_tabs.contains_key(&70));
    f.hub.event(HubMsg::Forward {
        conn_id: 1,
        msg: WireMessage {
            id: None,
            method: Some("_bridge_inventory".into()),
            params: Some(json!({
                "windows": [8],
                "tabs": [{"tab_id": 80, "window_id": 8}],
            })),
            ..WireMessage::default()
        },
    });
    // 全量对账：已失效的窗口/标签页记录被清掉，而不是永久堆积
    assert!(f.hub.tracked_windows.contains_key(&8));
    assert!(!f.hub.tracked_windows.contains_key(&7));
    assert!(f.hub.tracked_tabs.contains_key(&80));
    assert!(!f.hub.tracked_tabs.contains_key(&70));
}

#[test]
fn extension_instance_change_completes_stale_executions_instead_of_rejecting() {
    let mut f = Fixture::new();
    f.submit(2, "first", 7, None);
    let command = recv(&mut f.browser);
    let wire = command.id.clone().unwrap();
    // 扩展重连后该执行被采纳为孤儿（无完成证明，占窗口与全局额度）
    let sync = f.reconnect_extension(4);
    f.respond(
        &sync,
        json!({"executions":[{"id":wire,"state":"running","window_ids":[7]}]}),
    );
    assert_eq!(f.hub.executing.len(), 1);
    // 换实例注册（扩展重载）：旧实例的孤儿按丢失完成，新实例被放行，
    // 而不是被拒绝后陷入无限重连循环
    let (tx, rx) = mpsc::unbounded_channel();
    f.hub.event(HubMsg::Register {
        conn_id: 5,
        role: Role::Extension,
        name: "reloaded".into(),
        client_id: Some("new-instance".into()),
        tx,
    });
    f.browser = rx;
    let sync2 = recv(&mut f.browser);
    assert_eq!(sync2.method.as_deref(), Some("_sync_executions"));
    f.respond(&sync2, json!({"executions":[]}));
    assert!(f.hub.executing.is_empty());
    assert!(f.hub.tasks.is_empty());
    // 等待结果的客户端收到明确错误，而不是一直挂到超时
    let failure = recv(&mut f.a);
    assert_eq!(failure.success, Some(false));
    // 新实例接续调度
    f.request(2, "second", "run_script", json!({"window_id": 7}));
    let resolve = recv(&mut f.browser);
    assert_eq!(resolve.method.as_deref(), Some("_resolve_target"));
    f.track(7);
    f.respond(
        &resolve,
        json!({"window_ids":[7],"params":{"tab_id":70,"window_id":7}}),
    );
    assert_eq!(recv(&mut f.browser).method.as_deref(), Some("run_script"));
}
