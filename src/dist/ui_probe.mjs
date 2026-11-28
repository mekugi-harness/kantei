import {createRequire} from "node:module"; const require=createRequire(import.meta.url);
import{existsSync as f,readdirSync as x,readFileSync as k}from"node:fs";import{createRequire as R}from"node:module";import{homedir as C}from"node:os";import{join as h,resolve as m}from"node:path";function M(){return new Promise((o,e)=>{let s=[];process.stdin.on("data",n=>s.push(n)),process.stdin.on("end",()=>o(Buffer.concat(s).toString("utf8"))),process.stdin.on("error",e)})}function A(o,e){let s=[],n=r=>{let l=m(r);s.includes(l)||s.push(l)};process.env.PLAYWRIGHT_CORE_PATH?.trim()&&n(process.env.PLAYWRIGHT_CORE_PATH.trim());let i=h(process.env.PLAYWRIGHT_BROWSERS_PATH||h(C(),".cache","ms-playwright"),".links");if(f(i))try{for(let r of x(i))try{let l=k(h(i,r),"utf8").trim();l&&f(l)&&n(l)}catch{}}catch{}let a=[];if(e)for(let r of e)r?.trim()&&a.push(r.trim());if(process.env.NODE_PATH)for(let r of process.env.NODE_PATH.split(":"))r.trim()&&a.push(r.trim());a.push(process.cwd()),o&&a.push(o);for(let r of a){try{let u=R(h(m(r),"package.json"));n(u.resolve("playwright-core"))}catch{}let l=h(m(r),"playwright-core");f(l)&&n(l)}return s}function w(o){return R(import.meta.url)(o)}function T(o){if(!o)return null;let e=process.env.PLAYWRIGHT_BROWSERS_PATH||h(C(),".cache","ms-playwright");if(!f(e))return null;try{for(let s of x(e))if(s.startsWith("chromium_headless_shell-")){for(let n of[h(e,s,"chrome-linux","headless_shell"),h(e,s,"chrome-linux64","chrome-headless-shell")])if(f(n))return n}}catch{}return null}function E(o,e){let s=A(o,e),n=null;for(let i of s)try{let a=w(i);if(!a?.chromium||typeof a.chromium.executablePath!="function")continue;let r=a.chromium.executablePath();if(r&&f(r))return{ok:!0,playwright_path:i,chromium_path:r};let l=T(r);if(l)return{ok:!0,playwright_path:i,chromium_path:l};n||(n={playwright_path:i,chromium_path:r||""})}catch{}return n?{ok:!0,playwright_path:n.playwright_path,chromium_path:n.chromium_path}:{ok:!1,error:"playwright-core could not be resolved from Node search paths"}}async function W(o,e,s){let n=Date.now(),i=null;try{i=await w(o).chromium.launch({headless:!0,executablePath:e||void 0,timeout:s});let r=await i.newContext();return await(await r.newPage()).goto("about:blank",{timeout:s}),await r.close(),await i.close(),i=null,{ok:!0,elapsed_ms:Date.now()-n}}catch(a){if(i)try{await i.close()}catch{}return{ok:!1,elapsed_ms:Date.now()-n,error:a instanceof Error?a.message:String(a)}}}var $=String.raw`(() => {
  const vw = window.innerWidth || document.documentElement.clientWidth || 0;
  const vh = window.innerHeight || document.documentElement.clientHeight || 0;
  const scrollWidth = document.documentElement.scrollWidth || 0;
  const clientWidth = document.documentElement.clientWidth || 0;

  function cssPath(el) {
    if (!el || el.nodeType !== 1) return '';
    if (el.id) return '#' + el.id;
    const parts = [];
    let cur = el;
    for (let depth = 0; cur && cur.nodeType === 1 && depth < 4; depth++) {
      let seg = cur.tagName.toLowerCase();
      if (cur.classList && cur.classList.length > 0) {
        seg += '.' + Array.from(cur.classList).slice(0, 2).join('.');
      }
      parts.unshift(seg);
      cur = cur.parentElement;
    }
    return parts.join(' > ');
  }

  function isVisible(el) {
    let cur = el;
    while (cur && cur.nodeType === 1) {
      const style = window.getComputedStyle(cur);
      if (!style) return false;
      if (style.display === 'none' || style.visibility === 'hidden' || parseFloat(style.opacity || '1') === 0) {
        return false;
      }
      if (cur.getAttribute('aria-hidden') === 'true') return false;
      cur = cur.parentElement;
    }
    return true;
  }

  const offenders = [];
  if (scrollWidth > clientWidth + 1) {
    const all = document.querySelectorAll('body *');
    for (const el of all) {
      if (offenders.length >= 5) break;
      if (!isVisible(el)) continue;
      const rect = el.getBoundingClientRect();
      if (rect.width > 0 && rect.right > clientWidth + 1) {
        offenders.push(cssPath(el) + ' (right=' + Math.round(rect.right) + 'px)');
      }
    }
  }

  const clippedControls = [];
  const interactiveSelector = 'button, a[href], input:not([type="hidden"]), select, textarea, [role="button"], [role="link"], [tabindex]:not([tabindex="-1"])';
  const controls = Array.from(document.querySelectorAll(interactiveSelector));
  const visibleRects = [];

  for (const el of controls) {
    if (clippedControls.length >= 15) break;
    if (!isVisible(el)) continue;
    const rect = el.getBoundingClientRect();
    const sel = cssPath(el);

    if (rect.width <= 0.5 || rect.height <= 0.5) {
      clippedControls.push({
        selector: sel,
        reason: 'zero_sized',
        detail: 'size=' + rect.width.toFixed(1) + 'x' + rect.height.toFixed(1),
      });
      continue;
    }

    if (rect.left < -1 || rect.right > vw + 1) {
      clippedControls.push({
        selector: sel,
        reason: 'off_viewport',
        detail: 'rect=[' + Math.round(rect.left) + '..' + Math.round(rect.right) + '] vs vw=' + vw,
      });
      continue;
    }

    let parent = el.parentElement;
    let clippedByAncestor = false;
    while (parent && parent !== document.body) {
      const pStyle = window.getComputedStyle(parent);
      const ox = pStyle.overflowX;
      const oy = pStyle.overflowY;
      if (ox === 'hidden' || ox === 'clip' || oy === 'hidden' || oy === 'clip') {
        const pRect = parent.getBoundingClientRect();
        if (
          ((ox === 'hidden' || ox === 'clip') && (rect.right > pRect.right + 2 || rect.left < pRect.left - 2)) ||
          ((oy === 'hidden' || oy === 'clip') && (rect.bottom > pRect.bottom + 2 || rect.top < pRect.top - 2))
        ) {
          clippedControls.push({
            selector: sel,
            reason: 'ancestor_clipped',
            detail: 'clipped by ' + cssPath(parent),
          });
          clippedByAncestor = true;
          break;
        }
      }
      parent = parent.parentElement;
    }
    if (!clippedByAncestor) {
      visibleRects.push({ el, sel, rect });
    }
  }

  for (let i = 0; i < visibleRects.length && clippedControls.length < 15; i++) {
    for (let j = i + 1; j < visibleRects.length && clippedControls.length < 15; j++) {
      const a = visibleRects[i];
      const b = visibleRects[j];
      if (a.el.contains(b.el) || b.el.contains(a.el)) continue;
      const xOverlap = Math.max(0, Math.min(a.rect.right, b.rect.right) - Math.max(a.rect.left, b.rect.left));
      const yOverlap = Math.max(0, Math.min(a.rect.bottom, b.rect.bottom) - Math.max(a.rect.top, b.rect.top));
      const inter = xOverlap * yOverlap;
      const minArea = Math.min(a.rect.width * a.rect.height, b.rect.width * b.rect.height);
      if (minArea > 0 && inter / minArea > 0.5) {
        clippedControls.push({
          selector: a.sel,
          reason: 'overlapping',
          detail: 'overlaps ' + b.sel + ' by ' + Math.round((inter / minArea) * 100) + '%',
        });
      }
    }
  }

  function parseRgba(str) {
    const m = /rgba?\(\s*(\d+(?:\.\d+)?)\s*,\s*(\d+(?:\.\d+)?)\s*,\s*(\d+(?:\.\d+)?)(?:\s*,\s*(\d+(?:\.\d+)?))?\s*\)/.exec(str || '');
    if (!m) return null;
    return [parseFloat(m[1]), parseFloat(m[2]), parseFloat(m[3]), m[4] !== undefined ? parseFloat(m[4]) : 1];
  }

  function composite(fg, bg) {
    const a = fg[3];
    return [
      fg[0] * a + bg[0] * (1 - a),
      fg[1] * a + bg[1] * (1 - a),
      fg[2] * a + bg[2] * (1 - a),
      1,
    ];
  }

  function effectiveBg(el) {
    const layers = [];
    let cur = el;
    while (cur && cur.nodeType === 1) {
      const bg = parseRgba(window.getComputedStyle(cur).backgroundColor);
      if (bg && bg[3] > 0) {
        layers.push(bg);
        if (bg[3] >= 0.999) break;
      }
      cur = cur.parentElement;
    }
    let acc = [255, 255, 255, 1];
    for (let i = layers.length - 1; i >= 0; i--) {
      acc = composite(layers[i], acc);
    }
    return acc;
  }

  function relLum(rgb) {
    const chan = rgb.slice(0, 3).map((v) => {
      const s = v / 255;
      return s <= 0.03928 ? s / 12.92 : Math.pow((s + 0.055) / 1.055, 2.4);
    });
    return 0.2126 * chan[0] + 0.7152 * chan[1] + 0.0722 * chan[2];
  }

  function contrastRatio(c1, c2) {
    const l1 = relLum(c1);
    const l2 = relLum(c2);
    const hi = Math.max(l1, l2);
    const lo = Math.min(l1, l2);
    return (hi + 0.05) / (lo + 0.05);
  }

  const lowContrast = [];
  const seenContrast = new Set();
  const candidates = document.querySelectorAll('body *');
  for (const el of candidates) {
    if (lowContrast.length >= 15) break;
    if (el.tagName === 'SCRIPT' || el.tagName === 'STYLE' || el.tagName === 'NOSCRIPT') continue;
    let directText = '';
    for (const node of el.childNodes) {
      if (node.nodeType === 3) directText += node.textContent || '';
    }
    directText = directText.trim();
    if (!directText) continue;
    if (!isVisible(el)) continue;
    const style = window.getComputedStyle(el);
    const rect = el.getBoundingClientRect();
    if (rect.width <= 0.5 || rect.height <= 0.5) continue;

    const fgRaw = parseRgba(style.color);
    if (!fgRaw) continue;
    const bg = effectiveBg(el);
    const fg = fgRaw[3] < 0.999 ? composite(fgRaw, bg) : fgRaw;
    const ratio = contrastRatio(fg, bg);
    const fontSize = parseFloat(style.fontSize || '16');
    const fontWeight = parseInt(style.fontWeight || '400', 10) || 400;
    const isLarge = fontSize >= 24 || (fontSize >= 18.66 && fontWeight >= 700);
    const required = isLarge ? 3.0 : 4.5;

    if (ratio < required) {
      const sel = cssPath(el);
      const key = sel + '|' + style.color + '|' + Math.round(bg[0]) + ',' + Math.round(bg[1]) + ',' + Math.round(bg[2]);
      if (seenContrast.has(key)) continue;
      seenContrast.add(key);
      lowContrast.push({
        selector: sel,
        text_sample: directText.slice(0, 40),
        ratio: Math.round(ratio * 100) / 100,
        required,
        fg: style.color,
        bg: 'rgb(' + Math.round(bg[0]) + ', ' + Math.round(bg[1]) + ', ' + Math.round(bg[2]) + ')',
      });
    }
  }

  return {
    horizontal_overflow: {
      overflow: scrollWidth > clientWidth + 1,
      scroll_width: scrollWidth,
      client_width: clientWidth,
      offenders,
    },
    clipped_controls: clippedControls,
    low_contrast: lowContrast,
  };
})()`;async function q(o){let e=Math.max(5e3,o.timeout_ms??3e4),s=Date.now()+e,n=()=>Math.max(0,s-Date.now()),i=[],a=null;try{a=await w(o.playwright_path).chromium.launch({headless:!0,executablePath:o.chromium_path||void 0,timeout:Math.min(n(),15e3)});for(let l of o.viewports){if(n()<1e3)throw new Error(`UI audit exceeded cumulative budget (${e}ms)`);let u=`${l.name} (${l.width}x${l.height})`,y=await a.newContext({viewport:{width:l.width,height:l.height},reducedMotion:"reduce"});try{for(let d of o.routes){let b=n();if(b<1e3)throw new Error(`UI audit exceeded cumulative budget (${e}ms)`);let _=new URL(d,o.ready_url).toString(),c=await y.newPage(),v=[],P=[],g=[];c.on("console",t=>{t.type()==="error"&&v.push(t.text())}),c.on("pageerror",t=>{P.push(t.message||String(t))}),c.on("response",t=>{t.status()>=400&&g.push(`HTTP ${t.status()} ${t.url()}`)}),c.on("requestfailed",t=>{let S=t.failure()?.errorText||"request failed";g.push(`FAILED (${S}) ${t.url()}`)});try{await c.goto(_,{waitUntil:"networkidle",timeout:Math.min(b,5e3)})}catch{let t=n();if(t<500)throw new Error(`UI audit timed out loading ${d}`);await c.goto(_,{waitUntil:"load",timeout:Math.min(t,1e4)})}try{await c.addStyleTag({content:"*, *::before, *::after { animation-duration: 0s !important; animation-delay: 0s !important; transition-duration: 0s !important; transition-delay: 0s !important; }"})}catch{}await c.screenshot({animations:"disabled",timeout:Math.min(Math.max(n(),1e3),1e4)});let p=await c.evaluate($);for(let t of v.slice(0,10))i.push({kind:"console_error",severity:"high",route:d,viewport:u,summary:`Console error: ${t.slice(0,200)}`});for(let t of P.slice(0,10))i.push({kind:"page_error",severity:"high",route:d,viewport:u,summary:`Uncaught page error: ${t.slice(0,200)}`});for(let t of g.slice(0,10))i.push({kind:"failed_request",severity:"high",route:d,viewport:u,summary:`Failed network request: ${t.slice(0,200)}`});p.horizontal_overflow.overflow&&i.push({kind:"horizontal_overflow",severity:"medium",route:d,viewport:u,summary:`Horizontal overflow detected (scrollWidth=${p.horizontal_overflow.scroll_width}px > clientWidth=${p.horizontal_overflow.client_width}px)`,details:p.horizontal_overflow.offenders.length>0?`Offending elements: ${p.horizontal_overflow.offenders.join(", ")}`:void 0});for(let t of p.clipped_controls)i.push({kind:"clipped_control",severity:"medium",route:d,viewport:u,selector:t.selector,summary:`Interactive control issue (${t.reason}): ${t.selector}`,details:t.detail});for(let t of p.low_contrast)i.push({kind:"low_contrast",severity:"low",route:d,viewport:u,selector:t.selector,summary:`Low WCAG AA text contrast (${t.ratio}:1 < ${t.required}:1) on "${t.text_sample}"`,details:`fg=${t.fg}, bg=${t.bg}`});await c.close()}}finally{await y.close()}}return await a.close(),a=null,{ok:!0,findings:i}}catch(r){if(a)try{await a.close()}catch{}return{ok:!1,findings:i,error:r instanceof Error?r.message:String(r)}}}async function B(){let o=await M(),e=JSON.parse(o);if(e.mode==="resolve")process.stdout.write(JSON.stringify(E(e.repo_dir,e.extra_search_dirs)));else if(e.mode==="launch_probe"){let s=await W(e.playwright_path,e.chromium_path,e.timeout_ms??5e3);process.stdout.write(JSON.stringify(s))}else if(e.mode==="audit"){let s=await q(e);process.stdout.write(JSON.stringify(s))}else process.stdout.write(JSON.stringify({ok:!1,error:"unknown ui_probe mode"}))}(import.meta.url===`file://${process.argv[1]}`||process.argv[1]?.endsWith(".mjs"))&&B().catch(o=>{process.stdout.write(JSON.stringify({ok:!1,error:o instanceof Error?o.message:String(o)})),process.exitCode=1});export{$ as DOM_AUDIT_SCRIPT};
