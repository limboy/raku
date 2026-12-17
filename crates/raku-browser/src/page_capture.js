(() => {
  const KEY = "__RAKU_DRAIN_KEY__";
  if (Object.prototype.hasOwnProperty.call(window, KEY)) {
    return;
  }

  const MAX_ENTRIES = 200;
  const MAX_BUFFER_CHARS = 64 * 1024;
  const MAX_ENTRY_CHARS = 2048;

  let seq = 0;
  const consoleQueue = [];
  let consoleChars = 0;
  const networkQueue = [];
  let networkChars = 0;

  function clip(value, maxLen) {
    const str = String(value == null ? "" : value);
    return str.length > maxLen ? str.slice(0, maxLen) + "…" : str;
  }

  function formatValue(val, depth) {
    if (val === null) return "null";
    if (val === undefined) return "undefined";
    const t = typeof val;
    if (t === "string") return val;
    if (t === "number" || t === "boolean" || t === "bigint") return String(val);
    if (t === "symbol") return val.toString();
    if (t === "function") return "[Function " + (val.name || "anonymous") + "]";
    if (val instanceof Error) {
      return (val.name || "Error") + ": " + (val.message || "") + (val.stack ? "\n" + val.stack : "");
    }
    if (depth > 2) return "[Object]";
    try {
      const seen = new WeakSet();
      return JSON.stringify(val, (_k, v) => {
        if (typeof v === "bigint") return v.toString();
        if (v instanceof Error) return { name: v.name, message: v.message };
        if (v && typeof v === "object") {
          if (seen.has(v)) return "[Circular]";
          seen.add(v);
        }
        return v;
      });
    } catch (_e) {
      try {
        return Object.prototype.toString.call(val);
      } catch (_e2) {
        return "[Unprintable]";
      }
    }
  }

  function pushConsole(level, text, source) {
    const entryText = clip(text, MAX_ENTRY_CHARS);
    const entrySource = clip(source || "", 256);
    const cost = entryText.length + entrySource.length + 32;
    const entry = {
      seq: ++seq,
      level: level,
      text: entryText,
      source: entrySource,
      ts: Date.now(),
      _cost: cost,
    };
    consoleQueue.push(entry);
    consoleChars += cost;
    while (consoleQueue.length > MAX_ENTRIES || (consoleChars > MAX_BUFFER_CHARS && consoleQueue.length > 1)) {
      const removed = consoleQueue.shift();
      consoleChars -= removed._cost;
    }
  }

  function pushNetwork(method, url, status, ok, durationMs, error) {
    const m = clip(method || "GET", 16).toUpperCase();
    const u = clip(url || "", 1024);
    const e = error ? clip(error, 512) : null;
    const cost = m.length + u.length + (e ? e.length : 0) + 48;
    const entry = {
      seq: ++seq,
      method: m,
      url: u,
      status: typeof status === "number" ? status : 0,
      ok: Boolean(ok),
      durationMs: Math.max(0, Math.round(Number(durationMs) || 0)),
      error: e,
      _cost: cost,
    };
    networkQueue.push(entry);
    networkChars += cost;
    while (networkQueue.length > MAX_ENTRIES || (networkChars > MAX_BUFFER_CHARS && networkQueue.length > 1)) {
      const removed = networkQueue.shift();
      networkChars -= removed._cost;
    }
  }

  for (const [method, level] of [
    ["log", "log"],
    ["info", "info"],
    ["debug", "debug"],
    ["warn", "warn"],
    ["error", "error"],
  ]) {
    const orig = console[method];
    if (typeof orig === "function") {
      console[method] = function (...args) {
        try {
          const text = args.map((a) => formatValue(a, 0)).join(" ");
          pushConsole(level, text, "console." + method);
        } catch (_e) {}
        return orig.apply(this, args);
      };
    }
  }

  window.addEventListener(
    "error",
    (event) => {
      try {
        if (event && event.message) {
          const loc = [event.filename, event.lineno, event.colno].filter(Boolean).join(":");
          pushConsole("error", event.message, loc || "window.onerror");
        } else if (event && event.target && event.target !== window) {
          const el = event.target;
          const tag = el.tagName ? el.tagName.toLowerCase() : "resource";
          const src = el.src || el.href || "";
          pushConsole("error", "Failed to load " + tag + (src ? ": " + src : ""), "resource");
        }
      } catch (_e) {}
    },
    true
  );

  window.addEventListener("unhandledrejection", (event) => {
    try {
      const reason = event ? event.reason : "Unhandled promise rejection";
      pushConsole("error", "Unhandled rejection: " + formatValue(reason, 0), "unhandledrejection");
    } catch (_e) {}
  });

  if (typeof window.fetch === "function") {
    const origFetch = window.fetch.bind(window);
    window.fetch = function (input, init) {
      const started = performance.now();
      let method = "GET";
      let url = "";
      try {
        if (typeof input === "string") {
          url = input;
        } else if (input && typeof input === "object") {
          url = input.url || String(input);
          if (input.method) method = input.method;
        }
        if (init && init.method) {
          method = init.method;
        }
      } catch (_e) {}
      return origFetch(input, init).then(
        (response) => {
          try {
            pushNetwork(
              method,
              response.url || url,
              response.status,
              response.ok,
              performance.now() - started,
              response.ok ? null : response.statusText || ("HTTP " + response.status)
            );
          } catch (_e) {}
          return response;
        },
        (err) => {
          try {
            pushNetwork(
              method,
              url,
              0,
              false,
              performance.now() - started,
              formatValue(err, 0)
            );
          } catch (_e) {}
          throw err;
        }
      );
    };
  }

  if (typeof XMLHttpRequest === "function" && XMLHttpRequest.prototype) {
    const origOpen = XMLHttpRequest.prototype.open;
    const origSend = XMLHttpRequest.prototype.send;
    const xhrMeta = new WeakMap();

    XMLHttpRequest.prototype.open = function (method, url) {
      try {
        xhrMeta.set(this, {
          method: method ? String(method) : "GET",
          url: url ? String(url) : "",
        });
      } catch (_e) {}
      return origOpen.apply(this, arguments);
    };

    XMLHttpRequest.prototype.send = function () {
      const meta = xhrMeta.get(this) || { method: "GET", url: "" };
      const started = performance.now();
      let recorded = false;
      const finish = (errMsg) => {
        if (recorded) return;
        recorded = true;
        try {
          const status = Number(this.status) || 0;
          const ok = !errMsg && status >= 200 && status < 400;
          const finalUrl = this.responseURL || meta.url;
          const error = errMsg || (ok ? null : this.statusText || ("HTTP " + status));
          pushNetwork(meta.method, finalUrl, status, ok, performance.now() - started, error);
        } catch (_e) {}
      };
      this.addEventListener("load", () => finish(null), { once: true });
      this.addEventListener("error", () => finish("Network error"), { once: true });
      this.addEventListener("abort", () => finish("Aborted"), { once: true });
      this.addEventListener("timeout", () => finish("Timeout"), { once: true });
      return origSend.apply(this, arguments);
    };
  }

  function drain() {
    const consoleOut = consoleQueue.splice(0, consoleQueue.length).map((e) => ({
      seq: e.seq,
      level: e.level,
      text: e.text,
      source: e.source,
      ts: e.ts,
    }));
    const networkOut = networkQueue.splice(0, networkQueue.length).map((e) => ({
      seq: e.seq,
      method: e.method,
      url: e.url,
      status: e.status,
      ok: e.ok,
      durationMs: e.durationMs,
      error: e.error,
    }));
    consoleChars = 0;
    networkChars = 0;
    return { console: consoleOut, network: networkOut };
  }

  Object.defineProperty(window, KEY, {
    value: drain,
    configurable: false,
    enumerable: false,
    writable: false,
  });
})();
