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
    const { ts: end, name } = marks[index];
    // Include every input frame and any later frame with an asynchronous redraw.
    if (index > minimum && name !== redrawnFrameMark) continue;
    const start = marks[index - 1].ts;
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

export async function panFrames({ frames, frameMark, redrawnFrameMark }) {
  const { atlasPerf } = window;
  const view = document.getElementById('atlas');
  const { manifests, floor, zoom, x, y } = JSON.parse(view.dataset.map);
  const { bounds, levels, tiles } = manifests.find(m => m.floor === floor);
  if (tiles.filter(tile => tile.path.startsWith(zoom + "/")).length < 2) {
    throw new Error('Atlas pan needs at least two tiles at the overview zoom');
  }
  const axes = [
    { value: x, low: bounds.min_x, high: bounds.max_x - 1, buttons: ['west', 'east'] },
    { value: y, low: bounds.min_y, high: bounds.max_y - 1, buttons: ['north', 'south'] },
  ].filter(axis => axis.high > axis.low);
  const step = 64 * 2 ** (levels.at(-1).z - zoom);
  const status = document.getElementById('status');
  for (const axis of axes) axis.direction = axis.value - axis.low > axis.high - axis.value ? -1 : 1;
  if (!axes.length) throw new Error('Atlas pan has no movable axis');
  atlasPerf.tilesBeforePan = atlasPerf.drawnTiles.size;
  atlasPerf.sampling = true;
  await new Promise((resolve, reject) => {
    let frame = 0;
    function sample() {
      performance.mark(atlasPerf.redrawn ? redrawnFrameMark : frameMark);
      atlasPerf.redrawn = false;
      if (frame < frames) {
        const axis = axes[frame % axes.length];
        if (axis.value === axis.low) axis.direction = 1;
        if (axis.value === axis.high) axis.direction = -1;
        const previousPosition = status.textContent;
        document.getElementById(axis.buttons[axis.direction === -1 ? 0 : 1]).click();
        axis.value = Math.max(axis.low, Math.min(axis.high, axis.value + axis.direction * step));
        if (status.textContent === previousPosition) {
          atlasPerf.sampling = false;
          reject(new Error('Atlas pan did not move the camera'));
          return;
        }
      }
      if (++frame === frames + 1) resolve();
      if (atlasPerf.sampling) requestAnimationFrame(sample);
    }
    requestAnimationFrame(sample);
  });
}

async function measurePan(page, cdp, frames) {
  const events = [];
  cdp.on('Tracing.dataCollected', ({ value }) => {
    for (const event of value) events.push(event);
  });
  const completed = new Promise(resolve => cdp.once('Tracing.tracingComplete', resolve));
  await cdp.send('Tracing.start', { categories: 'devtools.timeline,disabled-by-default-devtools.timeline,blink.user_timing' });
  try {
    await page.evaluate(panFrames, { frames, frameMark, redrawnFrameMark });
    // Tile loads and their redraws may outlive the last pan input.
    await page.waitForFunction(() => {
      const perf = window.atlasPerf;
      return perf.pendingImages === 0 && perf.drawnTiles.size > perf.tilesBeforePan;
    }, undefined, { timeout: 30_000 });
    await page.evaluate(async () => {
      await new Promise(requestAnimationFrame);
      await new Promise(requestAnimationFrame);
      window.atlasPerf.sampling = false;
    });
  } finally {
    await cdp.send('Tracing.end');
    await completed;
  }
  return frameWork(events, frames);
}

export async function measurePanResult(measure) {
  try {
    return { cpuFrames: await measure() };
  } catch {
    return { cpuFrames: [], panError: 'Atlas pan needs camera movement and a newly drawn tile' };
  }
}

export async function measureAtlas({ origin, caFile }, { coldTrials, frames }) {
  const firstFrames = [];
  let pan;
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
            if (window.atlasPerf.sampling && this.canvas.closest('#atlas')) window.atlasPerf.redrawn = true;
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
          pan = await measurePanResult(async () => {
            await page.waitForLoadState('networkidle', { timeout: 30_000 });
            return measurePan(page, cdp, frames);
          });
        }
      } finally {
        await context.close();
      }
    }
    return { firstFrames, ...pan, chromium: browser.version() };
  } finally {
    try {
      await browser?.close();
    } finally {
      if (directory) await rm(directory, { recursive: true, force: true });
    }
  }
}
