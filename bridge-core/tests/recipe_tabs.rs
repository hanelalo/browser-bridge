use bridge_core::recipes::{
    googlesearch::googlesearch, googletrends::googletrends_compare,
    oldgoogletrends::oldgoogletrends, xsearch::xsearch, xtweetinfo::xtweetinfo,
    xuserinfo::xuserinfo,
};
use bridge_core::transport::Bridge;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio_tungstenite::{accept_async, tungstenite::Message};

#[tokio::test]
async fn recipes_keep_tabs_on_success_failure_and_retry() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    // 逐条核对发往 server 的请求，确保每次采集后只结束租约，重试时直接开新页。
    let server = async {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        let hello = ws.next().await.unwrap().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(hello.to_text().unwrap()).unwrap()["type"],
            "hello"
        );
        for (method, result) in [
            ("navigate", json!({"tab_id": 1})),
            ("scrape", json!({"items": []})),
            ("task_end", json!({})),
            ("new_tab", json!({"tab_id": 2})),
            ("run_script", json!({"result": true})),
            ("run_script", json!({"result": {"error": "需要验证"}})),
            ("task_end", json!({})),
            ("new_tab", json!({"tab_id": 3})),
            ("run_script", json!({"result": true})),
            ("run_script", json!({"result": {"error": "图表未加载"}})),
            ("new_tab", json!({"tab_id": 4})),
            ("run_script", json!({"result": true})),
            ("run_script", json!({"result": {"series": []}})),
            ("task_end", json!({})),
        ] {
            let msg = ws.next().await.unwrap().unwrap();
            let req: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
            assert_eq!(req["method"], method);
            let reply = json!({"id": req["id"], "success": true, "result": result});
            ws.send(Message::text(reply.to_string())).await.unwrap();
        }
    };
    let client = async {
        let bridge = Bridge::connect_no_spawn(&url, "test").await.unwrap();
        let mut search = bridge.start_task(None);
        assert_eq!(
            googlesearch(&mut search, "coffee", None).await.unwrap()["tab_id"],
            1
        );
        search.finish_task().await.unwrap();

        let mut legacy = bridge.start_task(None);
        assert_eq!(
            oldgoogletrends(&mut legacy, "coffee", "", "")
                .await
                .unwrap_err(),
            "oldgoogletrends: 需要验证"
        );
        legacy.finish_task().await.unwrap();

        let mut compare = bridge.start_task(None);
        let terms = ["coffee".into(), "tea".into()];
        let result = googletrends_compare(&mut compare, &terms, "", "")
            .await
            .unwrap();
        assert_eq!(result["tab_id"], 4);
        compare.finish_task().await.unwrap();
    };
    tokio::join!(server, client);
}

// X 三件套：navigate → run_script（xuserinfo 带 posts 时两条）→ task_end，
// 登录墙报错同样只结束租约、保留标签页。
#[tokio::test]
async fn x_recipes_keep_tab_and_end_lease() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let server = async {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        let hello = ws.next().await.unwrap().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(hello.to_text().unwrap()).unwrap()["type"],
            "hello"
        );
        for (method, result) in [
            // xsearch 成功
            ("navigate", json!({"tab_id": 1})),
            (
                "run_script",
                json!({"result": {"ok": true, "items": [{"status_id": "1", "url": "https://x.com/a/status/1", "author": {"name": "A", "handle": "a"}, "time_text": "2m", "text": "hi"}], "rounds": 3, "complete": true}}),
            ),
            ("task_end", json!({})),
            // xsearch 登录墙
            ("navigate", json!({"tab_id": 2})),
            (
                "run_script",
                json!({"result": {"ok": false, "reason": "login_required"}}),
            ),
            ("task_end", json!({})),
            // xuserinfo 带 posts：头部脚本 + 收集脚本
            ("navigate", json!({"tab_id": 3})),
            (
                "run_script",
                json!({"result": {"ok": true, "user": {"handle": "NASA", "followers_count": 92000000}, "header_raw": "NASA\n@NASA"}}),
            ),
            (
                "run_script",
                json!({"result": {"ok": true, "items": [], "rounds": 1, "complete": true}}),
            ),
            ("task_end", json!({})),
            // xtweetinfo 带 replies
            ("navigate", json!({"tab_id": 4})),
            (
                "run_script",
                json!({"result": {"ok": true, "tweet": {"status_id": "9", "url": "https://x.com/b/status/9", "time_text": "9:27 AM · Dec 21, 2026"}, "replies": [], "rounds": 2, "complete": true}}),
            ),
            ("task_end", json!({})),
        ] {
            let msg = ws.next().await.unwrap().unwrap();
            let req: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
            assert_eq!(req["method"], method);
            let reply = json!({"id": req["id"], "success": true, "result": result});
            ws.send(Message::text(reply.to_string())).await.unwrap();
        }
    };
    let client = async {
        let bridge = Bridge::connect_no_spawn(&url, "test").await.unwrap();

        let mut s = bridge.start_task(None);
        let out = xsearch(&mut s, "coffee", "latest", 5, None).await.unwrap();
        assert_eq!(out["tab_id"], 1);
        assert_eq!(out["results"][0]["status_id"], "1");
        assert_eq!(out["complete"], true);
        s.finish_task().await.unwrap();

        let mut s = bridge.start_task(None);
        let err = xsearch(&mut s, "coffee", "top", 5, None).await.unwrap_err();
        assert!(err.contains("登录"), "unexpected: {err}");
        s.finish_task().await.unwrap();

        let mut s = bridge.start_task(None);
        let out = xuserinfo(&mut s, "@NASA", 10, None).await.unwrap();
        assert_eq!(out["tab_id"], 3);
        assert_eq!(out["user"]["handle"], "NASA");
        assert!(out.get("posts").is_some());
        s.finish_task().await.unwrap();

        let mut s = bridge.start_task(None);
        let out = xtweetinfo(&mut s, "https://x.com/b/status/9/photo/1", 5, None)
            .await
            .unwrap();
        assert_eq!(out["tweet"]["status_id"], "9");
        assert!(out.get("replies").is_some());
        s.finish_task().await.unwrap();
    };
    tokio::join!(server, client);
}
