//! X(Twitter) 用户资料配方：navigate 到 /<handle> 后由内联脚本提取头部
//! 资料；posts_limit > 0 时再用共享采集脚本（x_collect.js）收集最近推文。
//! 新版 UI 已移除 data-testid，头部锚点为 /verified_followers、/following
//! 链接与 whitespace-pre-wrap 文本容器（2026-12 实测）。

use serde_json::{json, Value};

use super::x_collect::{collect_script, script_error, script_timeout};
use crate::transport::Bridge;

const MAX_POSTS: usize = 50;
const PROFILE_MAX_MS: u64 = 12_000;

// 等资料区出现（计数链接）后提取；脚本内自等 12s，避免 navigate 返回时
// SPA 尚未挂载。anchor 链接（verified_followers/following）两代 UI 都在。
const HEADER_SCRIPT: &str = r#"
(async () => {
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
  const clean = (s) => (s || '').replace(/\s+/g, ' ').trim();
  const parseCount = (t) => {
    const m = String(t || '').replace(/,/g, '').match(/([\d.]+)\s*([KMB])?/i);
    if (!m) return null;
    const n = parseFloat(m[1]);
    if (Number.isNaN(n)) return null;
    const unit = (m[2] || '').toUpperCase();
    return Math.round(n * (unit === 'K' ? 1e3 : unit === 'M' ? 1e6 : unit === 'B' ? 1e9 : 1));
  };
  const startedAt = Date.now();
  while (Date.now() - startedAt < 12000) {
    if (location.pathname.startsWith('/login') || document.querySelector('input[autocomplete="username"]')) {
      return { ok: false, reason: 'login_required' };
    }
    const main = document.querySelector('main');
    if (main && /doesn.{0,2}t exist|此账号不存在|No such account/i.test(main.innerText || '')) {
      return { ok: false, reason: 'account_not_found' };
    }
    if (main && main.querySelector('a[href$="/verified_followers"]')) break;
    await sleep(500);
  }
  const main = document.querySelector('main');
  if (!main) return { ok: false, reason: 'profile_not_loaded' };
  const handle = location.pathname.split('/')[1] || null;
  const handleLower = handle ? handle.toLowerCase() : null;
  const followersA = main.querySelector('a[href$="/verified_followers"]');
  if (!followersA) return { ok: false, reason: 'profile_not_loaded' };
  const followingA = main.querySelector('a[href$="/following"]');
  // 规范大小写的 handle：计数链接 href（/NASA/verified_followers）的首段
  //（导航 /nasa 时 pathname 保留输入的小写，页面渲染的是规范大小写）
  const canonicalHandle = (followersA.getAttribute('href') || '').split('/')[1] || handle;
  // 显示名：新版 UI 是 h1（名字不是链接）；老 UI 退回与 handle 同 href 的链接
  let name = null;
  const h1 = main.querySelector('h1');
  if (h1 && clean(h1.innerText)) {
    name = clean(h1.innerText);
  } else if (handleLower) {
    for (const a of main.querySelectorAll('a')) {
      const href = (a.getAttribute('href') || '').toLowerCase();
      const t = clean(a.innerText);
      if (href === '/' + handleLower && t && !t.startsWith('@')) {
        name = t;
        break;
      }
    }
  }
  const bioEl = main.querySelector('div[class*="whitespace-pre-wrap"]');
  const postsMatch = (main.innerText || '').match(/([\d.,]+\s*[KMB]?)\s+posts/i);
  const avatar = [...main.querySelectorAll('img')].find(
    (i) => (i.getAttribute('alt') || '').toLowerCase() === '@' + handleLower,
  );
  const banner = [...main.querySelectorAll('img')]
    .map((i) => i.getAttribute('src') || '')
    .find((s) => s.includes('profile_banners'));
  const website = [...main.querySelectorAll('a')]
    .map((a) => a.getAttribute('href') || '')
    .find((h) => /^https?:\/\//.test(h));
  const joined = (main.innerText || '').match(/Joined ([^\n]{2,40})|加入于 ([^\n]{2,40})/);
  // 头部原文兜底（locale 无关）：tablist 之前的文本，取不到就截前 800 字
  const full = main.innerText || '';
  const tabs = main.querySelector('[role="tablist"]');
  let headerRaw = full.slice(0, 800);
  if (tabs) {
    const idx = full.indexOf(tabs.innerText);
    if (idx > 0) headerRaw = full.slice(0, idx);
  }
  return {
    ok: true,
    user: {
      handle: canonicalHandle,
      name,
      bio: bioEl ? bioEl.innerText : null,
      website: website || null,
      joined_text: joined ? clean(joined[0]) : null,
      following_count: followingA ? parseCount(followingA.innerText) : null,
      following_count_text: followingA ? clean(followingA.innerText) : null,
      followers_count: parseCount(followersA.innerText),
      followers_count_text: clean(followersA.innerText),
      posts_count: postsMatch ? parseCount(postsMatch[1]) : null,
      posts_count_text: postsMatch ? clean(postsMatch[0]) : null,
      avatar: avatar ? avatar.getAttribute('src') : null,
      banner: banner || null,
    },
    header_raw: headerRaw,
  };
})()
"#;

/// 规范 handle：剥掉前导 @，只允许字母数字下划线（1-15 位）。
pub(crate) fn normalize_handle(handle: &str) -> Result<String, String> {
    let h = handle.trim().trim_start_matches('@');
    let valid =
        !h.is_empty() && h.len() <= 15 && h.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if valid {
        Ok(h.to_string())
    } else {
        Err(format!(
            "invalid X handle '{handle}'（期望 @name 或 name，仅字母/数字/下划线，最长 15 位）"
        ))
    }
}

/// X 用户资料：导航到主页，提取资料；posts_limit > 0 时附带最近推文。
/// 返回 `{ "tab_id": ..., "user": {...}, "posts": [...] }`（posts 仅在
/// posts_limit > 0 时出现）。
pub async fn xuserinfo(
    bridge: &mut Bridge,
    handle: &str,
    posts_limit: usize,
    tab: Option<i32>,
) -> Result<Value, String> {
    let handle = normalize_handle(handle)?;
    let url = format!("https://x.com/{handle}");
    let nav = bridge
        .request("xsu1", "navigate", json!({ "url": url, "tab_id": tab }))
        .await?;
    let tab_id = nav.get("tab_id").cloned().unwrap_or(Value::Null);

    let resp = bridge
        .request_with_timeout(
            "xsu2",
            "run_script",
            json!({ "code": HEADER_SCRIPT, "tab_id": tab_id }),
            script_timeout(12_000),
        )
        .await?;
    let data = resp.get("result").cloned().unwrap_or(Value::Null);
    if data.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(script_error("xuserinfo", &data));
    }
    let user = data.get("user").cloned().unwrap_or(Value::Null);
    let mut out = json!({
        "tab_id": tab_id,
        "user": user,
        "header_raw": data.get("header_raw").cloned().unwrap_or(Value::Null),
    });

    let posts_limit = posts_limit.min(MAX_POSTS);
    if posts_limit > 0 {
        let code = collect_script("profile", posts_limit, PROFILE_MAX_MS);
        let resp = bridge
            .request_with_timeout(
                "xsu3",
                "run_script",
                json!({ "code": code, "tab_id": tab_id }),
                script_timeout(PROFILE_MAX_MS),
            )
            .await?;
        let data = resp.get("result").cloned().unwrap_or(Value::Null);
        if data.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err(script_error("xuserinfo", &data));
        }
        out["posts"] = data.get("items").cloned().unwrap_or_else(|| json!([]));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handle_normalization() {
        assert_eq!(normalize_handle("nasa").unwrap(), "nasa");
        assert_eq!(normalize_handle(" @NASA ").unwrap(), "NASA");
        assert!(normalize_handle("").is_err());
        assert!(normalize_handle("bad name").is_err());
        assert!(normalize_handle("01234567890123456").is_err());
    }

    #[test]
    fn header_script_has_no_placeholder_left() {
        assert!(!HEADER_SCRIPT.contains("__"));
    }
}
