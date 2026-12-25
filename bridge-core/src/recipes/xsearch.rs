//! X(Twitter) 搜索配方：navigate 到搜索结果页后由共享采集脚本
//! （x_collect.js，边滚边收集）提取推文。页面时间线是虚拟滚动，
//! 与 redditsearch 不同，结果不附 target（article 序号滚两步就失效），
//! 每条结果带 url 供后续跳转。

use serde_json::{json, Value};

use super::x_collect::{collect_script, script_error, script_timeout};
use crate::transport::{urlencode, Bridge};

const MAX_LIMIT: usize = 100;
// 脚本内滚动收集 deadline：条数多时给更长的预算
const SEARCH_MAX_MS: u64 = 20_000;
const SEARCH_MAX_MS_LARGE: u64 = 45_000;

/// 规范结果页 tab：top / latest（URL 参数是 f=live，latest 是界面叫法）。
pub(crate) fn normalize_filter(filter: &str) -> Result<String, String> {
    match filter.trim().to_ascii_lowercase().as_str() {
        "top" => Ok("top".into()),
        "live" | "latest" => Ok("live".into()),
        other => Err(format!(
            "unknown filter '{other}' (expected: top / latest / live)"
        )),
    }
}

/// X 搜索：导航到搜索结果页，滚动收集推文。
/// 返回 `{ "tab_id": ..., "results": [...], "complete": bool, "rounds": n }`，
/// tab_id 供后续指令在同一标签页上链式操作。
pub async fn xsearch(
    bridge: &mut Bridge,
    query: &str,
    filter: &str,
    limit: usize,
    tab: Option<i32>,
) -> Result<Value, String> {
    let filter = normalize_filter(filter)?;
    let limit = limit.clamp(1, MAX_LIMIT);
    let url = format!(
        "https://x.com/search?q={}&src=typed_query&f={}",
        urlencode(query),
        filter
    );
    let nav = bridge
        .request("xs1", "navigate", json!({ "url": url, "tab_id": tab }))
        .await?;
    let tab_id = nav.get("tab_id").cloned().unwrap_or(Value::Null);

    let max_ms = if limit > 30 {
        SEARCH_MAX_MS_LARGE
    } else {
        SEARCH_MAX_MS
    };
    let code = collect_script("search", limit, max_ms);
    let resp = bridge
        .request_with_timeout(
            "xs2",
            "run_script",
            json!({ "code": code, "tab_id": tab_id }),
            script_timeout(max_ms),
        )
        .await?;
    let data = resp.get("result").cloned().unwrap_or(Value::Null);
    if data.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(script_error("xsearch", &data));
    }
    let items = data
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut out = json!({
        "tab_id": tab_id,
        "results": items,
        "complete": data.get("complete").and_then(Value::as_bool).unwrap_or(false),
        "rounds": data.get("rounds").cloned().unwrap_or(Value::Null),
    });
    if items.is_empty() {
        out["note"] =
            json!("未采集到推文：可能确实无结果、页面未加载完（可调大 limit 重试）或触发了验证");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_normalization() {
        assert_eq!(normalize_filter("top").unwrap(), "top");
        assert_eq!(normalize_filter("latest").unwrap(), "live");
        assert_eq!(normalize_filter(" LIVE ").unwrap(), "live");
        assert!(normalize_filter("media").is_err());
    }
}
