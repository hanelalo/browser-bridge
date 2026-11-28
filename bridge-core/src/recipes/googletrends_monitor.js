// 新版 Google Trends 探索页：响应监听采集脚本（配合扩展的 net_monitor 原语）。
//
// 思路：页面自己发的 batchexecute 请求被 MAIN world hook 被动 tee 进环形 buffer，
// 本脚本经 window.postMessage 拉取增量、解析响应体直接拿数据，不再解析 DOM。
// 懒挂载卡片仍是可见性触发（IntersectionObserver），所以滚动兜底动作保留——
// 滚一遍让卡片进过视口、fXqlme 才会发出来；g4kJzf/qrLOJd 随页面加载就发。
//
// 响应格式（2026-11 实测，batchexecute 外层 = `)]}'\n` + 若干段 `长度行\nJSON行`）：
//   fXqlme  热门/上升双榜单：payload 字符串化 JSON = [ [ [查询词, 上升榜, 热门榜] ] ]
//             上升榜行 = [查询文本, 变化%, 交叉引用的热度(不在热门榜为 -1)]
//             热门榜行 = [查询文本, 热度(0-100), 变化%(不在上升榜为 -1)]
//             一包即完整 50 行，无需翻页。
//   g4kJzf  趋势时间线：[[ [查询词, null, null, 参考值, [点, ...]] ]]
//             点 = [未归一值, 热度(0-100), [[开始ts],[结束ts]], false, 1]，ts 为秒级日界
//   qrLOJd  区域榜全量：[[ [查询词, [ [geo_code, 地区名, 热度, false], ...] ]] ]

(async () => {
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
  const now = () => Math.round(performance.now());
  const startedAt = now();
  const diag = {
    fqlme_at: null,
    trend_at: null,
    regions_at: null,
    entries_seen: 0,
    rescrolls: 0,
    elapsed_ms: 0,
    hook: true,
  };

  const fmtChange = (v) => {
    if (typeof v !== 'number' || !Number.isFinite(v)) return null;
    if (v === 0) return '+0%';
    return (v > 0 ? '+' : '') + v + '%';
  };
  const tsToISO = (ts) => {
    const d = new Date(ts * 1000);
    return Number.isFinite(d.getTime())
      ? d.toISOString().slice(0, 10)
      : null;
  };

  // ---------- MAIN world buffer 拉取（增量） ----------
  let lastSeq = 0;
  const pullOnce = () => new Promise((resolve) => {
    const qid = 'q' + Math.random().toString(36).slice(2, 10);
    const timer = setTimeout(() => {
      window.removeEventListener('message', onMsg);
      resolve({ hook: false, seq: lastSeq, entries: [] });
    }, 2000);
    const onMsg = (ev) => {
      const d = ev.data;
      if (!d || d.__bridgeNet !== 'data' || d.queryId !== qid) return;
      clearTimeout(timer);
      window.removeEventListener('message', onMsg);
      resolve(d.payload);
    };
    window.addEventListener('message', onMsg);
    window.postMessage({ __bridgeNet: 'collect', queryId: qid, since: lastSeq, urlRegex: 'batchexecute' }, '*');
  });

  // ---------- batchexecute 外层拆段 ----------
  const parseSegments = (body) => {
    const out = [];
    for (const line of String(body || '').split('\n')) {
      if (!line.startsWith('[[')) continue;
      try { out.push(JSON.parse(line)); } catch { /* 跳过坏段 */ }
    }
    return out;
  };

  const unwrapJson = (s) => { try { return JSON.parse(s); } catch { return null; } };

  // ---------- fXqlme：热门/上升双榜单 ----------
  const parseFqlme = (payload) => {
    const blocks = unwrapJson(payload);
    if (!Array.isArray(blocks)) return null;
    for (const block of blocks) {
      const q = Array.isArray(block) && block.length ? block[0] : null;
      if (!Array.isArray(q) || q.length < 3) continue;
      const risingRows = Array.isArray(q[1]) ? q[1] : [];
      const topRows = Array.isArray(q[2]) ? q[2] : [];
      const rising = risingRows.map((r, i) => ({
        rank: i + 1,
        query: String(r[0] ?? ''),
        change: fmtChange(r[1]),
        interest: typeof r[2] === 'number' && r[2] >= 0 ? r[2] : null,
      })).filter((r) => r.query);
      const top = topRows.map((r, i) => ({
        rank: i + 1,
        query: String(r[0] ?? ''),
        interest: typeof r[1] === 'number' ? r[1] : null,
        change: fmtChange(r[2]),
      })).filter((r) => r.query);
      if (top.length || rising.length) return { top, rising };
    }
    return null;
  };

  // ---------- g4kJzf：趋势时间线 ----------
  const parseTrend = (payload) => {
    const dec = unwrapJson(payload);
    const block = Array.isArray(dec) && Array.isArray(dec[0]) && Array.isArray(dec[0][0]) ? dec[0][0] : null;
    if (!block || block.length < 5 || !Array.isArray(block[4])) return null;
    const points = block[4];
    const trend = points.map((p) => {
      const value = Array.isArray(p) && typeof p[1] === 'number' ? p[1] : null;
      const ts = Array.isArray(p) && Array.isArray(p[2]) && Array.isArray(p[2][0]) ? p[2][0][0] : null;
      return { date: typeof ts === 'number' ? tsToISO(ts) : null, value };
    }).filter((p) => p.value != null);
    return trend.length ? trend : null;
  };

  // ---------- qrLOJd：区域榜全量 ----------
  const parseRegions = (payload) => {
    const dec = unwrapJson(payload);
    const block = Array.isArray(dec) && Array.isArray(dec[0]) && Array.isArray(dec[0][0]) ? dec[0][0] : null;
    if (!block || block.length < 2 || !Array.isArray(block[1])) return null;
    const rows = block[1];
    const regions = rows.map((r, i) => ({
      rank: i + 1,
      region: String(r[1] ?? ''),
      geo_code: typeof r[0] === 'string' ? r[0] : null,
      interest: typeof r[2] === 'number' ? r[2] : null,
    })).filter((r) => r.region);
    return regions.length ? regions : null;
  };

  // ---------- 滚动兜底：懒挂载卡片是可见性触发 ----------
  const triggerScroll = async () => {
    const sc = Array.from(document.querySelectorAll('div')).filter((el) => {
      const cs = getComputedStyle(el);
      return /(auto|scroll)/.test(cs.overflowY) && el.scrollHeight > el.clientHeight + 100;
    }).sort((a, b) => (b.scrollHeight - b.clientHeight) - (a.scrollHeight - a.clientHeight))[0];
    if (!sc) return;
    sc.style.scrollBehavior = 'auto';
    const step = Math.max(300, Math.floor(sc.clientHeight * 0.8));
    const steps = Math.ceil(sc.scrollHeight / step);
    for (let i = 0; i < steps; i++) { sc.scrollTop = (i + 1) * step; await sleep(220); }
    sc.scrollTop = 0;
    diag.rescrolls++;
  };

  // ---------- 主循环 ----------
  let trend = null;
  let top = null;
  let rising = null;
  let regions = null;
  const deadline = startedAt + 35000;
  const reScrollAt = startedAt + 8000; // fXqlme（可见性触发）迟迟不来则再滚一次

  while (now() < deadline && !(trend && top && regions)) {
    const payload = await pullOnce();
    if (!payload || payload.hook === false) { diag.hook = false; break; }
    if (typeof payload.seq === 'number' && payload.seq > lastSeq) lastSeq = payload.seq;
    for (const e of payload.entries || []) {
      diag.entries_seen++;
      for (const seg of parseSegments(e.body)) {
        const entry = Array.isArray(seg) && Array.isArray(seg[0]) ? seg[0] : null;
        if (!entry || entry.length < 3 || typeof entry[2] !== 'string') continue;
        const rpcid = entry[1];
        if (rpcid === 'fXqlme' && top == null) {
          const r = parseFqlme(entry[2]);
          if (r) { top = r.top; rising = r.rising; diag.fqlme_at = now(); }
        } else if (rpcid === 'g4kJzf' && trend == null) {
          trend = parseTrend(entry[2]);
          if (trend) diag.trend_at = now();
        } else if (rpcid === 'qrLOJd' && regions == null) {
          regions = parseRegions(entry[2]);
          if (regions) diag.regions_at = now();
        }
      }
    }
    if (top == null && now() > reScrollAt && now() - (diag.lastScroll || 0) > 4000) {
      diag.lastScroll = now();
      await triggerScroll();
    }
    if (trend && top && regions) break;
    await sleep(400);
  }

  diag.elapsed_ms = now() - startedAt;
  if (!diag.hook) return { error: 'net hook not installed on page' };

  const tablesOk = top != null;
  return {
    trend: trend || [],
    top: top || [],
    rising: rising || [],
    regions: regions || [],
    top_table_available: tablesOk,
    rising_table_available: rising != null,
    regions_available: regions != null,
    tables_available: tablesOk,
    hydration: { ...diag, mode: 'net_monitor' },
  };
})()
