import {createRequire} from "node:module"; const require=createRequire(import.meta.url);
import{existsSync as p,readdirSync as P,readFileSync as x}from"node:fs";import{createRequire as v}from"node:module";import{homedir as R}from"node:os";import{join as h,resolve as g}from"node:path";function C(){return new Promise((i,n)=>{let o=[];process.stdin.on("data",e=>o.push(e)),process.stdin.on("end",()=>i(Buffer.concat(o).toString("utf8"))),process.stdin.on("error",n)})}function S(i,n){let o=[],e=r=>{let l=g(r);o.includes(l)||o.push(l)};process.env.PLAYWRIGHT_CORE_PATH?.trim()&&e(process.env.PLAYWRIGHT_CORE_PATH.trim());let s=[];if(i&&s.push(i),s.push(process.cwd()),n)for(let r of n)r?.trim()&&s.push(r.trim());if(process.env.NODE_PATH)for(let r of process.env.NODE_PATH.split(":"))r.trim()&&s.push(r.trim());for(let r of s){try{let u=v(h(g(r),"package.json"));e(u.resolve("playwright-core"))}catch{}let l=h(g(r),"playwright-core");p(l)&&e(l)}let a=h(process.env.PLAYWRIGHT_BROWSERS_PATH||h(R(),".cache","ms-playwright"),".links");if(p(a))try{for(let r of P(a))try{let l=x(h(a,r),"utf8").trim();l&&p(l)&&e(l)}catch{}}catch{}return o}function m(i){return v(import.meta.url)(i)}function k(i,n){let o=S(i,n),e=null;for(let s of o)try{let a=m(s);if(!a?.chromium||typeof a.chromium.executablePath!="function")continue;let r=a.chromium.executablePath();if(r&&p(r))return{ok:!0,playwright_path:s,chromium_path:r};e||(e={playwright_path:s,chromium_path:r||""})}catch{}return e?{ok:!0,playwright_path:e.playwright_path,chromium_path:e.chromium_path}:{ok:!1,error:"playwright-core could not be resolved from Node search paths"}}async function A(i,n){let o=Date.now(),e=null;try{e=await m(i).chromium.launch({headless:!0,timeout:n});let a=await e.newContext();return await(await a.newPage()).goto("about:blank",{timeout:n}),await a.close(),await e.close(),e=null,{ok:!0,elapsed_ms:Date.now()-o}}catch(s){if(e)try{await e.close()}catch{}return{ok:!1,elapsed_ms:Date.now()-o,error:s instanceof Error?s.message:String(s)}}}var T=`(() => {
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

  function isVisible(el, style) {
    if (!style) return false;
    if (style.display === 'none' || style.visibility === 'hidden' || parseFloat(style.opacity || '1') === 0) {
      return false;
    }
    if (el.getAttribute('aria-hidden') === 'true') return false;
    return true;
  }

  const offenders = [];
  if (scrollWidth > clientWidth + 1) {
    const all = document.querySelectorAll('body *');
    for (const el of all) {
      if (offenders.length >= 5) break;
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
    const style = window.getComputedStyle(el);
    if (!isVisible(el, style)) continue;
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
    const m = /rgba?(s*(d+(?:.d+)?)s*,s*(d+(?:.d+)?)s*,s*(d+(?:.d+)?)(?:s*,s*(d+(?:.d+)?))?s*)/.exec(str || '');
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
    const style = window.getComputedStyle(el);
    if (!isVisible(el, style)) continue;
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
})()`;async function M(i){let n=i.timeout_ms??3e4,o=[],e=null;try{e=await m(i.playwright_path).chromium.launch({headless:!0,timeout:Math.min(n,15e3)});for(let a of i.viewports){let r=`${a.name} (${a.width}x${a.height})`,l=await e.newContext({viewport:{width:a.width,height:a.height},reducedMotion:"reduce"});try{for(let u of i.routes){let w=new URL(u,i.ready_url).toString(),c=await l.newPage(),y=[],b=[],f=[];c.on("console",t=>{t.type()==="error"&&y.push(t.text())}),c.on("pageerror",t=>{b.push(t.message||String(t))}),c.on("response",t=>{t.status()>=400&&f.push(`HTTP ${t.status()} ${t.url()}`)}),c.on("requestfailed",t=>{let _=t.failure()?.errorText||"request failed";f.push(`FAILED (${_}) ${t.url()}`)});try{await c.goto(w,{waitUntil:"networkidle",timeout:n})}catch{await c.goto(w,{waitUntil:"load",timeout:n})}await c.addStyleTag({content:"*, *::before, *::after { animation-duration: 0s !important; animation-delay: 0s !important; transition-duration: 0s !important; transition-delay: 0s !important; }"}),await c.screenshot({animations:"disabled"});let d=await c.evaluate(T);for(let t of y.slice(0,10))o.push({kind:"console_error",severity:"high",route:u,viewport:r,summary:`Console error: ${t.slice(0,200)}`});for(let t of b.slice(0,10))o.push({kind:"page_error",severity:"high",route:u,viewport:r,summary:`Uncaught page error: ${t.slice(0,200)}`});for(let t of f.slice(0,10))o.push({kind:"failed_request",severity:"high",route:u,viewport:r,summary:`Failed network request: ${t.slice(0,200)}`});d.horizontal_overflow.overflow&&o.push({kind:"horizontal_overflow",severity:"medium",route:u,viewport:r,summary:`Horizontal overflow detected (scrollWidth=${d.horizontal_overflow.scroll_width}px > clientWidth=${d.horizontal_overflow.client_width}px)`,details:d.horizontal_overflow.offenders.length>0?`Offending elements: ${d.horizontal_overflow.offenders.join(", ")}`:void 0});for(let t of d.clipped_controls)o.push({kind:"clipped_control",severity:"medium",route:u,viewport:r,selector:t.selector,summary:`Interactive control issue (${t.reason}): ${t.selector}`,details:t.detail});for(let t of d.low_contrast)o.push({kind:"low_contrast",severity:"low",route:u,viewport:r,selector:t.selector,summary:`Low WCAG AA text contrast (${t.ratio}:1 < ${t.required}:1) on "${t.text_sample}"`,details:`fg=${t.fg}, bg=${t.bg}`});await c.close()}}finally{await l.close()}}return await e.close(),e=null,{ok:!0,findings:o}}catch(s){if(e)try{await e.close()}catch{}return{ok:!1,findings:o,error:s instanceof Error?s.message:String(s)}}}async function E(){let i=await C(),n=JSON.parse(i);if(n.mode==="resolve")process.stdout.write(JSON.stringify(k(n.repo_dir,n.extra_search_dirs)));else if(n.mode==="launch_probe"){let o=await A(n.playwright_path,n.timeout_ms??5e3);process.stdout.write(JSON.stringify(o))}else if(n.mode==="audit"){let o=await M(n);process.stdout.write(JSON.stringify(o))}else process.stdout.write(JSON.stringify({ok:!1,error:"unknown ui_probe mode"}))}E().catch(i=>{process.stdout.write(JSON.stringify({ok:!1,error:i instanceof Error?i.message:String(i)})),process.exitCode=1});
