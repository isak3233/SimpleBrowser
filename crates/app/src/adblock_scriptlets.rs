//! Clean-room MIT-licensed adblock scriptlets for main-world pre-page injection.
//!
//! No third-party scriptlet source code is embedded. Each scriptlet starts with
//! `function sb...(` on line 1 so `adblock-rust` invokes it as a function-style resource.

use adblock::resources::{MimeType, PermissionMask, Resource, ResourceType};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use sha2::{Digest, Sha256};

/// Permission bit granted to trusted filter lists (uBlock Origin lists and SimpleBrowser's
/// embedded list) for scriptlets that rewrite responses or guard DOM insertion methods.
pub const TRUSTED_SCRIPTLET_PERMISSION: PermissionMask = PermissionMask::from_bits(0b0000_0001);

const FN_MATCH_UTILS: &str = r#"function sbParseMatcher(raw) {
  if (raw === undefined || raw === null || raw === '') return () => true;
  let pat = String(raw);
  if (pat.startsWith('url:')) pat = pat.slice(4);
  if (pat === '' || pat === '*') return () => true;
  if (pat.startsWith('/')) {
    const end = pat.lastIndexOf('/');
    if (end > 0) {
      const body = pat.slice(1, end);
      const flags = pat.slice(end + 1);
      if (/^[dgimsuvy]*$/.test(flags)) {
        try {
          const re = new RegExp(body, flags);
          return (s) => {
            re.lastIndex = 0;
            return re.test(String(s || ''));
          };
        } catch (_) {
          return () => false;
        }
      }
    }
  }
  return (s) => String(s || '').includes(pat);
}
function sbExtractUrlPattern(args) {
  if (!Array.isArray(args) || args.length === 0) return '';
  for (let i = 0; i < args.length; i++) {
    if (args[i] === 'propsToMatch' && i + 1 < args.length && args[i + 1]) {
      return String(args[i + 1]);
    }
  }
  for (let i = 0; i < args.length; i++) {
    const v = args[i];
    if (v !== undefined && v !== null && String(v) !== '') return String(v);
  }
  return '';
}
function sbReplaceText(text, rawPattern, replacement) {
  const src = String(text || '');
  if (!rawPattern) return src;
  const pat = String(rawPattern);
  const repl = replacement === undefined || replacement === null ? '' : String(replacement);
  if (pat.startsWith('/')) {
    const end = pat.lastIndexOf('/');
    if (end > 0) {
      const body = pat.slice(1, end);
      const flags = pat.slice(end + 1);
      if (/^[dgimsuvy]*$/.test(flags)) {
        try {
          const re = new RegExp(body, flags);
          return src.replace(re, repl);
        } catch (_) {
          return src;
        }
      }
    }
  }
  return src.split(pat).join(repl);
}"#;

const FN_JSON_UTILS: &str = r#"function sbPathExists(obj, parts, idx) {
  if (!obj || typeof obj !== 'object' || idx >= parts.length) return false;
  const seg = parts[idx];
  const isWild = seg === '[]' || seg === '[-]' || seg === '*';
  const last = idx === parts.length - 1;
  if (isWild) {
    if (Array.isArray(obj)) {
      if (last) return obj.length > 0;
      for (let i = 0; i < obj.length; i++) {
        if (sbPathExists(obj[i], parts, idx + 1)) return true;
      }
      return false;
    }
    const keys = Object.keys(obj);
    if (last) return keys.length > 0;
    for (let i = 0; i < keys.length; i++) {
      if (sbPathExists(obj[keys[i]], parts, idx + 1)) return true;
    }
    return false;
  }
  if (!Object.prototype.hasOwnProperty.call(obj, seg)) return false;
  if (last) return true;
  return sbPathExists(obj[seg], parts, idx + 1);
}
function sbDeletePath(obj, parts, idx) {
  if (!obj || typeof obj !== 'object' || idx >= parts.length) return;
  const seg = parts[idx];
  const isWild = seg === '[]' || seg === '[-]' || seg === '*';
  const last = idx === parts.length - 1;
  if (isWild) {
    if (Array.isArray(obj)) {
      if (last) return;
      for (let i = 0; i < obj.length; i++) {
        sbDeletePath(obj[i], parts, idx + 1);
      }
      return;
    }
    const keys = Object.keys(obj);
    for (let i = 0; i < keys.length; i++) {
      const k = keys[i];
      if (last) {
        delete obj[k];
      } else {
        sbDeletePath(obj[k], parts, idx + 1);
      }
    }
    return;
  }
  if (!Object.prototype.hasOwnProperty.call(obj, seg)) return;
  if (last) {
    delete obj[seg];
  } else {
    sbDeletePath(obj[seg], parts, idx + 1);
  }
}
function sbPruneJson(obj, rawPrune, rawNeedles) {
  if (!obj || typeof obj !== 'object' || !rawPrune) return obj;
  const needles = rawNeedles ? String(rawNeedles).trim().split(/\s+/).filter(Boolean) : [];
  for (let i = 0; i < needles.length; i++) {
    if (!sbPathExists(obj, needles[i].split('.'), 0)) return obj;
  }
  const paths = String(rawPrune).trim().split(/\s+/).filter(Boolean);
  for (let i = 0; i < paths.length; i++) {
    sbDeletePath(obj, paths[i].split('.'), 0);
  }
  return obj;
}"#;

const JS_SET_CONSTANT: &str = r#"function sbSetConstant(chain, rawValue) {
  if (!chain || typeof chain !== 'string') return;
  const parts = chain.split('.');
  if (parts.length === 0) return;
  for (let i = 0; i < parts.length; i++) {
    const p = parts[i];
    if (!p || p === '__proto__' || p === 'prototype' || p === 'constructor') return;
  }
  let val;
  if (rawValue === 'undefined') val = undefined;
  else if (rawValue === 'false') val = false;
  else if (rawValue === 'true') val = true;
  else if (rawValue === 'null') val = null;
  else if (rawValue === '' || rawValue === 'emptyStr') val = '';
  else if (rawValue === 'noopFunc') val = () => {};
  else if (rawValue === 'trueFunc') val = () => true;
  else if (rawValue === 'falseFunc') val = () => false;
  else if (rawValue === 'emptyObj') val = {};
  else if (rawValue === 'emptyArr') val = [];
  else if (typeof rawValue === 'string' && /^-?\d+(\.\d+)?$/.test(rawValue)) {
    const n = Number(rawValue);
    if (!Number.isFinite(n) || n < -32767 || n > 32767) return;
    val = n;
  } else {
    return;
  }
  const trap = (owner, idx) => {
    if (!owner || (typeof owner !== 'object' && typeof owner !== 'function')) return;
    const prop = parts[idx];
    if (idx === parts.length - 1) {
      try {
        const desc = Object.getOwnPropertyDescriptor(owner, prop);
        if (desc && !desc.configurable) return;
        Object.defineProperty(owner, prop, {
          configurable: true,
          enumerable: desc ? desc.enumerable : true,
          get() { return val; },
          set() {},
        });
      } catch (_) {}
      return;
    }
    try {
      const prev = Object.getOwnPropertyDescriptor(owner, prop);
      if (prev && !prev.configurable) {
        const existing = owner[prop];
        if (existing && typeof existing === 'object') trap(existing, idx + 1);
        return;
      }
      if (prev && (prev.get || prev.set)) {
        const origGet = prev.get;
        const origSet = prev.set;
        try {
          const existing = origGet ? origGet.call(owner) : undefined;
          if (existing && typeof existing === 'object') trap(existing, idx + 1);
        } catch (_) {}
        Object.defineProperty(owner, prop, {
          configurable: true,
          enumerable: prev.enumerable,
          get() {
            const v = origGet ? origGet.call(this) : undefined;
            if (v && typeof v === 'object') trap(v, idx + 1);
            return v;
          },
          set(v) {
            if (v && typeof v === 'object') trap(v, idx + 1);
            if (origSet) origSet.call(this, v);
          },
        });
        return;
      }
      let cur = owner[prop];
      if (cur && typeof cur === 'object') trap(cur, idx + 1);
      Object.defineProperty(owner, prop, {
        configurable: true,
        enumerable: prev ? prev.enumerable : true,
        get() { return cur; },
        set(v) {
          cur = v;
          if (v && typeof v === 'object') trap(v, idx + 1);
        },
      });
    } catch (_) {}
  };
  trap(window, 0);
}"#;

const JS_JSON_PRUNE: &str = r#"function sbJsonPrune(rawPrune, rawNeedles) {
  if (!rawPrune || typeof JSON !== 'object' || typeof JSON.parse !== 'function') return;
  JSON.parse = new Proxy(JSON.parse, {
    apply(target, thisArg, args) {
      const res = Reflect.apply(target, thisArg, args);
      try {
        return sbPruneJson(res, rawPrune, rawNeedles);
      } catch (_) {
        return res;
      }
    },
  });
}"#;

const JS_JSON_PRUNE_FETCH: &str = r#"function sbJsonPruneFetch(rawPrune, rawNeedles) {
  if (!rawPrune || typeof window.fetch !== 'function' || typeof Response !== 'function') return;
  const extra = Array.prototype.slice.call(arguments, 2);
  const matcher = sbParseMatcher(sbExtractUrlPattern(extra));
  window.fetch = new Proxy(window.fetch, {
    apply(target, thisArg, args) {
      let url = '';
      try {
        const input = args[0];
        url = typeof input === 'string'
          ? input
          : (input && typeof input.url === 'string' ? input.url : String(input || ''));
      } catch (_) {}
      if (!matcher(url)) return Reflect.apply(target, thisArg, args);
      return Reflect.apply(target, thisArg, args).then((res) => {
        if (!res || typeof res.text !== 'function') return res;
        return res.text().then((text) => {
          let body = text;
          try {
            const parsed = JSON.parse(text);
            const pruned = sbPruneJson(parsed, rawPrune, rawNeedles);
            body = JSON.stringify(pruned);
          } catch (_) {}
          try {
            const next = new Response(body, {
              status: res.status,
              statusText: res.statusText,
              headers: res.headers,
            });
            try {
              Object.defineProperty(next, 'url', { get() { return res.url; } });
              Object.defineProperty(next, 'type', { get() { return res.type; } });
            } catch (_) {}
            return next;
          } catch (_) {
            return res;
          }
        });
      });
    },
  });
}"#;

const JS_JSON_PRUNE_XHR: &str = r#"function sbJsonPruneXhr(rawPrune, rawNeedles) {
  if (!rawPrune || typeof XMLHttpRequest !== 'function') return;
  const extra = Array.prototype.slice.call(arguments, 2);
  const matcher = sbParseMatcher(sbExtractUrlPattern(extra));
  const proto = XMLHttpRequest.prototype;
  const origText = Object.getOwnPropertyDescriptor(proto, 'responseText');
  const origResp = Object.getOwnPropertyDescriptor(proto, 'response');
  if (!origText || !origResp) return;
  const stateMap = new WeakMap();
  proto.open = new Proxy(proto.open, {
    apply(target, thisArg, args) {
      try {
        const url = args[1] === undefined || args[1] === null ? '' : String(args[1]);
        stateMap.set(thisArg, { matched: matcher(url), done: false, text: null, obj: null });
      } catch (_) {}
      return Reflect.apply(target, thisArg, args);
    },
  });
  proto.send = new Proxy(proto.send, {
    apply(target, thisArg, args) {
      const entry = stateMap.get(thisArg);
      if (entry && entry.matched) {
        const compute = (xhr) => {
          if (entry.done) return;
          if (xhr.readyState !== 4) return;
          entry.done = true;
          try {
            const rt = xhr.responseType;
            if (rt === '' || rt === 'text') {
              const raw = origText.get.call(xhr);
              const parsed = JSON.parse(raw);
              const pruned = sbPruneJson(parsed, rawPrune, rawNeedles);
              entry.text = JSON.stringify(pruned);
              entry.obj = entry.text;
            } else if (rt === 'json') {
              const rawObj = origResp.get.call(xhr);
              entry.obj = sbPruneJson(rawObj, rawPrune, rawNeedles);
            }
          } catch (_) {
            entry.done = false;
          }
        };
        try {
          Object.defineProperty(thisArg, 'responseText', {
            configurable: true,
            get() {
              if (this.readyState !== 4) return origText.get.call(this);
              compute(this);
              return entry.text !== null ? entry.text : origText.get.call(this);
            },
          });
          Object.defineProperty(thisArg, 'response', {
            configurable: true,
            get() {
              if (this.readyState !== 4) return origResp.get.call(this);
              compute(this);
              return entry.obj !== null ? entry.obj : origResp.get.call(this);
            },
          });
        } catch (_) {}
      }
      return Reflect.apply(target, thisArg, args);
    },
  });
}"#;

const JS_NANO_STB: &str = r#"function sbNanoStb(rawNeedle, rawDelay, rawBoost) {
  if (typeof window.setTimeout !== 'function') return;
  const matcher = sbParseMatcher(rawNeedle);
  const matchAnyDelay = !rawDelay || rawDelay === '*';
  const targetDelay = matchAnyDelay ? 0 : Number(rawDelay);
  const boost = rawBoost === undefined || rawBoost === '' ? 0.05 : Number(rawBoost);
  if (!Number.isFinite(boost) || boost <= 0) return;
  window.setTimeout = new Proxy(window.setTimeout, {
    apply(target, thisArg, args) {
      try {
        const fn = args[0];
        const delay = Number(args[1] || 0);
        const delayOk = matchAnyDelay || delay === targetDelay;
        if (delayOk && matcher(String(fn))) {
          args[1] = Math.max(0, Math.round(delay * boost));
        }
      } catch (_) {}
      return Reflect.apply(target, thisArg, args);
    },
  });
}"#;

const JS_NO_SETTIMEOUT_IF: &str = r#"function sbNoSetTimeoutIf(rawNeedle, rawDelay) {
  if (typeof window.setTimeout !== 'function') return;
  const matcher = sbParseMatcher(rawNeedle);
  const matchAnyDelay = rawDelay === undefined || rawDelay === '' || rawDelay === '*';
  const targetDelay = matchAnyDelay ? 0 : Number(rawDelay);
  window.setTimeout = new Proxy(window.setTimeout, {
    apply(target, thisArg, args) {
      try {
        const fn = args[0];
        const delay = Number(args[1] || 0);
        const delayOk = matchAnyDelay || delay === targetDelay;
        if (delayOk && matcher(String(fn))) {
          args[0] = () => {};
        }
      } catch (_) {}
      return Reflect.apply(target, thisArg, args);
    },
  });
}"#;

const JS_ABORT_ON_PROPERTY_READ: &str = r#"function sbAbortOnPropertyRead(chain) {
  if (!chain || typeof chain !== 'string') return;
  const parts = chain.split('.');
  if (parts.length === 0) return;
  for (let i = 0; i < parts.length; i++) {
    const p = parts[i];
    if (!p || p === '__proto__' || p === 'prototype' || p === 'constructor') return;
  }
  const sentinel = '__sbAbort_' + Math.random().toString(36).slice(2);
  window.addEventListener('error', (ev) => {
    try {
      const msg = ev && ev.message ? String(ev.message) : '';
      if (msg.includes(sentinel)) {
        ev.preventDefault();
        ev.stopPropagation();
      }
    } catch (_) {}
  }, true);
  const abort = () => { throw new ReferenceError(sentinel); };
  const trap = (owner, idx) => {
    if (!owner || (typeof owner !== 'object' && typeof owner !== 'function')) return;
    const prop = parts[idx];
    if (idx === parts.length - 1) {
      try {
        Object.defineProperty(owner, prop, {
          configurable: true,
          get: abort,
          set() {},
        });
      } catch (_) {}
      return;
    }
    try {
      let cur = owner[prop];
      if (cur && typeof cur === 'object') trap(cur, idx + 1);
      Object.defineProperty(owner, prop, {
        configurable: true,
        get() { return cur; },
        set(v) {
          cur = v;
          if (v && typeof v === 'object') trap(v, idx + 1);
        },
      });
    } catch (_) {}
  };
  trap(window, 0);
}"#;

const JS_ABORT_CURRENT_SCRIPT: &str = r#"function sbAbortCurrentScript(prop, rawNeedle) {
  if (!prop || prop === '__proto__' || prop === 'prototype' || prop === 'constructor') return;
  const matcher = sbParseMatcher(rawNeedle);
  const sentinel = '__sbAcs_' + Math.random().toString(36).slice(2);
  window.addEventListener('error', (ev) => {
    try {
      const msg = ev && ev.message ? String(ev.message) : '';
      if (msg.includes(sentinel)) {
        ev.preventDefault();
        ev.stopPropagation();
      }
    } catch (_) {}
  }, true);
  const check = () => {
    try {
      const cs = document.currentScript;
      const text = cs && typeof cs.textContent === 'string' ? cs.textContent : '';
      if (text && matcher(text)) throw new ReferenceError(sentinel);
    } catch (err) {
      if (err && String(err.message || '').includes(sentinel)) throw err;
    }
  };
  try {
    let cur = window[prop];
    Object.defineProperty(window, prop, {
      configurable: true,
      get() {
        check();
        return cur;
      },
      set(v) {
        check();
        cur = v;
      },
    });
  } catch (_) {}
}"#;

const JS_TRUSTED_REPLACE_FETCH: &str = r#"function sbTrustedReplaceFetch(rawPattern, rawReplacement) {
  if (!rawPattern || typeof window.fetch !== 'function' || typeof Response !== 'function') return;
  const extra = Array.prototype.slice.call(arguments, 2);
  const matcher = sbParseMatcher(sbExtractUrlPattern(extra));
  window.fetch = new Proxy(window.fetch, {
    apply(target, thisArg, args) {
      let url = '';
      try {
        const input = args[0];
        url = typeof input === 'string'
          ? input
          : (input && typeof input.url === 'string' ? input.url : String(input || ''));
      } catch (_) {}
      if (!matcher(url)) return Reflect.apply(target, thisArg, args);
      return Reflect.apply(target, thisArg, args).then((res) => {
        if (!res || typeof res.text !== 'function') return res;
        return res.text().then((text) => {
          const replaced = sbReplaceText(text, rawPattern, rawReplacement || '');
          try {
            const next = new Response(replaced, {
              status: res.status,
              statusText: res.statusText,
              headers: res.headers,
            });
            try {
              Object.defineProperty(next, 'url', { get() { return res.url; } });
              Object.defineProperty(next, 'type', { get() { return res.type; } });
            } catch (_) {}
            return next;
          } catch (_) {
            return res;
          }
        });
      });
    },
  });
}"#;

const JS_TRUSTED_REPLACE_XHR: &str = r#"function sbTrustedReplaceXhr(rawPattern, rawReplacement) {
  if (!rawPattern || typeof XMLHttpRequest !== 'function') return;
  const extra = Array.prototype.slice.call(arguments, 2);
  const matcher = sbParseMatcher(sbExtractUrlPattern(extra));
  const proto = XMLHttpRequest.prototype;
  const origText = Object.getOwnPropertyDescriptor(proto, 'responseText');
  const origResp = Object.getOwnPropertyDescriptor(proto, 'response');
  if (!origText || !origResp) return;
  const stateMap = new WeakMap();
  proto.open = new Proxy(proto.open, {
    apply(target, thisArg, args) {
      try {
        const url = args[1] === undefined || args[1] === null ? '' : String(args[1]);
        stateMap.set(thisArg, { matched: matcher(url), done: false, text: null, obj: null });
      } catch (_) {}
      return Reflect.apply(target, thisArg, args);
    },
  });
  proto.send = new Proxy(proto.send, {
    apply(target, thisArg, args) {
      const entry = stateMap.get(thisArg);
      if (entry && entry.matched) {
        const compute = (xhr) => {
          if (entry.done || xhr.readyState !== 4) return;
          entry.done = true;
          try {
            const rt = xhr.responseType;
            if (rt === '' || rt === 'text') {
              const raw = origText.get.call(xhr);
              const replaced = sbReplaceText(raw, rawPattern, rawReplacement || '');
              entry.text = replaced;
              entry.obj = replaced;
            } else if (rt === 'json') {
              const rawObj = origResp.get.call(xhr);
              const replaced = sbReplaceText(JSON.stringify(rawObj), rawPattern, rawReplacement || '');
              entry.obj = JSON.parse(replaced);
            }
          } catch (_) {
            entry.done = false;
          }
        };
        try {
          Object.defineProperty(thisArg, 'responseText', {
            configurable: true,
            get() {
              if (this.readyState !== 4) return origText.get.call(this);
              compute(this);
              return entry.text !== null ? entry.text : origText.get.call(this);
            },
          });
          Object.defineProperty(thisArg, 'response', {
            configurable: true,
            get() {
              if (this.readyState !== 4) return origResp.get.call(this);
              compute(this);
              return entry.obj !== null ? entry.obj : origResp.get.call(this);
            },
          });
        } catch (_) {}
      }
      return Reflect.apply(target, thisArg, args);
    },
  });
}"#;

const JS_TRUSTED_PREVENT_DOM_BYPASS: &str = r#"function sbPreventDomBypass(methodChain, propName) {
  if (!methodChain || !propName) return;
  const parts = String(methodChain).split('.');
  if (parts.length < 2) return;
  for (let i = 0; i < parts.length; i++) {
    const p = parts[i];
    if (!p || p === '__proto__' || p === 'constructor') return;
  }
  let owner = window;
  for (let i = 0; i < parts.length - 1; i++) {
    owner = owner[parts[i]];
    if (!owner) return;
  }
  const method = parts[parts.length - 1];
  if (typeof owner[method] !== 'function') return;
  const applyGuard = (node) => {
    if (!node || node.nodeType !== 1) return;
    const frames = node.tagName === 'IFRAME'
      ? [node]
      : (typeof node.querySelectorAll === 'function' ? node.querySelectorAll('iframe') : []);
    for (let i = 0; i < frames.length; i++) {
      try {
        const cw = frames[i].contentWindow;
        if (cw && cw !== window && propName in window) {
          Object.defineProperty(cw, propName, {
            configurable: true,
            writable: true,
            value: window[propName],
          });
        }
      } catch (_) {}
    }
  };
  owner[method] = new Proxy(owner[method], {
    apply(target, thisArg, args) {
      const res = Reflect.apply(target, thisArg, args);
      try {
        if (args.length > 0) applyGuard(args[0]);
      } catch (_) {}
      return res;
    },
  });
}"#;

fn fn_dep(name: &str, js: &str) -> Resource {
    Resource {
        name: name.to_string(),
        aliases: Vec::new(),
        kind: ResourceType::Mime(MimeType::FnJavascript),
        content: BASE64_STANDARD.encode(js.as_bytes()),
        dependencies: Vec::new(),
        permission: PermissionMask::default(),
    }
}

fn scriptlet(
    name: &str,
    aliases: &[&str],
    deps: &[&str],
    permission: PermissionMask,
    js: &str,
) -> Resource {
    Resource {
        name: name.to_string(),
        aliases: aliases.iter().map(|s| (*s).to_string()).collect(),
        kind: ResourceType::Template,
        content: BASE64_STANDARD.encode(js.as_bytes()),
        dependencies: deps.iter().map(|s| (*s).to_string()).collect(),
        permission,
    }
}

/// Returns SimpleBrowser's clean-room MIT-licensed scriptlet resources.
pub fn builtin_scriptlet_resources() -> Vec<Resource> {
    let untrusted = PermissionMask::default();
    vec![
        fn_dep("sb-match-utils.fn", FN_MATCH_UTILS),
        fn_dep("sb-json-utils.fn", FN_JSON_UTILS),
        scriptlet("set-constant.js", &["set.js"], &[], untrusted, JS_SET_CONSTANT),
        scriptlet("json-prune.js", &[], &["sb-json-utils.fn"], untrusted, JS_JSON_PRUNE),
        scriptlet(
            "json-prune-fetch-response.js",
            &[],
            &["sb-match-utils.fn", "sb-json-utils.fn"],
            untrusted,
            JS_JSON_PRUNE_FETCH,
        ),
        scriptlet(
            "json-prune-xhr-response.js",
            &[],
            &["sb-match-utils.fn", "sb-json-utils.fn"],
            untrusted,
            JS_JSON_PRUNE_XHR,
        ),
        scriptlet(
            "nano-setTimeout-booster.js",
            &["nano-stb.js"],
            &["sb-match-utils.fn"],
            untrusted,
            JS_NANO_STB,
        ),
        scriptlet(
            "no-setTimeout-if.js",
            &["nostif.js", "setTimeout-defuser.js"],
            &["sb-match-utils.fn"],
            untrusted,
            JS_NO_SETTIMEOUT_IF,
        ),
        scriptlet(
            "abort-on-property-read.js",
            &["aopr.js"],
            &[],
            untrusted,
            JS_ABORT_ON_PROPERTY_READ,
        ),
        scriptlet(
            "abort-current-script.js",
            &["acs.js"],
            &["sb-match-utils.fn"],
            untrusted,
            JS_ABORT_CURRENT_SCRIPT,
        ),
        scriptlet(
            "trusted-replace-fetch-response.js",
            &["trusted-rpfr.js"],
            &["sb-match-utils.fn"],
            TRUSTED_SCRIPTLET_PERMISSION,
            JS_TRUSTED_REPLACE_FETCH,
        ),
        scriptlet(
            "trusted-replace-xhr-response.js",
            &[],
            &["sb-match-utils.fn"],
            TRUSTED_SCRIPTLET_PERMISSION,
            JS_TRUSTED_REPLACE_XHR,
        ),
        scriptlet(
            "trusted-prevent-dom-bypass.js",
            &[],
            &[],
            TRUSTED_SCRIPTLET_PERMISSION,
            JS_TRUSTED_PREVENT_DOM_BYPASS,
        ),
    ]
}

/// Wraps an expanded scriptlet bundle in an exact-hostname and per-document idempotency guard
/// for safe main-world pre-page registration via `AddScriptToExecuteOnDocumentCreated`.
///
/// Returns `(host, wrapped_js, sha256_hash)`.
pub fn wrap_scriptlet_for_host(url: &str, raw_script: &str) -> Option<(String, String, [u8; 32])> {
    if raw_script.trim().is_empty() {
        return None;
    }
    let parsed = url::Url::parse(url).ok()?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    let host_json = serde_json::to_string(&host).ok()?;
    let raw_digest = Sha256::digest(raw_script.as_bytes());
    let mut short_hex = String::with_capacity(16);
    for b in &raw_digest[..8] {
        use std::fmt::Write;
        let _ = write!(short_hex, "{b:02x}");
    }

    let wrapped = format!(
        "(()=>{{'use strict';try{{if((location.hostname||'').toLowerCase()!=={host_json})return;const __k='__sbScr_{short_hex}';if(window[__k])return;Object.defineProperty(window,__k,{{value:true,configurable:false,enumerable:false}});}}catch(_){{return;}}\n{raw_script}\n}})();"
    );
    let mut hash = [0u8; 32];
    hash.copy_from_slice(&Sha256::digest(wrapped.as_bytes()));
    Some((host, wrapped, hash))
}

#[cfg(test)]
mod tests {
    use super::*;
    use adblock::Engine;
    use adblock::lists::{FilterSet, ParseOptions};

    fn engine_with_rules(rules: &str, trusted: bool) -> Engine {
        let mut set = FilterSet::new(false);
        let opts = ParseOptions {
            permissions: if trusted {
                TRUSTED_SCRIPTLET_PERMISSION
            } else {
                PermissionMask::default()
            },
            ..Default::default()
        };
        set.add_filter_list(rules.to_string(), opts);
        let mut engine = Engine::new_with_filter_set(set);
        engine.use_resources(builtin_scriptlet_resources());
        engine
    }

    #[test]
    fn youtube_rules_expand_in_trusted_lists_and_block_privileged_in_untrusted() {
        let rules = r#"
www.youtube.com##+js(set, ytInitialPlayerResponse.adPlacements, undefined)
www.youtube.com##+js(json-prune, playerResponse.adPlacements adSlots)
www.youtube.com##+js(json-prune-fetch-response, adPlacements adSlots, , propsToMatch, /\/player(\?|$)/)
www.youtube.com##+js(json-prune-xhr-response, adPlacements adSlots, , propsToMatch, /\/player(?:\?.+)?$/)
www.youtube.com##+js(nano-stb, [native code], 17000, 0.001)
www.youtube.com##+js(trusted-rpfr, '"adPlacements"', '"no_ads"', player?)
www.youtube.com##+js(trusted-replace-xhr-response, '"adSlots"', '"no_ads"', /\/player/)
www.youtube.com##+js(trusted-prevent-dom-bypass, Node.prototype.appendChild, fetch)
"#;

        let trusted = engine_with_rules(rules, true);
        let yt = trusted
            .url_cosmetic_resources("https://www.youtube.com/watch?v=dQw4w9WgXcQ")
            .injected_script;
        assert!(yt.contains("sbSetConstant("), "{yt}");
        assert!(yt.contains("sbJsonPrune("), "{yt}");
        assert!(yt.contains("sbJsonPruneFetch("), "{yt}");
        assert!(yt.contains("sbJsonPruneXhr("), "{yt}");
        assert!(yt.contains("sbNanoStb("), "{yt}");
        assert!(yt.contains("sbTrustedReplaceFetch("), "{yt}");
        assert!(yt.contains("sbTrustedReplaceXhr("), "{yt}");
        assert!(yt.contains("sbPreventDomBypass("), "{yt}");
        assert!(
            trusted
                .url_cosmetic_resources("https://example.com/")
                .injected_script
                .trim()
                .is_empty()
        );

        let untrusted = engine_with_rules(rules, false);
        let yt_untrusted = untrusted
            .url_cosmetic_resources("https://www.youtube.com/watch?v=dQw4w9WgXcQ")
            .injected_script;
        assert!(yt_untrusted.contains("sbSetConstant("));
        assert!(yt_untrusted.contains("sbJsonPrune("));
        assert!(yt_untrusted.contains("sbNanoStb("));
        assert!(!yt_untrusted.contains("sbTrustedReplaceFetch("));
        assert!(!yt_untrusted.contains("sbTrustedReplaceXhr("));
        assert!(!yt_untrusted.contains("sbPreventDomBypass("));
    }

    #[test]
    fn wrap_scriptlet_guards_exact_host_and_rejects_non_http() {
        assert!(wrap_scriptlet_for_host("simple://newtab", "window.x=1;").is_none());
        assert!(wrap_scriptlet_for_host("https://www.youtube.com/", "   ").is_none());

        let (h1, js1, hash1) =
            wrap_scriptlet_for_host("https://WWW.YouTube.COM/watch?v=1", "window.a=1;").unwrap();
        let (h2, js2, hash2) =
            wrap_scriptlet_for_host("https://www.youtube.com/shorts/abc", "window.a=1;").unwrap();
        assert_eq!(h1, "www.youtube.com");
        assert_eq!(h2, "www.youtube.com");
        assert_eq!(js1, js2);
        assert_eq!(hash1, hash2);
        assert!(js1.contains("location.hostname||'').toLowerCase()!==\"www.youtube.com\""));
        assert!(js1.contains("__sbScr_"));
    }
}
