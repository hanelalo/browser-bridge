use bridge_core::recipes::{
    googlesearch::googlesearch, googletrends::googletrends_compare,
    oldgoogletrends::oldgoogletrends,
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
