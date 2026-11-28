import { existsSync, readdirSync, readFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { homedir } from 'node:os';
import { join, resolve } from 'node:path';

interface ViewportInput {
  name: string;
  width: number;
  height: number;
}

type ProbeRequest =
  | { mode: 'resolve'; repo_dir?: string; extra_search_dirs?: string[] }
  | { mode: 'launch_probe'; playwright_path: string; chromium_path?: string; timeout_ms?: number }
  | {
      mode: 'audit';
      playwright_path: string;
      chromium_path?: string;
      ready_url: string;
      routes: string[];
      viewports: ViewportInput[];
      timeout_ms?: number;
    };

interface PlaywrightConsoleMessage {
  type(): string;
  text(): string;
}

interface PlaywrightResponse {
  url(): string;
  status(): number;
}

interface PlaywrightRequest {
  url(): string;
  failure(): { errorText: string } | null;
}

interface PlaywrightPage {
  on(event: 'console', listener: (msg: PlaywrightConsoleMessage) => void): void;
  on(event: 'pageerror', listener: (err: Error) => void): void;
  on(event: 'response', listener: (res: PlaywrightResponse) => void): void;
  on(event: 'requestfailed', listener: (req: PlaywrightRequest) => void): void;
  goto(url: string, opts?: { waitUntil?: string; timeout?: number }): Promise<unknown>;
  addStyleTag(opts: { content: string }): Promise<unknown>;
  screenshot(opts?: { animations?: 'disabled' | 'allow'; timeout?: number }): Promise<Buffer>;
  evaluate<T>(fnOrExpr: string): Promise<T>;
  close(): Promise<void>;
}

interface PlaywrightContext {
  newPage(): Promise<PlaywrightPage>;
  close(): Promise<void>;
}

interface PlaywrightBrowser {
  newContext(opts?: {
    viewport?: { width: number; height: number };
    reducedMotion?: 'reduce' | 'no-preference';
  }): Promise<PlaywrightContext>;
  close(): Promise<void>;
}

interface PlaywrightCoreModule {
  chromium: {
    executablePath(): string;
    launch(opts?: {
      headless?: boolean;
      executablePath?: string;
      timeout?: number;
    }): Promise<PlaywrightBrowser>;
  };
}

interface DomAuditResult {
  horizontal_overflow: {
    overflow: boolean;
    scroll_width: number;
    client_width: number;
    offenders: string[];
  };
  clipped_controls: Array<{
    selector: string;
    reason: string;
    detail: string;
  }>;
  low_contrast: Array<{
    selector: string;
    text_sample: string;
    ratio: number;
    required: number;
    fg: string;
    bg: string;
  }>;
}

interface AuditFinding {
  kind:
    | 'console_error'
    | 'page_error'
    | 'failed_request'
    | 'horizontal_overflow'
    | 'clipped_control'
    | 'low_contrast';
  severity: 'high' | 'medium' | 'low';
  route: string;
  viewport: string;
  summary: string;
  selector?: string;
  details?: string;
}

function readStdin(): Promise<string> {
  return new Promise((resolvePromise, reject) => {
    const chunks: Buffer[] = [];
    process.stdin.on('data', (c: Buffer) => chunks.push(c));
    process.stdin.on('end', () => resolvePromise(Buffer.concat(chunks).toString('utf8')));
    process.stdin.on('error', reject);
  });
}

function collectCandidatePaths(repoDir?: string, extraSearchDirs?: string[]): string[] {
  const candidates: string[] = [];
  const pushUnique = (p: string) => {
    const norm = resolve(p);
    if (!candidates.includes(norm)) candidates.push(norm);
  };

  if (process.env.PLAYWRIGHT_CORE_PATH?.trim()) {
    pushUnique(process.env.PLAYWRIGHT_CORE_PATH.trim());
  }

  // Prefer host/global/Playwright-managed installs before repository-local node_modules
  const msPlaywrightLinks = join(
    process.env.PLAYWRIGHT_BROWSERS_PATH || join(homedir(), '.cache', 'ms-playwright'),
    '.links',
  );
  if (existsSync(msPlaywrightLinks)) {
    try {
      for (const entry of readdirSync(msPlaywrightLinks)) {
        try {
          const target = readFileSync(join(msPlaywrightLinks, entry), 'utf8').trim();
          if (target && existsSync(target)) {
            pushUnique(target);
          }
        } catch {
          // ignore unreadable link
        }
      }
    } catch {
      // ignore unreadable dir
    }
  }

  const searchBases: string[] = [];
  if (extraSearchDirs) {
    for (const d of extraSearchDirs) {
      if (d?.trim()) searchBases.push(d.trim());
    }
  }
  if (process.env.NODE_PATH) {
    for (const entry of process.env.NODE_PATH.split(':')) {
      if (entry.trim()) searchBases.push(entry.trim());
    }
  }
  searchBases.push(process.cwd());
  if (repoDir) searchBases.push(repoDir);

  for (const base of searchBases) {
    try {
      const req = createRequire(join(resolve(base), 'package.json'));
      pushUnique(req.resolve('playwright-core'));
    } catch {
      // ignore missing resolution from this base
    }
    const directPkg = join(resolve(base), 'playwright-core');
    if (existsSync(directPkg)) {
      pushUnique(directPkg);
    }
  }

  return candidates;
}

function loadPlaywright(modulePath: string): PlaywrightCoreModule {
  const req = createRequire(import.meta.url);
  return req(modulePath) as PlaywrightCoreModule;
}

function findFallbackHeadlessShell(chromiumPath: string): string | null {
  if (!chromiumPath) return null;
  const cacheRoot = process.env.PLAYWRIGHT_BROWSERS_PATH || join(homedir(), '.cache', 'ms-playwright');
  if (!existsSync(cacheRoot)) return null;
  try {
    for (const entry of readdirSync(cacheRoot)) {
      if (!entry.startsWith('chromium_headless_shell-')) continue;
      for (const sub of [
        join(cacheRoot, entry, 'chrome-linux', 'headless_shell'),
        join(cacheRoot, entry, 'chrome-linux64', 'chrome-headless-shell'),
      ]) {
        if (existsSync(sub)) return sub;
      }
    }
  } catch {
    // ignore unreadable cache
  }
  return null;
}

function handleResolve(repoDir?: string, extraSearchDirs?: string[]) {
  const candidates = collectCandidatePaths(repoDir, extraSearchDirs);
  let fallback: { playwright_path: string; chromium_path: string } | null = null;

  for (const cand of candidates) {
    try {
      const pw = loadPlaywright(cand);
      if (!pw?.chromium || typeof pw.chromium.executablePath !== 'function') {
        continue;
      }
      const chromiumPath = pw.chromium.executablePath();
      if (chromiumPath && existsSync(chromiumPath)) {
        return {
          ok: true,
          playwright_path: cand,
          chromium_path: chromiumPath,
        };
      }
      const shellFallback = findFallbackHeadlessShell(chromiumPath);
      if (shellFallback) {
        return {
          ok: true,
          playwright_path: cand,
          chromium_path: shellFallback,
        };
      }
      if (!fallback) {
        fallback = { playwright_path: cand, chromium_path: chromiumPath || '' };
      }
    } catch {
      // try next candidate
    }
  }

  if (fallback) {
    return {
      ok: true,
      playwright_path: fallback.playwright_path,
      chromium_path: fallback.chromium_path,
    };
  }

  return {
    ok: false,
    error: 'playwright-core could not be resolved from Node search paths',
  };
}

async function handleLaunchProbe(
  playwrightPath: string,
  chromiumPath: string | undefined,
  timeoutMs: number,
) {
  const started = Date.now();
  let browser: PlaywrightBrowser | null = null;
  try {
    const pw = loadPlaywright(playwrightPath);
    browser = await pw.chromium.launch({
      headless: true,
      executablePath: chromiumPath || undefined,
      timeout: timeoutMs,
    });
    const ctx = await browser.newContext();
    const page = await ctx.newPage();
    await page.goto('about:blank', { timeout: timeoutMs });
    await ctx.close();
    await browser.close();
    browser = null;
    return { ok: true, elapsed_ms: Date.now() - started };
  } catch (err) {
    if (browser) {
      try {
        await browser.close();
      } catch {
        // ignore close error
      }
    }
    return {
      ok: false,
      elapsed_ms: Date.now() - started,
      error: err instanceof Error ? err.message : String(err),
    };
  }
}

export const DOM_AUDIT_SCRIPT = String.raw`(() => {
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
})()`;

async function handleAudit(req: Extract<ProbeRequest, { mode: 'audit' }>) {
  const totalBudgetMs = Math.max(5_000, req.timeout_ms ?? 30_000);
  const deadline = Date.now() + totalBudgetMs;
  const remainingMs = () => Math.max(0, deadline - Date.now());
  const findings: AuditFinding[] = [];
  let browser: PlaywrightBrowser | null = null;

  try {
    const pw = loadPlaywright(req.playwright_path);
    browser = await pw.chromium.launch({
      headless: true,
      executablePath: req.chromium_path || undefined,
      timeout: Math.min(remainingMs(), 15_000),
    });

    for (const vp of req.viewports) {
      if (remainingMs() < 1_000) {
        throw new Error(`UI audit exceeded cumulative budget (${totalBudgetMs}ms)`);
      }
      const vpLabel = `${vp.name} (${vp.width}x${vp.height})`;
      const ctx = await browser.newContext({
        viewport: { width: vp.width, height: vp.height },
        reducedMotion: 'reduce',
      });

      try {
        for (const route of req.routes) {
          const rem = remainingMs();
          if (rem < 1_000) {
            throw new Error(`UI audit exceeded cumulative budget (${totalBudgetMs}ms)`);
          }
          const url = new URL(route, req.ready_url).toString();
          const page = await ctx.newPage();
          const consoleErrors: string[] = [];
          const pageErrors: string[] = [];
          const failedRequests: string[] = [];

          page.on('console', (msg) => {
            if (msg.type() === 'error') consoleErrors.push(msg.text());
          });
          page.on('pageerror', (err) => {
            pageErrors.push(err.message || String(err));
          });
          page.on('response', (res) => {
            if (res.status() >= 400) {
              failedRequests.push(`HTTP ${res.status()} ${res.url()}`);
            }
          });
          page.on('requestfailed', (failedReq) => {
            const reason = failedReq.failure()?.errorText || 'request failed';
            failedRequests.push(`FAILED (${reason}) ${failedReq.url()}`);
          });

          try {
            // Cap networkidle wait so persistent connections (SSE/WS) never exhaust the overall budget
            await page.goto(url, { waitUntil: 'networkidle', timeout: Math.min(rem, 5_000) });
          } catch {
            const fallbackRem = remainingMs();
            if (fallbackRem < 500) {
              throw new Error(`UI audit timed out loading ${route}`);
            }
            await page.goto(url, { waitUntil: 'load', timeout: Math.min(fallbackRem, 10_000) });
          }

          // Best-effort animation freeze: do not fail on strict CSP (style-src 'self')
          try {
            await page.addStyleTag({
              content:
                '*, *::before, *::after { animation-duration: 0s !important; animation-delay: 0s !important; transition-duration: 0s !important; transition-delay: 0s !important; }',
            });
          } catch {
            // Strict CSP blocks inline styles; rely on reducedMotion + animations: 'disabled'
          }
          await page.screenshot({ animations: 'disabled', timeout: Math.min(Math.max(remainingMs(), 1_000), 10_000) });

          const dom = await page.evaluate<DomAuditResult>(DOM_AUDIT_SCRIPT);

          for (const err of consoleErrors.slice(0, 10)) {
            findings.push({
              kind: 'console_error',
              severity: 'high',
              route,
              viewport: vpLabel,
              summary: `Console error: ${err.slice(0, 200)}`,
            });
          }
          for (const err of pageErrors.slice(0, 10)) {
            findings.push({
              kind: 'page_error',
              severity: 'high',
              route,
              viewport: vpLabel,
              summary: `Uncaught page error: ${err.slice(0, 200)}`,
            });
          }
          for (const fail of failedRequests.slice(0, 10)) {
            findings.push({
              kind: 'failed_request',
              severity: 'high',
              route,
              viewport: vpLabel,
              summary: `Failed network request: ${fail.slice(0, 200)}`,
            });
          }
          if (dom.horizontal_overflow.overflow) {
            findings.push({
              kind: 'horizontal_overflow',
              severity: 'medium',
              route,
              viewport: vpLabel,
              summary: `Horizontal overflow detected (scrollWidth=${dom.horizontal_overflow.scroll_width}px > clientWidth=${dom.horizontal_overflow.client_width}px)`,
              details:
                dom.horizontal_overflow.offenders.length > 0
                  ? `Offending elements: ${dom.horizontal_overflow.offenders.join(', ')}`
                  : undefined,
            });
          }
          for (const clip of dom.clipped_controls) {
            findings.push({
              kind: 'clipped_control',
              severity: 'medium',
              route,
              viewport: vpLabel,
              selector: clip.selector,
              summary: `Interactive control issue (${clip.reason}): ${clip.selector}`,
              details: clip.detail,
            });
          }
          for (const lc of dom.low_contrast) {
            findings.push({
              kind: 'low_contrast',
              severity: 'low',
              route,
              viewport: vpLabel,
              selector: lc.selector,
              summary: `Low WCAG AA text contrast (${lc.ratio}:1 < ${lc.required}:1) on "${lc.text_sample}"`,
              details: `fg=${lc.fg}, bg=${lc.bg}`,
            });
          }

          await page.close();
        }
      } finally {
        await ctx.close();
      }
    }

    await browser.close();
    browser = null;
    return { ok: true, findings };
  } catch (err) {
    if (browser) {
      try {
        await browser.close();
      } catch {
        // ignore close error
      }
    }
    return {
      ok: false,
      findings,
      error: err instanceof Error ? err.message : String(err),
    };
  }
}

async function main() {
  const raw = await readStdin();
  const req = JSON.parse(raw) as ProbeRequest;
  if (req.mode === 'resolve') {
    process.stdout.write(JSON.stringify(handleResolve(req.repo_dir, req.extra_search_dirs)));
  } else if (req.mode === 'launch_probe') {
    const out = await handleLaunchProbe(req.playwright_path, req.chromium_path, req.timeout_ms ?? 5_000);
    process.stdout.write(JSON.stringify(out));
  } else if (req.mode === 'audit') {
    const out = await handleAudit(req);
    process.stdout.write(JSON.stringify(out));
  } else {
    process.stdout.write(JSON.stringify({ ok: false, error: 'unknown ui_probe mode' }));
  }
}

if (import.meta.url === `file://${process.argv[1]}` || process.argv[1]?.endsWith('.mjs')) {
  main().catch((err) => {
    process.stdout.write(
      JSON.stringify({ ok: false, error: err instanceof Error ? err.message : String(err) }),
    );
    process.exitCode = 1;
  });
}
