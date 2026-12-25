// x_collect.js 采集脚本的 DOM 交互回归测试；无浏览器、无网络、无 npm 依赖，
// 仿 oldgoogletrends.test.mjs 用 vm + 手搓假 DOM 跑真实脚本。
import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { runInNewContext } from 'node:vm';

const script = readFileSync(new URL('../src/recipes/x_collect.js', import.meta.url), 'utf8');

const node = (attrs = {}, spec = {}) => ({
  getAttribute: (name) => (Object.hasOwn(attrs, name) ? attrs[name] : null),
  innerText: spec.innerText ?? '',
  textContent: spec.innerText ?? '',
});

// 手搓一条推文 article：新版 UI（无 data-testid）或老版 UI（tweetText + <time>）
function fakeTweet(config) {
  const textDiv = node({}, { innerText: config.text });
  const quotedTextDiv = config.quoted?.text ? node({}, { innerText: config.quoted.text }) : null;
  const avatar = node(
    { alt: '@' + config.handle, src: 'https://pbs.twimg.com/profile_images/x.jpg' },
  );
  const mediaImgs = (config.media || []).map((src) => node({ src }));
  const counts = config.counts || {};
  const buttons = [
    node({ 'aria-label': counts.reply ?? '0 Replies. Reply' }),
    node({ 'aria-label': counts.repost ?? '0 reposts. Repost' }),
    node({ 'aria-label': counts.like ?? '0 Likes. Like' }),
  ];
  if (counts.bookmark) buttons.push(node({ 'aria-label': counts.bookmark }));
  const timeEl = config.oldUi
    ? node({ datetime: '2026-12-21T09:27:00.000Z' }, { innerText: '9:27 AM · Dec 21, 2026' })
    : null;
  // 全部链接集中管理：a[href="..."] 精确选择器按 href 过滤，贴近真实 CSS 匹配
  const links = [
    node({ href: config.status }, { innerText: '2m' }),
    node({ href: '/' + config.handle }, { innerText: config.name }),
    node({ href: '/' + config.handle }, { innerText: '@' + config.handle }),
    ...(config.quoted ? [node({ href: config.quoted.status }, { innerText: '2m' })] : []),
  ];
  return {
    innerText: (config.promoted ? 'Promoted\n' : '') + config.text,
    querySelector(sel) {
      if (sel === 'time') return timeEl;
      return null;
    },
    querySelectorAll(sel) {
      const hrefExact = sel.match(/^a\[href="([^"]+)"\]$/);
      if (hrefExact) {
        return links.filter((l) => l.getAttribute('href') === hrefExact[1]);
      }
      if (sel === 'a[href*="/status/"]') {
        return links.filter((l) => (l.getAttribute('href') || '').includes('/status/'));
      }
      if (sel === '[data-testid="tweetText"]') {
        return config.oldUi ? [textDiv, ...(quotedTextDiv ? [quotedTextDiv] : [])] : [];
      }
      if (sel === 'div[class*="whitespace-pre-wrap"]') {
        return config.oldUi ? [] : [textDiv, ...(quotedTextDiv ? [quotedTextDiv] : [])];
      }
      if (sel === 'img') return [avatar, ...mediaImgs];
      if (sel === 'button[aria-label]' || sel === 'button') return buttons;
      return [];
    },
  };
}

// 跑真实脚本：先像 Rust 侧一样注入占位符，sandbox 注入
// document/window/location/performance，滚动时按需追加推文（模拟虚拟时间线加载）
async function run(config = {}) {
  const state = { articles: config.initial.slice(), step: 0 };
  const sandbox = {
    document: {
      querySelector: (sel) =>
        sel === 'input[autocomplete="username"]' && config.loginWall ? { stub: true } : null,
      querySelectorAll: (sel) => {
        if (sel === 'main article' || sel === 'article') return state.articles;
        if (sel === 'div') return []; // 滚动兜底容器探测：窗口可滚动时不触达
        return [];
      },
    },
    window: {
      scrollY: 0,
      innerHeight: 800,
      scrollBy(_dx, dy) {
        sandbox.window.scrollY += dy;
        state.step++;
        if (config.grow && state.step <= config.grow.steps) {
          for (const article of config.grow.batch) state.articles.push(article);
        }
      },
    },
    location: { pathname: config.pathname || '/search?q=x&f=live' },
    performance: { timeOrigin: 0 },
    setTimeout,
    getComputedStyle: () => ({ overflowY: 'visible' }),
  };
  const code = script
    .replaceAll('__MODE__', JSON.stringify(config.mode || 'search'))
    .replaceAll('__LIMIT__', String(config.limit ?? 20))
    .replaceAll('__MAX_MS__', String(config.maxMs ?? 8000));
  const result = await runInNewContext(code, sandbox);
  return { result: JSON.parse(JSON.stringify(result)), state };
}

const tweet = (status, text, extra = {}) => fakeTweet({ status, text, handle: status.split('/')[1], name: 'N', ...extra });

test('search mode collects incrementally while scrolling (virtualized timeline)', async () => {
  const batch = [tweet('/a/status/3', 'third'), tweet('/a/status/4', 'fourth')];
  const { result } = await run({
    initial: [tweet('/a/status/1', 'first'), tweet('/a/status/2', 'second')],
    grow: { steps: 5, batch },
    // 每次滚动都会把 batch 重新 push —— 用 status 去重后实际只会多两条
  });
  assert.equal(result.ok, true);
  assert.equal(result.items.length, 4, '初始两条 + 滚动新增两条，重复 batch 去重');
  assert.deepEqual(result.items.map((t) => t.status_id), ['1', '2', '3', '4']);
  assert.equal(result.complete, true);
  assert.equal(result.items[0].author.handle, 'a');
  assert.equal(result.items[0].author.name, 'N');
  assert.equal(result.items[0].url, 'https://x.com/a/status/1');
  assert.equal(result.items[0].time_text, '2m');
});

test('parses counts with K/M suffixes and flags promoted + media dedupe', async () => {
  const { result } = await run({
    initial: [
      tweet('/a/status/1', 'rich text', {
        counts: { reply: '1,234 Replies. Reply', repost: '12K reposts. Repost', like: '1.2M Likes. Like', bookmark: '5 Bookmarks. Bookmark' },
        media: ['https://pbs.twimg.com/media/abc.jpg?format=jpg', 'https://pbs.twimg.com/media/abc.jpg?format=jpg'],
        promoted: true,
      }),
    ],
  });
  const t = result.items[0];
  assert.equal(t.reply_count, 1234);
  assert.equal(t.reply_count_text, '1,234');
  assert.equal(t.repost_count, 12000);
  assert.equal(t.like_count, 1200000);
  assert.equal(t.bookmark_count, 5);
  assert.deepEqual(t.media_urls, ['https://pbs.twimg.com/media/abc.jpg?format=jpg']);
  assert.equal(t.promoted, true);
});

test('old UI (data-testid + <time datetime>) keeps working', async () => {
  const { result } = await run({
    initial: [tweet('/old/status/7', 'old ui text', { oldUi: true })],
  });
  const t = result.items[0];
  assert.equal(t.text, 'old ui text');
  assert.equal(t.time_text, '2026-12-21T09:27:00.000Z');
  assert.equal(t.author.handle, 'old');
});

test('stagnant timeline ends cleanly with what it has', async () => {
  const { result } = await run({
    initial: [tweet('/a/status/1', 'only')],
    grow: null,
  });
  assert.equal(result.items.length, 1);
  assert.equal(result.complete, true);
  assert.ok(result.rounds >= 8, '连续 8 轮无新增才停止');
});

test('empty search results are ok:true with empty items', async () => {
  const { result } = await run({ initial: [], maxMs: 1500 });
  assert.equal(result.ok, true);
  assert.deepEqual(result.items, []);
  assert.equal(result.complete, false);
});

test('login wall is a typed failure, not empty data', async () => {
  const { result } = await run({ initial: [], loginWall: true });
  assert.equal(result.ok, false);
  assert.equal(result.reason, 'login_required');
});

test('detail mode locates main tweet by path, extracts quoted tweet, collects replies', async () => {
  const { result } = await run({
    mode: 'detail',
    pathname: '/b/status/9',
    limit: 2,
    maxMs: 8000,
    initial: [
      // 主推文在 DOM 中序号不定：夹在两条回复中间，靠"首个 status 链接 == pathname"定位
      tweet('/r/status/31', 'reply one'),
      tweet('/b/status/9', 'main text', {
        quoted: { status: '/q/status/55', text: 'quoted text' },
        counts: { like: '9 Likes. Like' },
      }),
      tweet('/r/status/32', 'reply two'),
    ],
  });
  assert.equal(result.ok, true);
  assert.equal(result.tweet.status_id, '9');
  assert.equal(result.tweet.text, 'main text');
  assert.equal(result.tweet.quoted.url, 'https://x.com/q/status/55');
  assert.equal(result.tweet.quoted.handle, 'q');
  assert.equal(result.tweet.quoted.text, 'quoted text');
  assert.equal(result.replies.length, 2, '主推文不进回复列表');
  assert.deepEqual(result.replies.map((t) => t.status_id), ['31', '32']);
});

test('detail mode without matching tweet is a typed failure', async () => {
  const { result } = await run({
    mode: 'detail',
    pathname: '/b/status/404',
    maxMs: 1500,
    initial: [tweet('/r/status/31', 'reply only')],
  });
  assert.equal(result.ok, false);
  assert.equal(result.reason, 'tweet_not_found');
});
