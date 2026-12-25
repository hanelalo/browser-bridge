// X(Twitter) 时间线采集脚本（xsearch / xuserinfo / xtweetinfo 共用）。
// 页面时间线是虚拟滚动（滚过的推文会从 DOM 移除），必须边滚边把新推文
// 解析成纯数据收进 Map，不能用"最后一次性抓取"。参照 googletrends.js 的
// deadline + 增量收集结构。
//
// Rust 侧注入参数：__MODE__ / __LIMIT__ / __MAX_MS__。
// 模式：
//   search  — 搜索结果页滚动收集（xsearch）
//   profile — 个人主页 Posts 时间线滚动收集（xuserinfo 的 posts_limit>0）
//   detail  — 详情页：定位主推文（首个 status 链接 == 当前路径）并解析，
//             limit>0 时继续滚动收集回复（xtweetinfo）
//
// 兼容两代 UI：老版有 data-testid（tweet/tweetText），新版灰度已全部移除，
// 退回结构锚点（头像 img alt、/status/ 链接、whitespace-pre-wrap 文本容器、
// 互动按钮 aria-label）。锚点均经 2026-12 实测。
(async () => {
  const MODE = __MODE__;
  const LIMIT = __LIMIT__;
  const MAX_MS = __MAX_MS__;
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
  const clean = (s) => (s || '').replace(/\s+/g, ' ').trim();
  const now = () => Math.round(Date.now() - performance.timeOrigin);
  const startedAt = now();
  const STATUS_PREFIX = 'https://x.com';
  // 规范推文链接：/handle/status/<id>（排除 /photo/1 等变体）
  const STATUS_RE = /^\/[^/]+\/status\/\d+$/;

  // "92M Followers" / "1,234" / "74.6K" → 数值；解析失败返回 null
  const parseCount = (t) => {
    const m = String(t || '')
      .replace(/,/g, '')
      .match(/([\d.]+)\s*([KMB])?/i);
    if (!m) return null;
    const n = parseFloat(m[1]);
    if (Number.isNaN(n)) return null;
    const unit = (m[2] || '').toUpperCase();
    return Math.round(n * (unit === 'K' ? 1e3 : unit === 'M' ? 1e6 : unit === 'B' ? 1e9 : 1));
  };

  // 登录墙：被踢到 /login 或出现登录表单
  const loginRequired = () =>
    location.pathname.startsWith('/login') || !!document.querySelector('input[autocomplete="username"]');

  // 推文一律在 main 里（侧栏用户卡等杂项不在 main），main 缺失时退回全页
  const articles = () => {
    const inMain = document.querySelectorAll('main article');
    return inMain.length ? [...inMain] : [...document.querySelectorAll('article')];
  };

  // 解析单条推文为纯数据；非推文（无规范 status 链接）返回 null。
  // includeQuoted 时附带引用推文（article 内第二个文本容器/第二条 status 链接）。
  const parseTweet = (article, includeQuoted) => {
    if (!article || !article.querySelectorAll) return null;
    const paths = [...article.querySelectorAll('a[href*="/status/"]')]
      .map((a) => a.getAttribute('href') || '')
      .filter((h) => STATUS_RE.test(h));
    if (!paths.length) return null;
    const statusPath = paths[0];
    const statusId = statusPath.split('/')[3];
    const handle = statusPath.split('/')[1] || null;
    // 作者名：与作者同 href 的链接里，文本非空且不以 @ 开头的那个
    let name = null;
    for (const a of article.querySelectorAll(`a[href="/${handle}"]`)) {
      const t = clean(a.innerText);
      if (t && !t.startsWith('@')) {
        name = t;
        break;
      }
    }
    // 正文容器：老 UI tweetText，新 UI 第一个 whitespace-pre-wrap；
    // 引用推文的容器排在其后
    const textEls = [...article.querySelectorAll('[data-testid="tweetText"]')];
    if (!textEls.length) textEls.push(...article.querySelectorAll('div[class*="whitespace-pre-wrap"]'));
    const text = textEls[0] ? textEls[0].innerText : null;
    // 时间：老 UI 有 <time datetime>（绝对），新 UI 只有时间戳链接文本
    //（搜索页相对时间，详情页绝对时间）
    const timeEl = article.querySelector('time');
    // 头像：alt 为 @handle 的图

    const avatarImg = [...article.querySelectorAll('img')].find(
      (i) => (i.getAttribute('alt') || '') === '@' + handle,
    );
    // 媒体图：src 含 /media/（排除头像等 profile_images），去重
    const media = [
      ...new Set(
        [...article.querySelectorAll('img')]
          .map((i) => i.getAttribute('src') || '')
          .filter((s) => s.includes('/media/')),
      ),
    ];
    const out = {
      status_id: statusId,
      url: STATUS_PREFIX + statusPath,
      author: {
        name: name || handle,
        handle,
        avatar: avatarImg ? avatarImg.getAttribute('src') : null,
      },
      time_text: timeEl ? timeEl.getAttribute('datetime') || clean(timeEl.textContent) : null,
      text,
      reply_count: null,
      reply_count_text: null,
      repost_count: null,
      repost_count_text: null,
      like_count: null,
      like_count_text: null,
      bookmark_count: null,
      bookmark_count_text: null,
      media_urls: media,
      promoted: /Promoted|推广|Sponsored/i.test(article.innerText || ''),
      truncated: [...article.querySelectorAll('button')].some((b) =>
        /^(Show more|显示更多)/.test(clean(b.innerText)),
      ),
    };
    // 时间戳链接文本兜底（新版 UI）：规范 status 链接中"时间戳那个"的文本。
    // 用上面的 time_text 逻辑太绕，这里直接重找：与 canonical 链接同 href、文本像时间的链接。
    if (!out.time_text) {
      for (const a of article.querySelectorAll('a[href="' + statusPath + '"]')) {
        const t = clean(a.innerText);
        if (t) {
          out.time_text = t;
          break;
        }
      }
    }
    // 互动数：按钮 aria-label 形如 "0 Replies. Reply" / "1.2K Likes. Like"
    const KEYS = {
      Replies: 'reply',
      reposts: 'repost',
      Likes: 'like',
      Bookmarks: 'bookmark',
      Views: 'view',
    };
    for (const b of article.querySelectorAll('button[aria-label]')) {
      const m = (b.getAttribute('aria-label') || '').match(
        /^\s*(.+?)\s+(Replies|reposts|Likes|Bookmarks|Views)(?=\.)/,
      );
      if (!m) continue;
      const key = KEYS[m[2]] + '_count';
      out[key] = parseCount(m[1]);
      out[key + '_text'] = clean(m[1]);
    }
    if (includeQuoted && (paths[1] || textEls[1])) {
      out.quoted = {
        url: paths[1] ? STATUS_PREFIX + paths[1] : null,
        handle: paths[1] ? paths[1].split('/')[1] : null,
        text: textEls[1] ? textEls[1].innerText : null,
      };
    }
    return out;
  };

  // 滚动一步：优先窗口滚动；窗口不动（自定义滚动容器）时找最大 overflow 容器兜底
  let scroller = null;
  const scrollStep = async () => {
    const beforeY = Math.round(window.scrollY);
    window.scrollBy(0, Math.max(400, Math.round(window.innerHeight * 0.8)));
    await sleep(120);
    if (Math.round(window.scrollY) === beforeY) {
      if (!scroller) {
        let best = null;
        for (const el of document.querySelectorAll('div')) {
          const s = getComputedStyle(el);
          if (
            (s.overflowY === 'auto' || s.overflowY === 'scroll') &&
            el.scrollHeight > el.clientHeight + 100 &&
            (!best || el.scrollHeight > best.scrollHeight)
          ) {
            best = el;
          }
        }
        scroller = best;
      }
      if (scroller) scroller.scrollTop += Math.max(400, Math.round(scroller.clientHeight * 0.8));
    }
    await sleep(230);
  };

  // 把页面上尚未见过的推文收进 items（按 status_id 去重，保持出现顺序）
  const collectOnce = (seen, items, opts) => {
    const excludePath = (opts && opts.excludePath) || null;
    for (const a of articles()) {
      const t = parseTweet(a, false);
      if (!t || !t.status_id) continue;
      if (excludePath && t.url.slice(STATUS_PREFIX.length) === excludePath) continue;
      if (seen.has(t.status_id)) continue;
      seen.add(t.status_id);
      items.push(t);
    }
  };

  // 滚动收集主循环：达到 limit / 连续 8 轮无新增 / 到 deadline 时结束。
  // complete 表示"有明确结束原因"（拿满 limit 或确认到底），deadline 超时中断为 false。
  const scrollCollect = async (seen, items, deadline, opts) => {
    let stagnant = 0;
    let rounds = 0;
    collectOnce(seen, items, opts);
    while (items.length < LIMIT && now() < deadline) {
      await scrollStep();
      rounds++;
      const before = items.length;
      collectOnce(seen, items, opts);
      if (items.length >= LIMIT) {
        return { rounds, complete: true };
      }
      stagnant = items.length === before ? stagnant + 1 : 0;
      if (stagnant >= 8) {
        return { rounds, complete: true };
      }
    }
    return { rounds, complete: items.length >= LIMIT };
  };

  if (MODE === 'detail') {
    // 详情页：主推文在 DOM 中序号不定，用"首个规范 status 链接 == 当前路径"定位；
    // pathname 每轮重读（handle 大小写规范重定向会更新）
    let main = null;
    const mainDeadline = startedAt + Math.min(MAX_MS, 12000);
    while (now() < mainDeadline) {
      if (loginRequired()) return { ok: false, reason: 'login_required' };
      for (const a of articles()) {
        const first = [...a.querySelectorAll('a[href*="/status/"]')]
          .map((x) => x.getAttribute('href') || '')
          .find((h) => STATUS_RE.test(h));
        if (first === location.pathname) {
          main = a;
          break;
        }
      }
      if (main) break;
      await sleep(400);
    }
    if (!main) return { ok: false, reason: 'tweet_not_found' };
    const tweet = parseTweet(main, true);
    const replies = [];
    let rounds = 0;
    let complete = true;
    if (LIMIT > 0) {
      const seen = new Set([tweet.status_id]);
      // 回复收集单独给预算（默认不超过 15s）
      const deadline = now() + Math.min(MAX_MS, 15000);
      const r = await scrollCollect(seen, replies, deadline, {
        excludePath: location.pathname,
      });
      rounds = r.rounds;
      complete = r.complete;
    }
    return { ok: true, tweet, replies, rounds, elapsed_ms: now() - startedAt, complete };
  }

  // search / profile：等首批推文出现（最多 8s，测试可注入更短的 MAX_MS），再滚动收集
  let ready = false;
  const firstDeadline = startedAt + Math.min(MAX_MS, 8000);
  while (now() < firstDeadline) {
    if (loginRequired()) return { ok: false, reason: 'login_required' };
    if (articles().length) {
      ready = true;
      break;
    }
    await sleep(400);
  }
  const seen = new Set();
  const items = [];
  let rounds = 0;
  let complete = false;
  if (ready) {
    const r = await scrollCollect(seen, items, startedAt + MAX_MS, {});
    rounds = r.rounds;
    complete = r.complete;
  }
  return { ok: true, items, rounds, elapsed_ms: now() - startedAt, complete };
})()
