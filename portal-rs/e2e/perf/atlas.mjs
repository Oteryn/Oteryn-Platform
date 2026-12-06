import { execFile } from 'node:child_process';
import { X509Certificate } from 'node:crypto';
import { mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { promisify } from 'node:util';
import { budgets } from './evaluate.mjs';

const exec = promisify(execFile);

// Chromium on Linux uses the NSS shared database for locally trusted roots.
export async function atlasBrowserEnv(caFile, directory) {
  if (!caFile) return process.env;
  if (process.platform !== 'linux') throw new Error('Atlas private CA requires Linux Chromium');
  const pem = await readFile(caFile, 'utf8');
  const certificates = pem.match(/-----BEGIN CERTIFICATE-----[\s\S]*?-----END CERTIFICATE-----/g);
  if (!certificates?.length) throw new Error('Atlas CA file contains no certificates');
  const db = join(directory, '.pki', 'nssdb');
  await mkdir(db, { recursive: true, mode: 0o700 });
  await exec('certutil', ['-N', '-d', `sql:${db}`, '--empty-password']);
  for (const [index, pem] of certificates.entries()) {
    if (!new X509Certificate(pem).ca) throw new Error('Atlas CA file contains a non-CA certificate');
    const file = join(directory, `ca-${index}.pem`);
    await writeFile(file, pem, { mode: 0o600 });
    await exec('certutil', ['-A', '-d', `sql:${db}`, '-n', `atlas-ca-${index}`, '-t', 'C,,', '-i', file]);
  }
  return {
    ...process.env, HOME: directory, XDG_DATA_HOME: join(directory, '.local', 'share'),
    XDG_CONFIG_HOME: join(directory, '.config'), XDG_CACHE_HOME: join(directory, '.cache'),
  };
}

const frameMark = 'atlas-perf-frame';
const redrawnFrameMark = 'atlas-perf-redrawn-frame';

export function frameWork(events, minimum) {
  const marks = events.filter(event => event.cat === 'blink.user_timing' &&
    (event.name === frameMark || event.name === redrawnFrameMark))
    .sort((a, b) => a.ts - b.ts);
  if (marks.length <= minimum) throw new Error('Incomplete Atlas frame trace');
  const { pid, tid } = marks[0];
  const tasks = events.filter(event => event.pid === pid && event.tid === tid &&
    event.name === 'RunTask' && event.ph === 'X').sort((a, b) => a.ts - b.ts);
  if (!tasks.length) throw new Error('Missing Atlas main-thread tasks');
  let first = 0;
  const samples = [];
  for (let index = 1; index < marks.length; index++) {
    const { name } = marks[index];
    // Include every input frame and any later frame with an asynchronous redraw.
    if (index > minimum && name !== redrawnFrameMark) continue;
    const start = marks[index - 1].ts;
    let end = marks[index].ts;
    // The observation mark is inside rAF, before paint. Include the following
    // interval if it would otherwise be dropped, without adding an idle sample.
    if (name === redrawnFrameMark && index >= minimum && marks[index + 1]?.name === frameMark) {
      end = marks[++index].ts;
    }
    while (first < tasks.length && tasks[first].ts + tasks[first].dur <= start) first++;
    let work = 0;
    let covered = start;
    for (let i = first; i < tasks.length && tasks[i].ts < end; i++) {
      const task = tasks[i];
      const until = Math.min(end, task.ts + task.dur);
      work += Math.max(0, until - Math.max(covered, task.ts));
      covered = Math.max(covered, until);
    }
    samples.push(work / 1000);
  }
  return samples;
}

// Follow alternating horizontal sweeps, advancing a row at each edge. For
// single-axis floors the plan reverses along the available axis.
export function panDirections({ bounds, levels }, { x, y, zoom }, frames) {
  if (bounds.max_x - bounds.min_x === 1 && bounds.max_y - bounds.min_y === 1) {
    throw new Error('Atlas floor has no room to pan');
  }
  const step = 64 * 2 ** (levels.at(-1).z - zoom);
  let dx = bounds.max_x - 1 - x >= x - bounds.min_x ? 1 : -1;
  let dy = bounds.max_y - 1 - y >= y - bounds.min_y ? 1 : -1;
  const xEdge = () => dx > 0 ? bounds.max_x - 1 : bounds.min_x;
  const yEdge = () => dy > 0 ? bounds.max_y - 1 : bounds.min_y;
  const route = [];
  while (route.length < frames) {
    if (x !== xEdge()) {
      x += dx * Math.min(step, Math.abs(xEdge() - x));
      route.push(dx > 0 ? 'east' : 'west');
      continue;
    }
    if (y === yEdge()) dy = -dy;
    if (y !== yEdge()) {
      y += dy * Math.min(step, Math.abs(yEdge() - y));
      route.push(dy > 0 ? 'south' : 'north');
    }
    dx = -dx;
  }
  return route;
}

export async function panFrames({ route, frameMark, redrawnFrameMark }) {
  const { atlasPerf } = window;
  const status = document.getElementById('status');
  const controls = route.map(id => document.getElementById(id));
  atlasPerf.tilesBeforePan = atlasPerf.drawnTiles.size;
  atlasPerf.redrawn = false;
  atlasPerf.sampling = true;
  await new Promise((resolve, reject) => {
    let frame = 0;
    function sample() {
      if (!atlasPerf.sampling) return;
      performance.mark(atlasPerf.redrawn ? redrawnFrameMark : frameMark);
      atlasPerf.redrawn = false;
      if (frame < controls.length) {
        const previousPosition = status.textContent;
        controls[frame].click();
        if (status.textContent === previousPosition) {
          atlasPerf.sampling = false;
          reject(new Error('Pan did not move the viewport'));
          return;
        }
      }
      if (++frame === controls.length + 1) resolve();
      requestAnimationFrame(sample);
    }
    requestAnimationFrame(sample);
  });
}

export async function measurePan(page, cdp, frames, wiring) {
  const data = await page.evaluate(() => JSON.parse(document.getElementById('atlas').dataset.map));
  const route = panDirections(data.manifests.find(m => m.floor === data.floor), data, frames);
  const events = [];
  cdp.on('Tracing.dataCollected', ({ value }) => {
    for (const event of value) events.push(event);
  });
  const completed = new Promise(resolve => cdp.once('Tracing.tracingComplete', resolve));
  await cdp.send('Tracing.start', { categories: 'devtools.timeline,disabled-by-default-devtools.timeline,blink.user_timing' });
  try {
    await page.evaluate(panFrames, { route, frameMark, redrawnFrameMark });
    // Image completions and their coalesced redraw can outlive the last input.
    await page.waitForFunction(wiring => {
      const perf = window.atlasPerf;
      return perf.pendingImages === 0 && perf.visibleTiles > 0 &&
        !document.getElementById('tile-status').textContent &&
        (wiring || perf.drawnTiles.size > perf.tilesBeforePan);
    }, wiring, { timeout: 30_000 });
    await page.evaluate(async () => {
      await new Promise(requestAnimationFrame);
      await new Promise(requestAnimationFrame);
      await new Promise(requestAnimationFrame);
    });
  } finally {
    try {
      await page.evaluate(() => { window.atlasPerf.sampling = false; });
    } finally {
      await cdp.send('Tracing.end');
      await completed;
    }
  }
  return frameWork(events, frames);
}

export async function measurePanResult(measure) {
  try {
    return { cpuFrames: await measure() };
  } catch {
    return { cpuFrames: [], panError: 'Atlas pan needs camera movement and a newly drawn tile (a visible tile in wiring mode)' };
  }
}

export async function atlasPanResult(firstFrames, page, cdp, frames, wiring) {
  const pan = await measurePanResult(async () => {
    await page.waitForLoadState('networkidle', { timeout: 30_000 });
    return measurePan(page, cdp, frames, wiring);
  });
  return { firstFrames, ...pan };
}

export async function measureAtlas({ origin, caFile }, { coldTrials, frames, atlasWiring = false }) {
  const firstFrames = [];
  let result = { firstFrames, cpuFrames: [] };
  const { chromium } = await import('@playwright/test');
  const directory = caFile && await mkdtemp(join(tmpdir(), 'atlas-perf-'));
  let browser;
  try {
    browser = await chromium.launch({
      executablePath: process.env.CHROMIUM_PATH,
      env: await atlasBrowserEnv(caFile, directory),
    });
    for (let trial = 0; trial < coldTrials; trial++) {
      const context = await browser.newContext({
        viewport: { width: 1280, height: 720 },
        deviceScaleFactor: 1,
        serviceWorkers: 'block',
      });
      try {
        const page = await context.newPage();
        const cdp = await context.newCDPSession(page);
        await cdp.send('Network.enable');
        await cdp.send('Network.setCacheDisabled', { cacheDisabled: true });
        await cdp.send('Network.emulateNetworkConditions', {
          offline: false, latency: 0,
          downloadThroughput: budgets.atlasDownloadBitsPerSecond / 8,
          uploadThroughput: -1,
        });
        await page.addInitScript(() => {
          const drawImage = CanvasRenderingContext2D.prototype.drawImage;
          window.atlasPerf = { drawnTiles: new Set(), tileDraws: 0, firstFrame: null, pendingImages: 0 };
          const fillRect = CanvasRenderingContext2D.prototype.fillRect;
          CanvasRenderingContext2D.prototype.fillRect = function (...args) {
            if (this.canvas.closest('#atlas')) {
              const perf = window.atlasPerf;
              perf.visibleTiles = 0;
              if (perf.sampling) perf.redrawn = true;
            }
            return fillRect.apply(this, args);
          };
          const src = Object.getOwnPropertyDescriptor(HTMLImageElement.prototype, 'src');
          Object.defineProperty(HTMLImageElement.prototype, 'src', {
            ...src,
            set(value) {
              window.atlasPerf.pendingImages++;
              const complete = () => {
                this.removeEventListener('load', complete);
                this.removeEventListener('error', complete);
                window.atlasPerf.pendingImages--;
              };
              this.addEventListener('load', complete);
              this.addEventListener('error', complete);
              src.set.call(this, value);
            },
          });
          CanvasRenderingContext2D.prototype.drawImage = function (image, ...args) {
            const result = drawImage.call(this, image, ...args);
            if (this.canvas.closest('#atlas') && image instanceof HTMLImageElement &&
                new URL(image.currentSrc || image.src).pathname.startsWith('/atlas/tiles/')) {
              window.atlasPerf.visibleTiles++;
              const first = ++window.atlasPerf.tileDraws === 1;
              window.atlasPerf.drawnTiles.add(image.currentSrc || image.src);
              if (first) {
                // An intervening rendering opportunity follows the first tile draw.
                requestAnimationFrame(() => requestAnimationFrame((now) => {
                  window.atlasPerf.firstFrame = now;
                }));
              }
            }
            return result;
          };
        });
        const response = await page.goto(new URL('/en/atlas', origin).href, { waitUntil: 'domcontentloaded', timeout: 30_000 });
        if (response?.status() !== 200 || response.request().redirectedFrom()) {
          throw new Error('Atlas overview did not return HTTP 200 directly');
        }
        await page.waitForFunction(() => Number.isFinite(window.atlasPerf?.firstFrame), undefined, { timeout: 30_000 });
        firstFrames.push(await page.evaluate(() => window.atlasPerf.firstFrame));
        if (trial === coldTrials - 1) {
          result = await atlasPanResult(firstFrames, page, cdp, frames, atlasWiring);
        }
      } finally {
        await context.close();
      }
    }
    return { ...result, chromium: browser.version() };
  } finally {
    try {
      await browser?.close();
    } finally {
      if (directory) await rm(directory, { recursive: true, force: true });
    }
  }
}
