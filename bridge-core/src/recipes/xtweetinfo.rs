//! X(Twitter) 单条推文详情配方：navigate 到 /<handle>/status/<id> 后由共享
//! 采集脚本（x_collect.js detail 模式）定位主推文并解析；replies_limit > 0
//! 时继续滚动收集回复。主推文在 DOM 中序号不定，脚本按"首个 status 链接
//! == 当前路径"定位；详情页时间戳链接文本是绝对时间（新 UI 无 <time>）。

use serde_json::{json, Value};

use super::x_collect::{collect_script, script_error, script_timeout};
use crate::transport::Bridge;

const MAX_REPLIES: usize = 50;
const DETAIL_MAX_MS_NO_REPLIES: u64 = 12_000;
const DETAIL_MAX_MS_WITH_REPLIES: u64 = 15_000;

/// 把推文地址规范成 `/handle/status/<id>`：接受完整 URL（x.com / twitter.com）
/// 或裸路径；查询串、#fragment、/photo/1 等尾缀剥掉。
pub(crate) fn normalize_status_path(input: &str) -> Result<String, String> {
    let s = input.trim();
    // 取域名之后的路径部分
    let path = if let Some(idx) = s.find("x.com/") {
        &s[idx + "x.com".len()..]
    } else if let Some(idx) = s.find("twitter.com/") {
        &s[idx + "twitter.com".len()..]
    } else if s.starts_with('/') {
        s
    } else {
        return Err(format!(
            "无法解析推文地址 '{input}'（期望 /handle/status/<id> 或完整 URL）"
        ));
    };
    // 剥掉查询串与 #fragment，再按 / 切段
    let path = path.split(['?', '#']).next().unwrap_or("");
    let segs: Vec<&str> = path.split('/').filter(|x| !x.is_empty()).collect();
    let valid = segs.len() >= 3
        && segs[1].eq_ignore_ascii_case("status")
        && segs[2].chars().all(|c| c.is_ascii_digit());
    if valid {
        Ok(format!("/{}/status/{}", segs[0], segs[2]))
    } else {
        Err(format!(
            "无法解析推文地址 '{input}'（期望 /handle/status/<id> 或完整 URL）"
        ))
    }
}

/// X 推文详情：导航到详情页，解析主推文；replies_limit > 0 时附带回复。
/// 返回 `{ "tab_id": ..., "tweet": {...}, "replies": [...] }`（replies 仅在
/// replies_limit > 0 时出现）。
pub async fn xtweetinfo(
    bridge: &mut Bridge,
    url: &str,
    replies_limit: usize,
    tab: Option<i32>,
) -> Result<Value, String> {
    let path = normalize_status_path(url)?;
    let full = format!("https://x.com{path}");
    let nav = bridge
        .request("xti1", "navigate", json!({ "url": full, "tab_id": tab }))
        .await?;
    let tab_id = nav.get("tab_id").cloned().unwrap_or(Value::Null);

    let replies_limit = replies_limit.min(MAX_REPLIES);
    let max_ms = if replies_limit > 0 {
        DETAIL_MAX_MS_WITH_REPLIES
    } else {
        DETAIL_MAX_MS_NO_REPLIES
    };
    let code = collect_script("detail", replies_limit, max_ms);
    let resp = bridge
        .request_with_timeout(
            "xti2",
            "run_script",
            json!({ "code": code, "tab_id": tab_id }),
            script_timeout(max_ms),
        )
        .await?;
    let data = resp.get("result").cloned().unwrap_or(Value::Null);
    if data.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(script_error("xtweetinfo", &data));
    }
    let mut out = json!({
        "tab_id": tab_id,
        "tweet": data.get("tweet").cloned().unwrap_or(Value::Null),
        "complete": data.get("complete").and_then(Value::as_bool).unwrap_or(false),
    });
    if replies_limit > 0 {
        out["replies"] = data.get("replies").cloned().unwrap_or_else(|| json!([]));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_path_normalization() {
        assert_eq!(
            normalize_status_path("https://x.com/nasa/status/123").unwrap(),
            "/nasa/status/123"
        );
        assert_eq!(
            normalize_status_path("https://twitter.com/NASA/status/456?x=1#m").unwrap(),
            "/NASA/status/456"
        );
        assert_eq!(
            normalize_status_path("x.com/a/status/789/photo/1").unwrap(),
            "/a/status/789"
        );
        assert_eq!(
            normalize_status_path("/b/status/42").unwrap(),
            "/b/status/42"
        );
        assert_eq!(
            normalize_status_path(" https://x.com/c/STATUS/7 ").unwrap(),
            "/c/status/7"
        );
        assert!(normalize_status_path("/c/retweets/7").is_err());
        assert!(normalize_status_path("https://x.com/only-handle").is_err());
        assert!(normalize_status_path("nonsense").is_err());
    }
}
