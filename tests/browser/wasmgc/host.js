// A browser host for a program compiled with `alm make --target=wasm-gc`.
//
// The module owns the program: the virtual DOM, its diff, the update loop.
// It cannot touch the page, so it imports the few things it needs done to it
// (`dom_*`: make this subtree, set this attribute, listen for this event) and
// to the world (`host_*`: timers, frames, the address bar, HTTP, ports), and
// exports what the host calls back (`alm_event`, `alm_tick`, ...). Strings
// cross through the module's linear memory; an event crosses as JSON.
//
//   const app = await AlmWasm.start(bytesOrResponse, { node, flags, ports });
//   app.ports.name.subscribe(fn); app.ports.name.send(value);
//
// `node` is replaced by the program's view, as `Elm.Main.init({ node })` does.
// `ports` names the program's ports (the module does not list them).
//
// `flags` is what `init` is handed, as `Elm.Main.init({ flags })` takes it:
// a value JSON can say. Flags that are not of the type the program's `main`
// gives them stop it here, with what elm says of them.
//
// What a module does not ask of a host yet, so this one cannot give it: an
// HTTP request that is more than a GET of a URL, and moving through history
// from the program (`Browser.Navigation.back`).
(function (global) {
  'use strict';

  const HTML = 'http://www.w3.org/1999/xhtml';
  // What elm's runtime never lets a program make, whatever it was handed: a
  // `script` element, an `on…` attribute, `innerHTML`, a `javascript:` URL.
  // The module asks for what the program said, so the host is where it stops.
  const RE_SCRIPT = /^script$/i;
  const RE_ON_FORMACTION = /^(on|formAction$)/i;
  const RE_JS_HTML = /^\s*(j\s*a\s*v\s*a\s*s\s*c\s*r\s*i\s*p\s*t\s*:|d\s*a\s*t\s*a\s*:\s*t\s*e\s*x\s*t\s*\/\s*h\s*t\s*m\s*l\s*(,|;))/i;
  const XSS = 'javascript:alert("This is an XSS vector. Please use ports or web components instead.")';
  const safeTag = (tag) => (RE_SCRIPT.test(tag) ? 'p' : tag);
  const safeKey = (key) => (RE_ON_FORMACTION.test(key) || key === 'innerHTML' || key === 'outerHTML' ? 'data-' + key : key);
  const safeValue = (value) => (typeof value === 'string' && RE_JS_HTML.test(value) ? XSS : value);
  // A property a program names where the attribute has another name.
  const ATTRIBUTE = { className: 'class', htmlFor: 'for' };
  // What of an event a decoder can read. A decoder is a function, so what it
  // will ask for is not known before it runs: the event crosses as a copy of
  // its plain values, of these of its target's, and of its touches'.
  const TARGET = [
    'value', 'checked', 'id', 'name', 'type', 'tagName', 'className', 'selectedIndex', 'selectionStart',
    'selectionEnd', 'valueAsNumber', 'scrollTop', 'scrollLeft', 'scrollHeight', 'scrollWidth', 'clientHeight',
    'clientWidth', 'offsetHeight', 'offsetWidth', 'offsetLeft', 'offsetTop', 'innerText', 'textContent',
    'validationMessage', 'href', 'src', 'duration', 'currentTime', 'paused', 'ended', 'naturalWidth',
    'naturalHeight', 'open', 'hash',
  ];
  function plain(value) {
    const kind = typeof value;
    return value === null || kind === 'string' || kind === 'boolean' || (kind === 'number' && isFinite(value));
  }
  function copyElement(element) {
    if (!element || typeof element !== 'object') return null;
    const out = {};
    for (let i = 0; i < TARGET.length; i++) {
      let value;
      try { value = element[TARGET[i]]; } catch (e) { continue; }
      if (plain(value) && value !== undefined) out[TARGET[i]] = value;
    }
    if (element.dataset) out.dataset = Object.assign({}, element.dataset);
    if (element.files) out.files = Array.prototype.map.call(element.files, (f) => ({ name: f.name, size: f.size, type: f.type, lastModified: f.lastModified }));
    if (element.selectedOptions) out.selectedOptions = Array.prototype.map.call(element.selectedOptions, (o) => ({ value: o.value, text: o.text, index: o.index }));
    return out;
  }
  function copyPlain(object) {
    const out = {};
    for (const key in object) {
      let value;
      try { value = object[key]; } catch (e) { continue; }
      if (plain(value)) out[key] = value;
    }
    return out;
  }
  function copyEvent(event) {
    const out = copyPlain(event);
    out.target = copyElement(event.target);
    out.currentTarget = event.currentTarget === event.target ? out.target : copyElement(event.currentTarget);
    if (event.relatedTarget) out.relatedTarget = copyElement(event.relatedTarget);
    for (const list of ['touches', 'changedTouches', 'targetTouches']) {
      if (event[list]) out[list] = Array.prototype.map.call(event[list], copyPlain);
    }
    if (event.detail !== undefined && typeof event.detail === 'object') {
      try { out.detail = JSON.parse(JSON.stringify(event.detail)); } catch (e) { /* not a value */ }
    }
    return out;
  }

  function prepare(options) {
    options = options || {};
    const doc = options.document || document;
    const win = doc.defaultView || global;
    const encoder = new TextEncoder();
    const decoder = new TextDecoder();
    const nodes = [null]; // handle 0 is no node
    let mounted = null, memory = null, instance = null, exports = null;
    let intervals = [], documentListeners = [], frames = [];
    const str = (at, length) => decoder.decode(new Uint8Array(memory.buffer, at, length));
    const reg = (node) => { nodes.push(node); node.__h = nodes.length - 1; return nodes.length - 1; };

    // The module's inbound region is the first 64 KiB of its memory: what the
    // host hands it (an event, a port's value, a response) is written there.
    const INBOUND = 65536;
    function inbound(text, at, limit) {
      let bytes = encoder.encode(text);
      if (bytes.length > limit) bytes = encoder.encode('null');
      new Uint8Array(memory.buffer, at, bytes.length).set(bytes);
      return bytes.length;
    }
    // The same for a text of any length, where the module is told the place:
    // one too long for the region goes in memory the host adds for it, past
    // what the module had. The module reads what it is handed before it does
    // anything else, and keeps nothing in its memory between calls, so the
    // place is good for the call and is used again by the next long text.
    let long = 0, longSize = 0;
    function hand(text, at, limit) {
      const bytes = encoder.encode(text);
      if (bytes.length > limit) {
        if (bytes.length > longSize) {
          const pages = Math.ceil(bytes.length / 65536);
          long = memory.buffer.byteLength;
          longSize = pages * 65536;
          memory.grow(pages);
        }
        at = long;
      }
      new Uint8Array(memory.buffer, at, bytes.length).set(bytes);
      return [at, bytes.length];
    }

    // A removed subtree gives back its handles here and its handlers in the
    // module. Those are freed after the call that removed it has returned:
    // the module is in the middle of a render when it asks for the removal.
    const pendingFree = [];
    function releaseHandles(node) {
      if (node.__h != null) { nodes[node.__h] = null; node.__h = null; }
      if (node.__almhids) for (let i = 0; i < node.__almhids.length; i++) pendingFree.push(node.__almhids[i]);
      if (node.__reg) { const kids = node.childNodes; for (let i = 0; i < kids.length; i++) releaseHandles(kids[i]); }
    }
    function freeNodeWalk(node) {
      if (!node) return;
      if (node.__almhids) for (let i = 0; i < node.__almhids.length; i++) pendingFree.push(node.__almhids[i]);
      const kids = node.childNodes;
      if (kids) for (let i = 0; i < kids.length; i++) freeNodeWalk(kids[i]);
      if (node.__h != null) { nodes[node.__h] = null; node.__h = null; }
    }
    function freeNode(node) {
      if (!node) return;
      if (node.__hidLo != null) {
        for (let h = node.__hidLo; h < node.__hidHi; h++) pendingFree.push(h);
        node.__hidLo = null;
        releaseHandles(node);
      } else {
        freeNodeWalk(node);
      }
    }
    function flushFree() {
      const CHUNK = 4096;
      for (let off = 0; off < pendingFree.length; off += CHUNK) {
        const n = Math.min(CHUNK, pendingFree.length - off);
        const mem = new Int32Array(memory.buffer, 0, n);
        for (let i = 0; i < n; i++) mem[i] = pendingFree[off + i];
        exports.alm_free_handlers(0, n);
      }
      pendingFree.length = 0;
    }
    // Every call into the module goes through here.
    function enter(call) {
      try { return call(); } finally { flushFree(); }
    }

    function attachListener(node, name, hid) {
      (node.__almhids || (node.__almhids = [])).push(hid);
      const handler = (event) => {
        const [at, length] = hand(JSON.stringify(copyEvent(event)), 0, INBOUND);
        const flags = enter(() => exports.alm_event(hid, at, length)) | 0;
        if (flags & 1) event.preventDefault();
        if (flags & 2) event.stopPropagation();
      };
      node.addEventListener(name, handler);
      (node.__evt || (node.__evt = {}))[name] = { handler, hid };
    }

    // An attribute the module sets. `value` and `checked` are what the user
    // sees only as properties: the attributes are the values a form resets to.
    // A property given as a string comes as an attribute too: one with a
    // capital in its name that an HTML element has is set as the property.
    function setAttribute(node, key, value) {
      key = safeKey(key);
      value = safeValue(value);
      if (key === 'value') {
        if (node.value !== value) node.value = value;
      } else if (ATTRIBUTE[key]) {
        node.setAttribute(ATTRIBUTE[key], value);
      } else if (node.namespaceURI === HTML && key !== key.toLowerCase() && key in node) {
        node[key] = value;
      } else {
        node.setAttribute(key, value);
      }
    }
    function removeAttribute(node, key) {
      key = safeKey(key);
      if (key === 'value') node.value = '';
      else if (typeof node[key] === 'boolean') node[key] = false;
      else if (node.namespaceURI === HTML && key !== key.toLowerCase() && key in node && typeof node[key] === 'string') node[key] = '';
      node.removeAttribute(ATTRIBUTE[key] || key);
    }
    function setProperty(node, key, value) {
      node[safeKey(key)] = safeValue(value);
    }

    // A subtree, from the module's description of it: 0 END, 1 OPEN <tag>,
    // 2 CLOSE, 3 TEXT <s>, 4 ATTR <k> <v>, 5 STYLE <k> <v>, 6 PROP <name>,
    // 7 EVENT <name> <hid>, 8 OPEN_NS <namespace> <tag>, 9 PROP_OFF <name>, 10 PROP_JSON <name>
    // <json>. One call for the whole of it.
    function domBuild(at) {
      const bytes = new Uint8Array(memory.buffer), view = new DataView(memory.buffer);
      let p = at;
      const u32 = () => { const v = view.getUint32(p, true); p += 4; return v; };
      const text = () => { const n = u32(); const s = decoder.decode(bytes.subarray(p, p + n)); p += n; return s; };
      const stack = [];
      let root = null, hidLo = -1, hidHi = -1;
      const put = (node) => { if (stack.length) stack[stack.length - 1].appendChild(node); else root = node; };
      for (;;) {
        const op = bytes[p++];
        if (op === 0) break;
        const top = stack[stack.length - 1];
        if (op === 1) { const element = doc.createElement(safeTag(text())); put(element); stack.push(element); }
        else if (op === 2) stack.pop();
        else if (op === 3) put(doc.createTextNode(text()));
        else if (op === 4) { const key = text(), value = text(); setAttribute(top, key, value); }
        else if (op === 5) { const key = text(), value = text(); top.style[key] = value; }
        else if (op === 6) top[text()] = true;
        else if (op === 8) { const namespace = text(); const element = doc.createElementNS(namespace, safeTag(text())); put(element); stack.push(element); }
        else if (op === 9) top[text()] = false;
        else if (op === 10) { const name = text(); setProperty(top, name, JSON.parse(text())); }
        else if (op === 7) {
          const name = text(), hid = u32();
          attachListener(top, name, hid);
          if (hidLo < 0) hidLo = hid;
          hidHi = hid + 1;
        }
      }
      if (hidLo >= 0) { root.__hidLo = hidLo; root.__hidHi = hidHi; }
      return reg(root);
    }

    // Ports, as `app.ports` of a program compiled to JavaScript.
    const ports = {};
    function port(name) {
      if (!ports[name]) {
        const subscribers = [];
        ports[name] = {
          subscribe: (fn) => { subscribers.push(fn); },
          unsubscribe: (fn) => { const at = subscribers.indexOf(fn); if (at >= 0) subscribers.splice(at, 1); },
          send: (value) => {
            const name_ = inbound(name, 0, 32768);
            const [at, length] = hand(JSON.stringify(value === undefined ? null : value), 32768, 32768);
            enter(() => exports.alm_port_in(0, name_, at, length));
          },
          __out: (json) => { const value = JSON.parse(json); subscribers.slice().forEach((fn) => fn(value)); },
        };
      }
      return ports[name];
    }
    (options.ports || []).forEach(port);

    // elm/regex, by the browser's RegExp. Offsets go back as bytes of UTF-8.
    const regexes = [];
    const utf8Length = (s) => encoder.encode(s).length;
    const grow = (end) => { const now = memory.buffer.byteLength; if (end > now) memory.grow(Math.ceil((end - now) / 65536)); };

    const env = {
      dom_create_element: (t, tl) => reg(doc.createElement(safeTag(str(t, tl)))),
      dom_create_text: (s, sl) => reg(doc.createTextNode(str(s, sl))),
      dom_set_attribute: (n, kp, kl, vp, vl) => setAttribute(nodes[n], str(kp, kl), str(vp, vl)),
      dom_set_style: (n, kp, kl, vp, vl) => { nodes[n].style[str(kp, kl)] = str(vp, vl); },
      dom_set_property: (n, p, l) => { nodes[n][str(p, l)] = true; },
      dom_set_json_property: (n, kp, kl, vp, vl) => setProperty(nodes[n], str(kp, kl), JSON.parse(str(vp, vl))),
      dom_append_child: (p, c) => { nodes[p].appendChild(nodes[c]); },
      dom_insert_before: (p, n, ref) => { nodes[p].insertBefore(nodes[n], nodes[ref]); },
      dom_add_event_listener: (n, np, nl, hid) => attachListener(nodes[n], str(np, nl), hid),
      dom_get_event_hid: (n, np, nl) => { const node = nodes[n], name = str(np, nl); return node.__evt && node.__evt[name] ? node.__evt[name].hid : -1; },
      dom_build: (at) => domBuild(at),
      dom_clear: (p) => { const parent = nodes[p]; let child; while ((child = parent.firstChild)) { parent.removeChild(child); freeNode(child); } },
      dom_mount: (r) => {
        mounted = nodes[r];
        if (options.node && options.node.parentNode) options.node.parentNode.replaceChild(mounted, options.node);
        else doc.body.appendChild(mounted);
      },
      dom_replace_root: (r) => {
        const parent = mounted ? mounted.parentNode : doc.body;
        if (mounted && parent) parent.replaceChild(nodes[r], mounted); else doc.body.appendChild(nodes[r]);
        mounted = nodes[r];
      },
      dom_child: (p, i) => { const parent = nodes[p]; parent.__reg = true; const child = parent.childNodes[i]; return child.__h != null ? child.__h : reg(child); },
      dom_set_text: (n, s, sl) => { nodes[n].textContent = str(s, sl); },
      dom_remove_attribute: (n, k, kl) => removeAttribute(nodes[n], str(k, kl)),
      dom_remove_child: (p, c) => { const child = nodes[c]; nodes[p].removeChild(child); freeNode(child); },
      dom_replace: (o, nw) => {
        const old = nodes[o];
        if (old.parentNode) old.parentNode.replaceChild(nodes[nw], old);
        if (old === mounted) mounted = nodes[nw];
        freeNode(old);
      },
      dom_remove_event_listener: (n, np, nl) => {
        const node = nodes[n], name = str(np, nl), had = node.__evt && node.__evt[name];
        if (!had) return -1;
        node.removeEventListener(name, had.handler);
        delete node.__evt[name];
        return had.hid;
      },

      host_port_out: (np, nl, jp, jl) => { const name = str(np, nl), json = str(jp, jl); win.setTimeout(() => port(name).__out(json), 0); },
      host_set_title: (p, l) => { doc.title = str(p, l); },
      host_http: (up, ul, request) => {
        const url = str(up, ul);
        const settle = (status, body) => {
          const [at, length] = hand(body, 0, INBOUND);
          enter(() => exports.alm_http_response(request, status, at, length));
        };
        win.fetch(url).then((response) => response.text().then((body) => settle(response.status, body)), () => settle(0, ''));
      },
      host_clear_timers: () => { intervals.forEach((id) => id != null && win.clearInterval(id)); intervals = []; },
      host_set_interval: (ms, slot) => { intervals[slot] = win.setInterval(() => enter(() => exports.alm_tick(slot, Date.now())), ms); },
      host_clear_interval: (slot) => { if (intervals[slot] != null) { win.clearInterval(intervals[slot]); intervals[slot] = null; } },
      host_set_timeout: (ms, slot) => { win.setTimeout(() => enter(() => exports.alm_task_resume(slot)), ms); },
      host_clear_dom: () => { documentListeners.forEach((l) => doc.removeEventListener(l.name, l.handler)); documentListeners = []; },
      host_add_dom: (np, nl, slot) => {
        const name = str(np, nl);
        const handler = (event) => {
          const [at, length] = hand(JSON.stringify(copyEvent(event)), 0, INBOUND);
          enter(() => exports.alm_dom_event(slot, at, length));
        };
        doc.addEventListener(name, handler);
        documentListeners.push({ name, handler });
      },
      host_clear_frames: () => { frames.forEach((id) => win.cancelAnimationFrame(id)); frames = []; },
      host_request_frame: (slot) => {
        let last = win.performance.now();
        const loop = () => {
          const now = win.performance.now(), delta = now - last;
          last = now;
          enter(() => exports.alm_frame(slot, delta, Date.now()));
          frames.push(win.requestAnimationFrame(loop));
        };
        frames.push(win.requestAnimationFrame(loop));
      },
      host_push_url: (p, l, replace) => {
        const url = new URL(str(p, l), win.location.href).href;
        if (replace) win.history.replaceState({}, '', url); else win.history.pushState({}, '', url);
      },
      host_get_url: (out) => inbound(win.location.href, out, 8192),
      host_load: (p, l) => { win.location.href = str(p, l); },

      math_sin: Math.sin, math_cos: Math.cos, math_tan: Math.tan, math_asin: Math.asin, math_acos: Math.acos,
      math_atan: Math.atan, math_log: Math.log, math_atan2: Math.atan2, math_pow: Math.pow,
      host_now: () => Date.now(),
      host_ftoa: (x, out) => { const bytes = encoder.encode(String(x)); new Uint8Array(memory.buffer, out, bytes.length).set(bytes); return bytes.length; },
      host_atof: (p, l, out) => {
        const s = str(p, l);
        if (s.length === 0 || /[\sxbo]/.test(s)) return 0;
        const n = +s;
        if (n !== n) return 0;
        new DataView(memory.buffer).setFloat64(out, n, true);
        return 1;
      },

      host_regex_compile: (pp, pl, flags) => {
        try {
          regexes.push(new RegExp(str(pp, pl), 'g' + ((flags & 1) ? 'i' : '') + ((flags & 2) ? 'm' : '')));
          return regexes.length - 1;
        } catch (e) {
          return -1;
        }
      },
      host_regex_find: (id, sp, sl, n, out) => {
        if (id < 0) return 0;
        const s = str(sp, sl), re = regexes[id];
        re.lastIndex = 0;
        let at = out, count = 0, m, prev = -1;
        const int = (v) => { grow(at + 4); new DataView(memory.buffer).setInt32(at, v, true); at += 4; };
        const text = (t) => { const b = encoder.encode(t); int(b.length); grow(at + b.length); new Uint8Array(memory.buffer, at, b.length).set(b); at += b.length; };
        while (count < n && (m = re.exec(s))) {
          if (prev === re.lastIndex) { re.lastIndex++; continue; }
          prev = re.lastIndex;
          int(utf8Length(s.slice(0, m.index)));
          text(m[0]);
          int(m.length - 1);
          for (let i = 1; i < m.length; i++) { if (m[i] == null) int(0); else { int(1); text(m[i]); } }
          count++;
        }
        return count;
      },
      host_regex_split: (id, sp, sl, n, out) => {
        const s = str(sp, sl), parts = [];
        if (id < 0) {
          parts.push(s);
        } else {
          const re = regexes[id];
          re.lastIndex = 0;
          let from = 0, left = n, m;
          while (left-- > 0 && (m = re.exec(s))) {
            parts.push(s.slice(from, m.index));
            from = re.lastIndex;
            if (m.index === re.lastIndex) re.lastIndex++;
          }
          parts.push(s.slice(from));
        }
        let at = out;
        for (const part of parts) {
          const b = encoder.encode(part);
          grow(at + 4 + b.length);
          new DataView(memory.buffer).setInt32(at, b.length, true);
          at += 4;
          new Uint8Array(memory.buffer, at, b.length).set(b);
          at += b.length;
        }
        return parts.length;
      },
    };

    return {
      env,
      run: (made) => {
        instance = made;
        exports = instance.exports;
        memory = exports.memory;
        {
          const [at, length] = hand(options.flags === undefined ? 'null' : JSON.stringify(options.flags), 0, INBOUND);
          if (exports.alm_browser_set_flags(at, length)) {
            const view = new DataView(memory.buffer);
            throw new Error('Problem with the flags given to your Elm program on initialization.\n\n' + str(view.getUint32(0, true), view.getUint32(4, true)));
          }
        }
        enter(() => exports.alm_browser_start());
        // A `Browser.application` is asked about a plain click on a link
        // before the browser follows it, and told when the address changes
        // under it (back, forward). A program of another kind does not hear
        // (`alm_url` answers 0), and the click is the browser's.
        doc.addEventListener('click', (event) => {
          if (event.defaultPrevented || event.button !== 0 || event.ctrlKey || event.metaKey || event.shiftKey) return;
          let link = event.target;
          while (link && link.tagName !== 'A') link = link.parentNode;
          if (!link || !link.href || link.hasAttribute('download') || link.getAttribute('target')) return;
          const here = link.href.indexOf(win.location.origin + '/') === 0;
          const length = inbound(link.href, 0, INBOUND);
          if (enter(() => exports.alm_url(here ? 1 : 2, 0, length))) event.preventDefault();
        });
        win.addEventListener('popstate', () => { enter(() => exports.alm_url(0, 0, 0)); });
        return { ports, instance };
      },
    };
  }

  // `source` is the module's bytes, or a `fetch` of them.
  async function start(source, options) {
    const host = prepare(options);
    const made = source instanceof Response || (source && typeof source.then === 'function')
      ? await WebAssembly.instantiateStreaming(source, { env: host.env })
      : await WebAssembly.instantiate(source, { env: host.env });
    return host.run(made.instance);
  }

  // The same without waiting, for a module small enough to compile where it
  // is asked for (a browser refuses a large one on its main thread).
  function startSync(bytes, options) {
    const host = prepare(options);
    return host.run(new WebAssembly.Instance(new WebAssembly.Module(bytes), { env: host.env }));
  }

  global.AlmWasm = { start, startSync };
})(typeof window !== 'undefined' ? window : globalThis);
