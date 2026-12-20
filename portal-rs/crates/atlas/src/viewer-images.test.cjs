'use strict';

const assert = require('node:assert/strict');
const {readFileSync} = require('node:fs');
const {resolve} = require('node:path');
const {test} = require('node:test');
const {runInNewContext} = require('node:vm');

const script = readFileSync(resolve(__dirname, '../../../static/atlas/viewer.js'), 'utf8');

test('Atlas batches image redraws and retries failed tiles and thumbnails on re-entry', () => {
  const frames = [], requests = [], drawn = [];
  let redraws = 0;
  const element = () => ({
    dataset: {}, checked: true, append() {}, replaceChildren() {},
    contains: () => false, getAttribute() {}, setAttribute() {},
  });
  const ids = Object.fromEntries([
    'atlas', 'floor', 'status', 'tile-status', 'tiles', 'markers', 'entities',
    'in', 'out', 'north', 'south', 'west', 'east',
  ].map(id => [id, element()]));
  const {atlas, tiles, markers} = ids;
  ids.status.dataset.position = '%x %y';
  ids['tile-status'].dataset.missing = 'missing';
  atlas.dataset.map = JSON.stringify({
    x: 128, y: 128, floor: 7, zoom: 0, publication: 'fixture',
    manifests: [{floor: 7, bounds: {min_x: 0, min_y: 0, max_x: 256, max_y: 256},
      levels: [{z: 0, columns: 1, rows: 1}]}],
    markers: [{x: 128, y: 128, floor: 7, entity_key: 'keeper'}],
    npc_thumbnails: {keeper: '/keeper.webp'},
  });
  atlas.hasAttribute = name => name === 'data-public-atlas';
  atlas.clientWidth = atlas.clientHeight = 256;
  atlas.querySelector = () => ({getContext: () => ({
    fillRect() { redraws++; }, beginPath() {}, arc() {}, fill() {},
    drawImage(image) { drawn.push(image.src); },
  })});
  const location = new URL('https://atlas.test/en/atlas');
  runInNewContext(script, {
    Image: class {
      set src(url) { this.url = url; requests.push(this); }
      get src() { return this.url; }
      succeed() {
        this.complete = true;
        this.naturalWidth = this.naturalHeight = 32;
        this.onload();
      }
    },
    ResizeObserver: class { observe() {} },
    requestAnimationFrame(callback) { return frames.push(callback); },
    document: {
      documentElement: {lang: 'en'}, getElementById: id => ids[id],
      createElement: element, createTextNode: label => label, querySelector: () => null,
    },
    fetch: async () => ({ok: false}),
    URL, location, setTimeout: () => 1,
    history: {replaceState(_state, _title, url) { location.href = url; }},
  });
  assert.equal(requests.length, 2);
  const [tile, npc] = requests;
  tile.onerror();
  npc.onerror();
  assert.equal(redraws, 1);
  assert.equal(frames.length, 1);
  frames.shift()();
  assert.equal(redraws, 2);
  assert.equal(requests.length, 2);
  assert.equal(ids['tile-status'].textContent, 'missing');

  tiles.checked = markers.checked = false;
  tiles.onchange();
  tiles.checked = markers.checked = true;
  tiles.onchange();
  assert.deepEqual(requests.slice(2).map(image => image.src), [tile.src, npc.src]);
  for (const image of requests.slice(2)) image.succeed();
  assert.equal(frames.length, 1);
  frames.shift()();
  assert.deepEqual(drawn, [tile.src, npc.src]);
  assert.equal(ids['tile-status'].textContent, '');
});
