import { chromium } from '@playwright/test';
import { budgets } from './evaluate.mjs';

export async function measureAtlas(origin, { coldTrials, frames }) {
  const firstFrames = [];
  const cpuFrames = [];
  const browser = await chromium.launch({ executablePath: process.env.CHROMIUM_PATH });
  try {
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
          window.atlasPerf = { tileDraws: 0, firstFrame: null };
          CanvasRenderingContext2D.prototype.drawImage = function (image, ...args) {
            const result = drawImage.call(this, image, ...args);
            if (this.canvas.closest('#atlas') && image instanceof HTMLImageElement &&
                new URL(image.currentSrc || image.src).pathname.startsWith('/atlas/tiles/')) {
              if (++window.atlasPerf.tileDraws === 1) {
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
        await page.waitForFunction(() => Number.isFinite(window.atlasPerf?.firstFrame), { timeout: 30_000 });
        firstFrames.push(await page.evaluate(() => window.atlasPerf.firstFrame));
        if (trial === coldTrials - 1) {
          await page.waitForLoadState('networkidle', { timeout: 30_000 });
          cpuFrames.push(...await page.evaluate(async (count) => {
            const samples = [];
            const buttons = ['east', 'west', 'north', 'south'].map((id) => document.getElementById(id));
            for (let i = 0; i < count; i++) {
              await new Promise(requestAnimationFrame);
              const previous = window.atlasPerf.tileDraws;
              const started = performance.now();
              buttons[i % buttons.length].click();
              samples.push(performance.now() - started);
              if (window.atlasPerf.tileDraws === previous) throw new Error('Pan did not draw a tile');
            }
            return samples;
          }, frames));
        }
      } finally {
        await context.close();
      }
    }
    return { firstFrames, cpuFrames, chromium: browser.version() };
  } finally {
    await browser.close();
  }
}
