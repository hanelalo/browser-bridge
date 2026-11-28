import { defineUnlistedScript } from '#imports';

/**
 * 页面网络监听 hook（unlisted script，注入 MAIN world）：
 * 包一层 window.fetch / XMLHttpRequest，把页面自己发出的请求/响应体被动
 * 记录进环形 buffer（页面不发请求我们不重发，响应只 clone 一份 tee）。
 *
 * 生命周期由 background 的 net_monitor 原语控制：
 *   - start：registerContentScripts 按 document_start + MAIN world 注入本文件
 *     （先于页面脚本执行，能抓到页面初始化阶段的大请求），可选对已加载页
 *     executeScript 按需补注入（只影响后续请求）；
 *   - collect：ISOLATED 世界经 window.postMessage 查询本 hook 拉取增量；
 *   - stop：注销内容脚本（已加载页面里的 hook 随文档销毁自然消失）。
 *
 * 缓冲策略：单条响应体最多存 2MB（超出截断并标记），环形保留最近 64 条；
 * 图片/音视频/字体等二进制 mime 只记元信息不存体。
 */

interface BridgeNetEntry {
  seq: number;
  url: string;
  method: string;
  status: number;
  mime: string;
  /** 页面年龄（performance.now() 取整），不受注入时机影响 */
  at: number;
  bytes: number;
  body: string | null;
  truncated: boolean;
  note: string | null;
}

interface BridgeNetHook {
  seq: number;
  entries: BridgeNetEntry[];
}

const MAX_BODY_CHARS = 2 * 1024 * 1024;
const MAX_ENTRIES = 64;
/** 二进制资源不值得存体：只留元信息 */
const SKIP_BODY_MIME = /^(image|audio|video|font)\//i;

const hookState = (): BridgeNetHook | null => {
  return (window as unknown as { __bridgeNetHook?: BridgeNetHook }).__bridgeNetHook ?? null;
};

function install(): void {
  if (hookState()) return; // 幂等：重复注入不叠加补丁

  const hook: BridgeNetHook = { seq: 0, entries: [] };
  (window as unknown as { __bridgeNetHook: BridgeNetHook }).__bridgeNetHook = hook;

  const pageAge = (): number => Math.round(performance.now());

  const push = (
    url: string,
    method: string,
    status: number,
    mime: string,
    body: string | null,
    note: string | null,
  ): void => {
    let stored = body;
    let truncated = false;
    if (body != null && body.length > MAX_BODY_CHARS) {
      stored = body.slice(0, MAX_BODY_CHARS);
      truncated = true;
    }
    hook.entries.push({
      seq: ++hook.seq,
      url: String(url || '').slice(0, 2048),
      method: String(method || 'GET'),
      status,
      mime: String(mime || ''),
      at: pageAge(),
      bytes: body != null ? body.length : 0,
      body: stored,
      truncated,
      note,
    });
    while (hook.entries.length > MAX_ENTRIES) hook.entries.shift();
  };

  const bodyWorthy = (mime: string): boolean =>
    !mime || (!SKIP_BODY_MIME.test(mime) && !/octet-stream/i.test(mime));

  // ---- fetch ----
  const origFetch = window.fetch.bind(window);
  window.fetch = function (input: RequestInfo | URL, init?: RequestInit): Promise<Response> {
    let url = '';
    let method = 'GET';
    try {
      if (typeof input === 'string' || input instanceof URL) {
        url = String(input);
        method = init?.method ?? 'GET';
      } else if (input && typeof (input as Request).url === 'string') {
        url = (input as Request).url;
        method = init?.method ?? (input as Request).method ?? 'GET';
      }
    } catch {
      // 元信息拿不到也要放行原请求
    }
    return origFetch(input, init).then(
      (resp) => {
        try {
          const mime = resp.headers ? resp.headers.get('content-type') ?? '' : '';
          if (bodyWorthy(mime)) {
            resp.clone()
              .text()
              .then((text) => push(url, method, resp.status, mime, text, null))
              .catch(() => push(url, method, resp.status, mime, null, 'tee-failed'));
          } else {
            push(url, method, resp.status, mime, null, 'mime-skipped');
          }
        } catch {
          // 监听失败不影响页面
        }
        return resp;
      },
      (err) => {
        push(url, method, 0, '', null, `fetch-error:${err instanceof Error ? err.message : String(err)}`);
        throw err;
      },
    );
  };

  // ---- XMLHttpRequest ----
  const xhrProto = XMLHttpRequest.prototype as unknown as {
    open: (...args: unknown[]) => void;
    send: (...args: unknown[]) => void;
    __bridgeNet?: { url: string; method: string };
  };
  const origOpen = xhrProto.open;
  xhrProto.open = function (this: XMLHttpRequest, ...args: unknown[]): void {
    const [method, url] = args as [string, string];
    try {
      this.__bridgeNet = { url: String(url ?? ''), method: String(method ?? 'GET') };
    } catch {
      // ignore
    }
    return origOpen.apply(this, args);
  };
  const origSend = xhrProto.send;
  xhrProto.send = function (this: XMLHttpRequest, ...args: unknown[]): void {
    const meta = this.__bridgeNet;
    if (meta) {
      this.addEventListener('load', () => {
        try {
          let body: string | null = null;
          let note: string | null = null;
          if (this.responseType === '' || this.responseType === 'text') {
            body = String(this.responseText ?? '');
          } else if (this.responseType === 'json') {
            try {
              body = JSON.stringify(this.response);
            } catch {
              note = 'json-unserializable';
            }
          } else {
            note = `responseType:${this.responseType}`;
          }
          const mime = this.getResponseHeader('content-type') ?? '';
          push(meta.url, meta.method, this.status, mime, body, note);
        } catch {
          // ignore
        }
      });
    }
    return origSend.apply(this, args);
  };

  // ---- ISOLATED 世界查询通道 ----
  window.addEventListener('message', (ev: MessageEvent) => {
    const d = ev.data as { __bridgeNet?: string; queryId?: string; since?: number; urlRegex?: string } | null;
    if (!d || d.__bridgeNet !== 'collect') return;
    let re: RegExp | null = null;
    if (d.urlRegex) {
      try {
        re = new RegExp(d.urlRegex, 'i');
      } catch {
        re = null; // 非法正则按不过滤处理
      }
    }
    const since = Number(d.since) || 0;
    const entries = hook.entries.filter((e) => e.seq > since && (!re || re.test(e.url)));
    window.postMessage(
      { __bridgeNet: 'data', queryId: d.queryId, payload: { hook: true, seq: hook.seq, entries } },
      '*',
    );
  });
}

export default defineUnlistedScript(() => {
  install();
});
