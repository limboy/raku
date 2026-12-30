(() => {
  if (globalThis.__rakuInspector) {
    return;
  }

  const MAX_SNAPSHOT_BYTES = 24 * 1024;
  const SKIP_TAGS = new Set([
    "SCRIPT",
    "STYLE",
    "NOSCRIPT",
    "TEMPLATE",
    "LINK",
    "META",
    "HEAD",
    "BASE",
    "TITLE",
  ]);
  const LANDMARK_TAGS = new Set(["NAV", "MAIN", "HEADER", "FOOTER", "ASIDE", "FORM", "DIALOG"]);

  globalThis.__rakuRefs = new Map();
  globalThis.__rakuSnapshotId = 0;

  // Raku keeps the keyboard away from pages that ask for it, and WebKit then
  // reports focus moves with focusin and focusout but holds back focus and
  // blur. While an agent acts, send those two from here, so that the page
  // reacts as it would to a person. Going by the events covers every way focus
  // moves: the action itself, a label, or the page's own handlers.
  const FOCUSING_ACTIONS = new Set(["click", "type", "press_key"]);
  const watchedRoots = new WeakSet();
  let focusingActions = 0;
  // The element whose last word from us or WebKit was focus, not blur.
  let toldFocused = document.hasFocus() ? deepActiveElement() : null;

  function deepActiveElement() {
    let el = document.activeElement;
    while (el?.shadowRoot?.activeElement) el = el.shadowRoot.activeElement;
    const isDefault = el === document.body || el === document.documentElement;
    return el && !isDefault && el.tagName !== "IFRAME" ? el : null;
  }

  function sendFocusEvent(type, el, relatedTarget) {
    toldFocused = type === "focus" ? el : null;
    el.dispatchEvent(new FocusEvent(type, { relatedTarget, view: window, composed: true }));
  }

  function onFocusEvent(event) {
    const el = event.composedPath()[0];
    if (!event.isTrusted || el?.nodeType !== Node.ELEMENT_NODE) return;
    watchShadowRoots(el);
    if (event.type === "focus") {
      toldFocused = el;
    } else if (event.type === "blur") {
      if (toldFocused === el) toldFocused = null;
    } else if (focusingActions > 0) {
      // These run before the page's focusin and focusout listeners, which
      // gives the standard order: blur, focusout, focus, focusin. A handler may
      // have moved focus again by now, so check where it really is.
      const isFocused = el.getRootNode().activeElement === el;
      if (event.type === "focusout" && !isFocused && toldFocused === el) {
        sendFocusEvent("blur", el, event.relatedTarget);
      } else if (event.type === "focusin" && isFocused && toldFocused !== el) {
        sendFocusEvent("focus", el, event.relatedTarget);
      }
    }
  }

  function watchFocus(root) {
    if (watchedRoots.has(root)) return;
    watchedRoots.add(root);
    for (const type of ["focus", "blur", "focusin", "focusout"]) {
      root.addEventListener(type, onFocusEvent, true);
    }
  }

  // Focus moving inside one shadow tree is not visible outside it.
  function watchShadowRoots(el) {
    for (let root = el.getRootNode(); root instanceof ShadowRoot; root = root.host.getRootNode()) {
      watchFocus(root);
    }
  }

  // On the window, and before the page's own scripts run, so that no page
  // listener can stop an event before it is seen here.
  watchFocus(window);

  function collapseWhitespace(str, maxLen) {
    const out = String(str == null ? "" : str).replace(/\s+/g, " ").trim();
    return maxLen && out.length > maxLen ? out.slice(0, maxLen) + "…" : out;
  }

  function escapeQuotes(str) {
    return String(str).replace(/\\/g, "\\\\").replace(/"/g, '\\"');
  }

  function isElementHidden(el, style) {
    if (el.hasAttribute("hidden")) return true;
    if (el.getAttribute("aria-hidden") === "true") return true;
    if (!style) return false;
    if (style.display === "none" || style.visibility === "hidden") return true;
    if (style.opacity === "0") return true;
    if (style.display === "contents" || el.tagName === "BODY" || el.tagName === "HTML") {
      return false;
    }
    const rect = el.getBoundingClientRect();
    return rect.width <= 0 || rect.height <= 0;
  }

  function inferRole(el) {
    const explicit = collapseWhitespace(el.getAttribute("role"), 40).toLowerCase();
    if (explicit) return explicit;
    const tag = el.tagName;
    if (tag === "A" && el.hasAttribute("href")) return "link";
    if (tag === "BUTTON" || tag === "SUMMARY") return "button";
    if (tag === "SELECT") return "combobox";
    if (tag === "TEXTAREA") return "textbox";
    if (tag === "OPTION") return "option";
    if (tag === "INPUT") {
      const type = (el.getAttribute("type") || "text").toLowerCase();
      if (type === "hidden") return null;
      if (type === "checkbox") return "checkbox";
      if (type === "radio") return "radio";
      if (type === "button" || type === "submit" || type === "reset") return "button";
      if (type === "search") return "searchbox";
      if (type === "range") return "slider";
      return "textbox";
    }
    if (/^H[1-6]$/.test(tag)) return "heading";
    if (tag === "IMG") return "img";
    if (el.isContentEditable) return "textbox";
    if (LANDMARK_TAGS.has(tag)) return tag.toLowerCase();
    if (tag === "SECTION" && (el.getAttribute("aria-label") || el.getAttribute("aria-labelledby"))) {
      return "section";
    }
    if (tag === "TABLE") return "table";
    if (tag === "UL" || tag === "OL") return "list";
    if (tag === "LI") return "listitem";
    const tabIndex = el.getAttribute("tabindex");
    if (tabIndex !== null && Number(tabIndex) >= 0) return "focusable";
    return null;
  }

  function isInteractiveRole(role, el) {
    if (!role) return false;
    if (
      role === "link" ||
      role === "button" ||
      role === "textbox" ||
      role === "searchbox" ||
      role === "checkbox" ||
      role === "radio" ||
      role === "combobox" ||
      role === "slider" ||
      role === "switch" ||
      role === "tab" ||
      role === "menuitem" ||
      role === "option" ||
      role === "focusable"
    ) {
      return true;
    }
    const tabIndex = el.getAttribute("tabindex");
    return tabIndex !== null && Number(tabIndex) >= 0;
  }

  function labelForElement(el) {
    const ariaLabel = el.getAttribute("aria-label");
    if (ariaLabel) return collapseWhitespace(ariaLabel, 80);

    const labelledBy = el.getAttribute("aria-labelledby");
    if (labelledBy) {
      const parts = labelledBy
        .split(/\s+/)
        .map((id) => document.getElementById(id))
        .filter(Boolean)
        .map((node) => node.textContent || "");
      const combined = collapseWhitespace(parts.join(" "), 80);
      if (combined) return combined;
    }

    if (el.id) {
      try {
        const lbl = document.querySelector(`label[for="${CSS.escape(el.id)}"]`);
        if (lbl) {
          const text = collapseWhitespace(lbl.innerText || lbl.textContent, 80);
          if (text) return text;
        }
      } catch (_e) {}
    }

    const parentLabel = el.closest("label");
    if (parentLabel && parentLabel !== el) {
      const clone = parentLabel.cloneNode(true);
      clone.querySelectorAll("input,select,textarea").forEach((n) => n.remove());
      const text = collapseWhitespace(clone.textContent, 80);
      if (text) return text;
    }

    if (el.tagName === "INPUT" || el.tagName === "TEXTAREA") {
      const placeholder = el.getAttribute("placeholder");
      if (placeholder) return collapseWhitespace(placeholder, 80);
      const type = (el.getAttribute("type") || "").toLowerCase();
      if ((type === "submit" || type === "button" || type === "reset") && el.value) {
        return collapseWhitespace(el.value, 80);
      }
      const name = el.getAttribute("name");
      if (name) return collapseWhitespace(name, 80);
    }

    if (el.tagName === "IMG") {
      const alt = el.getAttribute("alt");
      if (alt) return collapseWhitespace(alt, 80);
    }

    const title = el.getAttribute("title");
    if (title) return collapseWhitespace(title, 80);

    return collapseWhitespace(el.innerText || el.textContent, 80);
  }

  function directTextOf(el) {
    let out = "";
    for (const child of el.childNodes) {
      if (child.nodeType === Node.TEXT_NODE) {
        out += " " + child.textContent;
      }
    }
    return collapseWhitespace(out, 100);
  }

  function snapshot(snapshotId, maxNodes) {
    const sid = Number(snapshotId) || 1;
    const limit = Math.max(1, Math.min(1000, Number(maxNodes) || 400));
    const refs = new Map();
    globalThis.__rakuRefs = refs;
    globalThis.__rakuSnapshotId = sid;

    const lines = [];
    let bytes = 0;
    let nodeCount = 0;
    let refCounter = 0;
    let truncated = false;

    const header = `[doc] "${escapeQuotes(collapseWhitespace(document.title || "Untitled", 120))}" (${location.href}) snapshot=${sid}`;
    lines.push(header);
    bytes += header.length + 1;

    function pushLine(indent, text) {
      if (nodeCount >= limit) {
        truncated = true;
        return false;
      }
      const line = "  ".repeat(indent) + text;
      if (bytes + line.length + 1 > MAX_SNAPSHOT_BYTES) {
        truncated = true;
        return false;
      }
      lines.push(line);
      bytes += line.length + 1;
      nodeCount += 1;
      return true;
    }

    function walk(el, indent) {
      if (truncated || !el || el.nodeType !== Node.ELEMENT_NODE) return;
      if (el.hasAttribute("data-raku-picker-overlay")) return;
      if (SKIP_TAGS.has(el.tagName)) return;

      const style = getComputedStyle(el);
      if (isElementHidden(el, style)) return;

      if (el.tagName === "SVG") {
        const role = el.getAttribute("role");
        const label = collapseWhitespace(el.getAttribute("aria-label"), 80);
        if (role === "img" && label) {
          pushLine(indent, `[img] "${escapeQuotes(label)}"`);
        }
        return;
      }

      const role = inferRole(el);
      const interactive = isInteractiveRole(role, el);
      let nextIndent = indent;

      if (interactive) {
        const refId = `${sid}:e${++refCounter}`;
        const name = labelForElement(el);
        refs.set(refId, { element: el, role: role || "element", name });
        const attrs = [];
        if (el.tagName === "A") {
          const href = collapseWhitespace(el.getAttribute("href"), 120);
          if (href) attrs.push(`href="${escapeQuotes(href)}"`);
        }
        if (role === "textbox" || role === "searchbox") {
          const inputType = (el.getAttribute("type") || "").toLowerCase();
          const val = inputType === "password" ? "***" : collapseWhitespace(el.value, 80);
          if (val) attrs.push(`value="${escapeQuotes(val)}"`);
        }
        if (role === "combobox") {
          const selected = el.options && el.selectedIndex >= 0 ? el.options[el.selectedIndex] : null;
          const val = selected ? collapseWhitespace(selected.text, 60) : collapseWhitespace(el.value, 60);
          if (val) attrs.push(`value="${escapeQuotes(val)}"`);
        }
        if (role === "checkbox" || role === "radio" || role === "switch") {
          const checked = el.checked ?? el.getAttribute("aria-checked") === "true";
          attrs.push(`checked=${Boolean(checked)}`);
        }
        if (el.disabled || el.getAttribute("aria-disabled") === "true") {
          attrs.push("disabled");
        }
        if (el.required || el.getAttribute("aria-required") === "true") {
          attrs.push("required");
        }
        const labelPart = name ? ` "${escapeQuotes(name)}"` : "";
        const attrPart = attrs.length ? " " + attrs.join(" ") : "";
        if (!pushLine(indent, `[${refId}] ${role}${labelPart}${attrPart}`)) return;
        if (
          el.tagName === "A" ||
          el.tagName === "BUTTON" ||
          el.tagName === "INPUT" ||
          el.tagName === "TEXTAREA" ||
          el.tagName === "SELECT" ||
          el.tagName === "OPTION"
        ) {
          return;
        }
        nextIndent = indent + 1;
      } else if (role === "heading") {
        const text = labelForElement(el);
        if (text && !pushLine(indent, `[${el.tagName.toLowerCase()}] "${escapeQuotes(text)}"`)) {
          return;
        }
        return;
      } else if (role && (LANDMARK_TAGS.has(el.tagName) || role === "section" || role === "table" || role === "list")) {
        const label = collapseWhitespace(el.getAttribute("aria-label"), 60);
        const labelPart = label ? ` "${escapeQuotes(label)}"` : "";
        if (!pushLine(indent, `[${role}]${labelPart}`)) return;
        nextIndent = indent + 1;
      } else if (role === "img") {
        const alt = labelForElement(el);
        if (alt && !pushLine(indent, `[img] "${escapeQuotes(alt)}"`)) return;
        return;
      } else {
        const direct = directTextOf(el);
        if (direct) {
          if (!pushLine(indent, `[text] "${escapeQuotes(direct)}"`)) return;
        }
      }

      for (const child of el.children) {
        if (truncated) break;
        walk(child, nextIndent);
      }
    }

    const root = document.body || document.documentElement;
    if (root) {
      for (const child of root.children) {
        if (truncated) break;
        walk(child, 1);
      }
    }

    return {
      snapshotId: sid,
      url: location.href,
      title: document.title || "",
      loading: document.readyState !== "complete",
      tree: lines.join("\n"),
      truncated,
    };
  }

  function selection() {
    const sel = window.getSelection();
    if (!sel || sel.isCollapsed || sel.rangeCount === 0) {
      return { url: location.href, text: "", htmlSnippet: null };
    }
    const text = sel.toString();
    let htmlSnippet = null;
    try {
      const container = document.createElement("div");
      container.appendChild(sel.getRangeAt(0).cloneContents());
      const raw = container.innerHTML;
      if (raw) {
        htmlSnippet = raw.length > 8192 ? raw.slice(0, 8192) + "…" : raw;
      }
    } catch (_e) {}
    return {
      url: location.href,
      text: text.length > 16384 ? text.slice(0, 16384) + "…" : text,
      htmlSnippet,
    };
  }

  function uniqueSelector(el) {
    if (!el || el.nodeType !== Node.ELEMENT_NODE) return "";
    if (el.id) {
      const byId = `#${CSS.escape(el.id)}`;
      try {
        if (document.querySelectorAll(byId).length === 1) return byId;
      } catch (_e) {}
    }
    const parts = [];
    let cur = el;
    while (cur && cur.nodeType === Node.ELEMENT_NODE && cur.tagName !== "HTML") {
      let part = cur.tagName.toLowerCase();
      if (cur.id) {
        part = `#${CSS.escape(cur.id)}`;
        parts.unshift(part);
        break;
      }
      const classes = Array.from(cur.classList || [])
        .filter((c) => c && !c.includes(":") && c.length <= 40)
        .slice(0, 2);
      if (classes.length) {
        part += "." + classes.map((c) => CSS.escape(c)).join(".");
      }
      const parent = cur.parentElement;
      if (parent) {
        const siblings = Array.from(parent.children).filter((s) => s.tagName === cur.tagName);
        if (siblings.length > 1) {
          part += `:nth-of-type(${siblings.indexOf(cur) + 1})`;
        }
      }
      parts.unshift(part);
      const candidate = parts.join(" > ");
      try {
        if (document.querySelectorAll(candidate).length === 1) return candidate;
      } catch (_e) {}
      cur = parent;
    }
    return parts.join(" > ");
  }

  function extractElementData(el) {
    const rect = el.getBoundingClientRect();
    const style = getComputedStyle(el);
    return {
      url: location.href,
      selector: uniqueSelector(el),
      tag: el.tagName.toLowerCase(),
      text: collapseWhitespace(el.innerText || el.textContent, 1024),
      boundingBox: {
        x: Math.round(rect.left * 100) / 100,
        y: Math.round(rect.top * 100) / 100,
        width: Math.round(rect.width * 100) / 100,
        height: Math.round(rect.height * 100) / 100,
      },
      viewport: {
        width: window.innerWidth || 1,
        height: window.innerHeight || 1,
      },
      computedStyles: {
        display: style.display,
        position: style.position,
        color: style.color,
        backgroundColor: style.backgroundColor,
        fontSize: style.fontSize,
        fontFamily: collapseWhitespace(style.fontFamily, 80),
        padding: style.padding,
        margin: style.margin,
        borderRadius: style.borderRadius,
      },
    };
  }

  let pickerSession = null;

  function cleanupPicker() {
    if (!pickerSession) return null;
    const s = pickerSession;
    pickerSession = null;
    document.removeEventListener("mousemove", s.onMouseMove, true);
    document.removeEventListener("mousedown", s.onMouseDown, true);
    document.removeEventListener("click", s.onClick, true);
    document.removeEventListener("keydown", s.onKeyDown, true);
    window.removeEventListener("scroll", s.onScroll, true);
    window.removeEventListener("resize", s.onScroll, true);
    if (s.overlay && s.overlay.parentNode) {
      s.overlay.parentNode.removeChild(s.overlay);
    }
    return s;
  }

  function highlightElement(s, el) {
    if (!s || !el || !el.isConnected) return;
    s.current = el;
    const rect = el.getBoundingClientRect();
    s.box.style.left = `${Math.max(0, rect.left)}px`;
    s.box.style.top = `${Math.max(0, rect.top)}px`;
    s.box.style.width = `${Math.max(0, rect.width)}px`;
    s.box.style.height = `${Math.max(0, rect.height)}px`;
    s.box.style.display = rect.width > 0 && rect.height > 0 ? "block" : "none";
    const idPart = el.id ? `#${el.id}` : "";
    const cls = Array.from(el.classList || []).slice(0, 2).map((c) => `.${c}`).join("");
    s.label.textContent = `${el.tagName.toLowerCase()}${idPart}${cls} (${Math.round(rect.width)}×${Math.round(rect.height)})`;
    s.label.style.left = `${Math.max(4, Math.min(window.innerWidth - 220, rect.left))}px`;
    const topPos = rect.top >= 24 ? rect.top - 22 : rect.bottom + 4;
    s.label.style.top = `${Math.max(4, Math.min(window.innerHeight - 24, topPos))}px`;
  }

  function collectCandidates() {
    const out = [];
    const root = document.body || document.documentElement;
    if (!root) return out;
    const walker = document.createTreeWalker(root, NodeFilter.SHOW_ELEMENT);
    let node = walker.nextNode();
    while (node && out.length < 1500) {
      if (!node.hasAttribute("data-raku-picker-overlay") && !SKIP_TAGS.has(node.tagName)) {
        const rect = node.getBoundingClientRect();
        if (rect.width >= 4 && rect.height >= 4) {
          const style = getComputedStyle(node);
          if (style.display !== "none" && style.visibility !== "hidden" && style.opacity !== "0") {
            out.push(node);
          }
        }
      }
      node = walker.nextNode();
    }
    return out;
  }

  function pickerStart() {
    if (pickerSession) {
      const prev = cleanupPicker();
      if (prev) prev.resolve({ status: "cancelled" });
    }

    return new Promise((resolve) => {
      const overlay = document.createElement("div");
      overlay.setAttribute("data-raku-picker-overlay", "1");
      overlay.style.cssText =
        "position:fixed;inset:0;pointer-events:none;z-index:2147483647;";

      const box = document.createElement("div");
      box.setAttribute("data-raku-picker-overlay", "1");
      box.style.cssText =
        "position:fixed;display:none;pointer-events:none;border:2px solid #3b82f6;background:rgba(59,130,246,0.14);border-radius:3px;box-sizing:border-box;";

      const label = document.createElement("div");
      label.setAttribute("data-raku-picker-overlay", "1");
      label.style.cssText =
        "position:fixed;pointer-events:none;background:#1e293b;color:#f8fafc;font:11px/1.3 -apple-system,BlinkMacSystemFont,monospace;padding:2px 6px;border-radius:4px;max-width:260px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;box-shadow:0 2px 6px rgba(0,0,0,0.3);";

      overlay.appendChild(box);
      overlay.appendChild(label);
      (document.documentElement || document.body).appendChild(overlay);

      const candidates = collectCandidates();
      const s = {
        overlay,
        box,
        label,
        candidates,
        index: -1,
        current: null,
        resolve,
        onMouseMove: (e) => {
          const stack = document.elementsFromPoint(e.clientX, e.clientY);
          const hit = stack.find((el) => !el.hasAttribute("data-raku-picker-overlay"));
          if (hit) {
            const idx = s.candidates.indexOf(hit);
            if (idx >= 0) s.index = idx;
            highlightElement(s, hit);
          }
        },
        onMouseDown: (e) => {
          e.preventDefault();
          e.stopImmediatePropagation();
        },
        onClick: (e) => {
          e.preventDefault();
          e.stopImmediatePropagation();
          const stack = document.elementsFromPoint(e.clientX, e.clientY);
          const hit = stack.find((el) => !el.hasAttribute("data-raku-picker-overlay")) || s.current;
          cleanupPicker();
          if (hit) {
            resolve({ status: "picked", element: extractElementData(hit) });
          } else {
            resolve({ status: "cancelled" });
          }
        },
        onKeyDown: (e) => {
          if (e.key === "Escape") {
            e.preventDefault();
            e.stopImmediatePropagation();
            cleanupPicker();
            resolve({ status: "cancelled" });
          } else if (e.key === "Enter" || e.key === " ") {
            e.preventDefault();
            e.stopImmediatePropagation();
            const el = s.current;
            cleanupPicker();
            if (el) {
              resolve({ status: "picked", element: extractElementData(el) });
            } else {
              resolve({ status: "cancelled" });
            }
          } else if (e.key === "ArrowDown" || e.key === "ArrowRight") {
            e.preventDefault();
            e.stopImmediatePropagation();
            pickerStep(1);
          } else if (e.key === "ArrowUp" || e.key === "ArrowLeft") {
            e.preventDefault();
            e.stopImmediatePropagation();
            pickerStep(-1);
          }
        },
        onScroll: () => {
          if (s.current) highlightElement(s, s.current);
        },
      };

      pickerSession = s;
      document.addEventListener("mousemove", s.onMouseMove, true);
      document.addEventListener("mousedown", s.onMouseDown, true);
      document.addEventListener("click", s.onClick, true);
      document.addEventListener("keydown", s.onKeyDown, true);
      window.addEventListener("scroll", s.onScroll, true);
      window.addEventListener("resize", s.onScroll, true);

      if (candidates.length > 0) {
        s.index = 0;
        highlightElement(s, candidates[0]);
      }
    });
  }

  function pickerStep(delta) {
    const s = pickerSession;
    if (!s || s.candidates.length === 0) return false;
    if (s.index < 0) {
      s.index = 0;
    } else {
      s.index = (s.index + delta + s.candidates.length) % s.candidates.length;
    }
    const el = s.candidates[s.index];
    if (el && el.isConnected) {
      el.scrollIntoView({ block: "nearest", inline: "nearest" });
      highlightElement(s, el);
    }
    return true;
  }

  function pickerConfirm() {
    const s = cleanupPicker();
    if (!s) return false;
    if (s.current) {
      s.resolve({ status: "picked", element: extractElementData(s.current) });
      return true;
    }
    s.resolve({ status: "cancelled" });
    return false;
  }

  function pickerCancel() {
    const s = cleanupPicker();
    if (!s) return false;
    s.resolve({ status: "cancelled" });
    return true;
  }

  function selectorRect(selector) {
    let el = null;
    try {
      el = document.querySelector(selector);
    } catch (_e) {
      return { error: "not_found", message: `Invalid selector: ${selector}` };
    }
    if (!el || !el.isConnected) {
      return { error: "not_found", message: `No element matched selector: ${selector}` };
    }
    const style = getComputedStyle(el);
    if (isElementHidden(el, style)) {
      return { error: "not_found", message: `Element matched by selector is hidden: ${selector}` };
    }
    const r = el.getBoundingClientRect();
    const vw = window.innerWidth || document.documentElement.clientWidth || 1;
    const vh = window.innerHeight || document.documentElement.clientHeight || 1;
    if (r.width <= 0 || r.height <= 0) {
      return { error: "not_found", message: `Element matched by selector has empty bounds: ${selector}` };
    }
    const left = Math.max(0, r.left);
    const top = Math.max(0, r.top);
    const right = Math.min(vw, r.right);
    const bottom = Math.min(vh, r.bottom);
    if (right <= left || bottom <= top) {
      return {
        error: "offscreen",
        message: `Element matched by selector is outside the current viewport (offscreen): ${selector}`,
      };
    }
    return {
      rect: { x: left, y: top, width: right - left, height: bottom - top },
      viewportWidth: vw,
      viewportHeight: vh,
    };
  }

  function resolveActTarget(params, { requireTarget, checkInteractable }) {
    const refId = typeof params?.ref === "string" && params.ref.length > 0 ? params.ref : null;
    const selector =
      typeof params?.selector === "string" && params.selector.length > 0 ? params.selector : null;

    let el = null;
    if (refId) {
      const colon = refId.indexOf(":");
      if (colon <= 0) {
        return { errorCode: "stale_ref", error: "Invalid element ref format." };
      }
      const sid = Number(refId.slice(0, colon));
      if (!Number.isFinite(sid) || sid !== globalThis.__rakuSnapshotId) {
        return {
          errorCode: "stale_ref",
          error: "Element ref belongs to a previous snapshot.",
        };
      }
      const entry = globalThis.__rakuRefs && globalThis.__rakuRefs.get(refId);
      if (!entry || !entry.element || !entry.element.isConnected) {
        return {
          errorCode: "stale_ref",
          error: "Referenced element is no longer in the document.",
        };
      }
      const currentRole = inferRole(entry.element) || "element";
      const currentName = labelForElement(entry.element);
      if (currentRole !== entry.role || currentName !== entry.name) {
        return {
          errorCode: "stale_ref",
          error: "Referenced element no longer matches its snapshot role or name.",
        };
      }
      el = entry.element;
    } else if (selector) {
      try {
        el = document.querySelector(selector);
      } catch (err) {
        return {
          errorCode: "element_not_found",
          error: `Invalid selector: ${err && err.message ? err.message : String(err)}`,
        };
      }
      if (!el) {
        return {
          errorCode: "element_not_found",
          error: `No element matched selector: ${selector}`,
        };
      }
    } else if (requireTarget) {
      return {
        errorCode: "element_not_found",
        error: "Either ref or selector is required.",
      };
    } else {
      return { element: null };
    }

    if (checkInteractable && el) {
      if (el.hasAttribute("hidden") || el.getAttribute("aria-hidden") === "true") {
        return { errorCode: "element_not_visible", error: "Target element is hidden." };
      }
      const style = getComputedStyle(el);
      if (style && (style.display === "none" || style.visibility === "hidden" || style.opacity === "0")) {
        return { errorCode: "element_not_visible", error: "Target element is not visible." };
      }
      try {
        el.scrollIntoView({ block: "center", inline: "center", behavior: "instant" });
      } catch (_e) {}
      if (style && style.display !== "contents") {
        const rect = el.getBoundingClientRect();
        if (rect.width <= 0 || rect.height <= 0) {
          return {
            errorCode: "element_not_visible",
            error: "Target element has zero layout size.",
          };
        }
      }
      if (
        el.disabled === true ||
        el.getAttribute("aria-disabled") === "true" ||
        (typeof el.closest === "function" &&
          el.closest("fieldset[disabled]") &&
          !el.closest("fieldset[disabled] > legend"))
      ) {
        return { errorCode: "element_disabled", error: "Target element is disabled." };
      }
    }

    return { element: el };
  }

  function controlStateSnapshot(el) {
    if (!el) return null;
    let assoc = el;
    if (el.tagName === "LABEL" && el.control) {
      assoc = el.control;
    }
    return {
      checked: Boolean(assoc.checked),
      value: assoc.value !== undefined ? String(assoc.value) : null,
      open: Boolean(el.open),
      ariaExpanded: el.getAttribute("aria-expanded"),
      ariaPressed: el.getAttribute("aria-pressed"),
      ariaSelected: el.getAttribute("aria-selected"),
      selectedIndex: assoc.selectedIndex !== undefined ? assoc.selectedIndex : null,
    };
  }

  function controlStateChanged(a, b) {
    if (!a || !b) return false;
    return (
      a.checked !== b.checked ||
      a.value !== b.value ||
      a.open !== b.open ||
      a.ariaExpanded !== b.ariaExpanded ||
      a.ariaPressed !== b.ariaPressed ||
      a.ariaSelected !== b.ariaSelected ||
      a.selectedIndex !== b.selectedIndex
    );
  }

  function setNativeValue(el, value) {
    const proto =
      el.tagName === "TEXTAREA"
        ? globalThis.HTMLTextAreaElement?.prototype
        : el.tagName === "INPUT"
          ? globalThis.HTMLInputElement?.prototype
          : null;
    const desc = proto ? Object.getOwnPropertyDescriptor(proto, "value") : null;
    if (desc && typeof desc.set === "function") {
      desc.set.call(el, value);
    } else {
      el.value = value;
    }
  }

  function resolveKeyDescriptor(rawKey) {
    const key = String(rawKey || "");
    const normalized = key.toLowerCase();
    const table = {
      enter: { key: "Enter", code: "Enter", keyCode: 13 },
      return: { key: "Enter", code: "Enter", keyCode: 13 },
      escape: { key: "Escape", code: "Escape", keyCode: 27 },
      esc: { key: "Escape", code: "Escape", keyCode: 27 },
      tab: { key: "Tab", code: "Tab", keyCode: 9 },
      backspace: { key: "Backspace", code: "Backspace", keyCode: 8 },
      delete: { key: "Delete", code: "Delete", keyCode: 46 },
      arrowup: { key: "ArrowUp", code: "ArrowUp", keyCode: 38 },
      arrowdown: { key: "ArrowDown", code: "ArrowDown", keyCode: 40 },
      arrowleft: { key: "ArrowLeft", code: "ArrowLeft", keyCode: 37 },
      arrowright: { key: "ArrowRight", code: "ArrowRight", keyCode: 39 },
      home: { key: "Home", code: "Home", keyCode: 36 },
      end: { key: "End", code: "End", keyCode: 35 },
      pageup: { key: "PageUp", code: "PageUp", keyCode: 33 },
      pagedown: { key: "PageDown", code: "PageDown", keyCode: 34 },
      space: { key: " ", code: "Space", keyCode: 32 },
      " ": { key: " ", code: "Space", keyCode: 32 },
    };
    if (table[normalized]) return table[normalized];
    if (key.length === 1) {
      const upper = key.toUpperCase();
      const ch = upper.charCodeAt(0);
      const code =
        ch >= 65 && ch <= 90
          ? `Key${upper}`
          : ch >= 48 && ch <= 57
            ? `Digit${upper}`
            : key;
      return { key, code, keyCode: ch };
    }
    return { key, code: key, keyCode: 0 };
  }

  function submitOrActivateOnEnter(target) {
    if (!target || target.nodeType !== Node.ELEMENT_NODE) return;
    if (target.form) {
      if (typeof target.form.requestSubmit === "function") {
        target.form.requestSubmit();
      } else if (typeof target.form.submit === "function") {
        target.form.submit();
      }
      return;
    }
    if (
      target.tagName === "BUTTON" ||
      (target.tagName === "A" && target.hasAttribute("href")) ||
      target.getAttribute("role") === "button" ||
      target.getAttribute("role") === "link"
    ) {
      target.click();
    }
  }

  async function act(params) {
    if (!FOCUSING_ACTIONS.has(String(params?.action || ""))) return performAction(params);
    focusingActions += 1;
    try {
      // The page may have focused something, as autofocus does, without WebKit
      // telling it so. Catch up first, or its blur would be missed as well.
      const current = deepActiveElement();
      if (current) watchShadowRoots(current);
      if (current && current !== toldFocused) sendFocusEvent("focus", current, null);
      return await performAction(params);
    } finally {
      focusingActions -= 1;
    }
  }

  async function performAction(params) {
    const action = String(params?.action || "");

    if (action === "click") {
      const resolved = resolveActTarget(params, {
        requireTarget: true,
        checkInteractable: true,
      });
      if (resolved.errorCode) {
        return { ok: false, errorCode: resolved.errorCode, error: resolved.error };
      }
      const el = resolved.element;
      const beforeHref = location.href;
      const beforeActive = document.activeElement;
      const beforeScrollX = window.scrollX;
      const beforeScrollY = window.scrollY;
      const beforeState = controlStateSnapshot(el);
      let domMutated = false;
      let observer = null;
      try {
        observer = new MutationObserver(() => {
          domMutated = true;
        });
        const root = document.documentElement || document;
        observer.observe(root, {
          childList: true,
          subtree: true,
          attributes: true,
          characterData: true,
        });
      } catch (_e) {}

      const rect = el.getBoundingClientRect();
      const clientX = rect.left + rect.width / 2;
      const clientY = rect.top + rect.height / 2;
      const buttonName = String(params?.button || "left").toLowerCase();
      let buttonCode = 0;
      let buttonsMask = 1;
      if (buttonName === "left") {
        buttonCode = 0;
        buttonsMask = 1;
      } else if (buttonName === "middle") {
        buttonCode = 1;
        buttonsMask = 4;
      } else if (buttonName === "right") {
        buttonCode = 2;
        buttonsMask = 2;
      } else {
        if (observer) observer.disconnect();
        return {
          ok: false,
          errorCode: "invalid_action",
          error: `Unsupported mouse button: ${buttonName}`,
        };
      }
      const rawCount = Number(params?.clickCount ?? params?.click_count ?? 1) || 1;
      const clickCount = rawCount >= 2 ? 2 : 1;

      const dispatchMousePhase = (detail) => {
        const evInit = {
          bubbles: true,
          cancelable: true,
          view: window,
          clientX,
          clientY,
          detail,
          button: buttonCode,
          buttons: buttonsMask,
        };
        if (typeof PointerEvent === "function") {
          el.dispatchEvent(
            new PointerEvent("pointerdown", { ...evInit, pointerId: 1, isPrimary: true }),
          );
        }
        el.dispatchEvent(new MouseEvent("mousedown", evInit));
        if (typeof PointerEvent === "function") {
          el.dispatchEvent(
            new PointerEvent("pointerup", { ...evInit, pointerId: 1, isPrimary: true }),
          );
        }
        el.dispatchEvent(new MouseEvent("mouseup", { ...evInit, buttons: 0 }));
        if (buttonName === "right") {
          el.dispatchEvent(new MouseEvent("contextmenu", { ...evInit, buttons: 0 }));
        } else if (buttonName === "middle") {
          el.dispatchEvent(new MouseEvent("auxclick", { ...evInit, buttons: 0 }));
        } else {
          el.click();
        }
      };

      try {
        el.focus({ preventScroll: true });
      } catch (_e) {}
      if (buttonName === "left" && clickCount === 2) {
        dispatchMousePhase(1);
        dispatchMousePhase(2);
        el.dispatchEvent(
          new MouseEvent("dblclick", {
            bubbles: true,
            cancelable: true,
            view: window,
            clientX,
            clientY,
            detail: 2,
            button: 0,
            buttons: 0,
          }),
        );
      } else {
        dispatchMousePhase(1);
      }

      await new Promise((resolve) => setTimeout(resolve, 40));
      if (observer) observer.disconnect();

      const afterState = controlStateSnapshot(el);
      const changed =
        domMutated ||
        location.href !== beforeHref ||
        document.activeElement !== beforeActive ||
        window.scrollX !== beforeScrollX ||
        window.scrollY !== beforeScrollY ||
        controlStateChanged(beforeState, afterState);

      return {
        ok: true,
        noObservableChange: !changed,
      };
    }

    if (action === "type") {
      const resolved = resolveActTarget(params, {
        requireTarget: true,
        checkInteractable: true,
      });
      if (resolved.errorCode) {
        return { ok: false, errorCode: resolved.errorCode, error: resolved.error };
      }
      const el = resolved.element;
      if (el.readOnly === true || el.getAttribute("aria-readonly") === "true") {
        return { errorCode: "element_disabled", error: "Target element is read-only.", ok: false };
      }
      const text = typeof params?.text === "string" ? params.text : "";
      const clear = Boolean(params?.clear);
      const submit = Boolean(params?.submit);
      try {
        el.focus({ preventScroll: true });
      } catch (_e) {}

      if (el.tagName === "INPUT" || el.tagName === "TEXTAREA") {
        if (el.tagName === "INPUT" && (el.type || "").toLowerCase() === "file") {
          return {
            ok: false,
            errorCode: "element_not_editable",
            error: "Cannot type into a file input element.",
          };
        }
        const nextVal = clear ? text : String(el.value || "") + text;
        setNativeValue(el, nextVal);
        el.dispatchEvent(new Event("input", { bubbles: true }));
        el.dispatchEvent(new Event("change", { bubbles: true }));
      } else if (el.tagName === "SELECT") {
        const opts = Array.from(el.options || []);
        const match = opts.find((o) => o.value === text || collapseWhitespace(o.textContent, 200) === text);
        if (!match) {
          return {
            ok: false,
            errorCode: "element_not_found",
            error: `Option not found in select element: ${text}`,
          };
        }
        match.selected = true;
        el.dispatchEvent(new Event("input", { bubbles: true }));
        el.dispatchEvent(new Event("change", { bubbles: true }));
      } else if (el.isContentEditable) {
        const nextVal = clear ? text : String(el.textContent || "") + text;
        el.textContent = nextVal;
        el.dispatchEvent(new Event("input", { bubbles: true }));
      } else {
        return {
          ok: false,
          errorCode: "element_not_editable",
          error: "Target element does not accept text input.",
        };
      }

      if (submit) {
        const downEv = new KeyboardEvent("keydown", {
          key: "Enter",
          code: "Enter",
          keyCode: 13,
          which: 13,
          bubbles: true,
          cancelable: true,
        });
        const notPrevented = el.dispatchEvent(downEv);
        el.dispatchEvent(
          new KeyboardEvent("keypress", {
            key: "Enter",
            code: "Enter",
            keyCode: 13,
            which: 13,
            bubbles: true,
            cancelable: true,
          }),
        );
        el.dispatchEvent(
          new KeyboardEvent("keyup", {
            key: "Enter",
            code: "Enter",
            keyCode: 13,
            which: 13,
            bubbles: true,
            cancelable: true,
          }),
        );
        if (notPrevented) {
          submitOrActivateOnEnter(el);
        }
      }

      return { ok: true };
    }

    if (action === "press_key") {
      const resolved = resolveActTarget(params, {
        requireTarget: false,
        checkInteractable: Boolean(params?.ref || params?.selector),
      });
      if (resolved.errorCode) {
        return { ok: false, errorCode: resolved.errorCode, error: resolved.error };
      }
      const target = resolved.element || document.activeElement || document.body || document.documentElement;
      if (!target) {
        return { ok: false, errorCode: "element_not_found", error: "No target element for key press." };
      }
      if (resolved.element) {
        try {
          resolved.element.focus({ preventScroll: true });
        } catch (_e) {}
      }
      const desc = resolveKeyDescriptor(params?.key);
      if (!desc.key) {
        return { ok: false, errorCode: "invalid_action", error: "Key name must not be empty." };
      }
      const rawModifiers = Array.isArray(params?.modifiers) ? params.modifiers : [];
      const mods = new Set(rawModifiers.map((m) => String(m).toLowerCase()));
      const evInit = {
        key: desc.key,
        code: desc.code,
        keyCode: desc.keyCode,
        which: desc.keyCode,
        shiftKey: mods.has("shift"),
        ctrlKey: mods.has("ctrl"),
        altKey: mods.has("alt"),
        metaKey: mods.has("meta"),
        bubbles: true,
        cancelable: true,
      };
      const notPrevented = target.dispatchEvent(new KeyboardEvent("keydown", evInit));
      if (desc.key === "Enter" || desc.key.length === 1) {
        target.dispatchEvent(new KeyboardEvent("keypress", evInit));
      }
      target.dispatchEvent(new KeyboardEvent("keyup", evInit));
      if (notPrevented && desc.key === "Enter") {
        submitOrActivateOnEnter(target);
      } else if (
        notPrevented &&
        desc.key === " " &&
        (target.tagName === "BUTTON" ||
          (target.tagName === "INPUT" &&
            (target.type === "checkbox" || target.type === "radio" || target.type === "button")))
      ) {
        target.click();
      }
      return { ok: true };
    }

    if (action === "scroll") {
      const resolved = resolveActTarget(params, {
        requireTarget: false,
        checkInteractable: false,
      });
      if (resolved.errorCode) {
        return { ok: false, errorCode: resolved.errorCode, error: resolved.error };
      }
      const dx = Number(params?.deltaX ?? params?.delta_x ?? 0) || 0;
      const dy = Number(params?.deltaY ?? params?.delta_y ?? 0) || 0;
      const to = typeof params?.to === "string" ? params.to.toLowerCase() : null;
      const el = resolved.element;
      if (el) {
        try {
          el.scrollIntoView({ block: "center", inline: "center", behavior: "instant" });
        } catch (_e) {}
        const elScrollable = el.scrollHeight > el.clientHeight || el.scrollWidth > el.clientWidth;
        if (to === "top" || to === "bottom") {
          if (elScrollable) {
            el.scrollTo({
              top: to === "top" ? 0 : el.scrollHeight,
              behavior: "instant",
            });
          } else {
            const maxH = Math.max(
              document.documentElement?.scrollHeight || 0,
              document.body?.scrollHeight || 0,
            );
            window.scrollTo({
              top: to === "top" ? 0 : maxH,
              behavior: "instant",
            });
          }
        } else if (dx !== 0 || dy !== 0) {
          if (elScrollable) {
            el.scrollBy({ left: dx, top: dy, behavior: "instant" });
          } else {
            window.scrollBy({ left: dx, top: dy, behavior: "instant" });
          }
        }
      } else if (to === "top" || to === "bottom") {
        const maxH = Math.max(
          document.documentElement?.scrollHeight || 0,
          document.body?.scrollHeight || 0,
        );
        window.scrollTo({
          top: to === "top" ? 0 : maxH,
          behavior: "instant",
        });
      } else {
        window.scrollBy({ left: dx, top: dy, behavior: "instant" });
      }
      return { ok: true };
    }

    if (action === "wait") {
      const selector =
        typeof params?.selector === "string" && params.selector.length > 0 ? params.selector : null;
      const text = typeof params?.text === "string" && params.text.length > 0 ? params.text : null;
      if (!selector && !text) {
        return { ok: false, errorCode: "invalid_action", error: "wait requires selector or text." };
      }
      const timeoutMs = Math.max(
        50,
        Math.min(30000, Number(params?.timeoutMs ?? params?.timeout_ms ?? 10000) || 10000),
      );
      const deadline = Date.now() + timeoutMs;

      const checkReady = () => {
        if (selector) {
          let matched = null;
          try {
            matched = document.querySelector(selector);
          } catch (err) {
            return {
              errorCode: "element_not_found",
              error: `Invalid selector: ${err && err.message ? err.message : String(err)}`,
            };
          }
          if (!matched) return { matched: false };
          const style = getComputedStyle(matched);
          if (
            matched.hasAttribute("hidden") ||
            matched.getAttribute("aria-hidden") === "true" ||
            (style && (style.display === "none" || style.visibility === "hidden" || style.opacity === "0"))
          ) {
            return { matched: false };
          }
          if (text) {
            const inner = String(matched.innerText || matched.textContent || "");
            return { matched: inner.includes(text) };
          }
          return { matched: true };
        }
        const bodyText = String((document.body && (document.body.innerText || document.body.textContent)) || "");
        return { matched: bodyText.includes(text) };
      };

      while (true) {
        const probe = checkReady();
        if (probe.errorCode) {
          return { ok: false, errorCode: probe.errorCode, error: probe.error };
        }
        if (probe.matched) {
          return { ok: true, matched: true, timedOut: false };
        }
        if (Date.now() >= deadline) {
          return { ok: true, matched: false, timedOut: true };
        }
        await new Promise((resolve) => setTimeout(resolve, 50));
      }
    }

    return { ok: false, errorCode: "invalid_action", error: `Unsupported DOM action: ${action}` };
  }

  globalThis.__rakuInspector = {
    snapshot,
    selection,
    selectorRect,
    pickerStart,
    pickerStep,
    pickerConfirm,
    pickerCancel,
    act,
  };
})();
