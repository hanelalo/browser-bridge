//! X 配方共享采集脚本（x_collect.js）的加载器：占位符注入参数。

use std::time::Duration;

const COLLECT_SCRIPT: &str = include_str!("x_collect.js");

/// 生成采集脚本，注入模式 / 条数上限 / 脚本内 deadline（毫秒）。
pub(crate) fn collect_script(mode: &str, limit: usize, max_ms: u64) -> String {
    COLLECT_SCRIPT
        .replace("__MODE__", &format!("\"{mode}\""))
        .replace("__LIMIT__", &limit.to_string())
        .replace("__MAX_MS__", &max_ms.to_string())
}

/// 包一层 run_script 超时：45s 底噪 + 脚本内 deadline，恒大于
/// transport::RESPONSE_TIMEOUT（35s），采集脚本不会被传输层先截断。
pub(crate) fn script_timeout(max_ms: u64) -> Duration {
    Duration::from_millis(45_000 + max_ms)
}

/// 把采集脚本返回的 reason 转成中文错误信息。
pub(crate) fn script_error(prefix: &str, data: &serde_json::Value) -> String {
    let reason = data
        .get("reason")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unknown");
    match reason {
        "login_required" => format!("{prefix}: X 页面未登录或处于验证墙（检测到登录页），确认浏览器内 X 已登录后重试"),
        "tweet_not_found" => format!(
            "{prefix}: 未在详情页定位到目标推文（推文可能已被删除、链接有误或页面未加载完成），可稍后重试"
        ),
        "account_not_found" => format!("{prefix}: X 账号不存在或已更名"),
        "profile_not_loaded" => format!("{prefix}: X 个人主页资料区未加载（网络较慢或触发验证），稍后重试"),
        other => format!("{prefix}: X 页面数据缺失（{other}），稍后重试"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collect_script_injects_all_placeholders() {
        let code = collect_script("search", 20, 20_000);
        assert!(code.contains("const MODE = \"search\";"));
        assert!(code.contains("const LIMIT = 20;"));
        assert!(code.contains("const MAX_MS = 20000;"));
        assert!(!code.contains("__MODE__"));
        assert!(!code.contains("__LIMIT__"));
        assert!(!code.contains("__MAX_MS__"));
    }

    #[test]
    fn script_timeout_exceeds_script_deadline_and_response_timeout() {
        // RESPONSE_TIMEOUT = 35s：任何注入的 deadline 下，外层超时都要更宽
        for ms in [12_000u64, 20_000, 45_000] {
            assert!(script_timeout(ms) > Duration::from_millis(ms));
            assert!(script_timeout(ms) > crate::transport::RESPONSE_TIMEOUT);
        }
    }
}
