'use strict';
document.addEventListener('DOMContentLoaded', () => {
  const atlas = document.getElementById('atlas');
  const canvas = atlas.querySelector('canvas');
  const context = canvas.getContext('2d');
  if (!context) return;

  const { manifests } = JSON.parse(atlas.dataset.map);
  const toggle = document.getElementById('markers');
  const markers = Array.from(document.querySelectorAll('#bestiary-overlay li'), node => ({
    node,
    x: Number(node.dataset.x),
    y: Number(node.dataset.y),
    floor: Number(node.dataset.floor),
    colour: node.dataset.colour,
  }));
  const groups = new Map();
  for (const { x, y, floor, colour } of markers) {
    const key = `${floor}/${x}/${y}`;
    if (!groups.has(key)) groups.set(key, { x, y, floor, colours: new Set() });
    groups.get(key).colours.add(colour);
  }
  let previousFloor, previousChecked;

  function paint() {
    const params = new URLSearchParams(location.search);
    if (!params.has('zoom')) return;
    const floor = Number(params.get('z'));
    const manifest = manifests.find(entry => entry.floor === floor);
    if (!manifest) return;
    const scale = 2 ** (manifest.levels.at(-1).z - Number(params.get('zoom')));
    const x = Number(params.get('x'));
    const y = Number(params.get('y'));

    if (floor !== previousFloor || toggle.checked !== previousChecked) {
      for (const { node, floor: markerFloor } of markers) {
        const hidden = !toggle.checked || markerFloor !== floor;
        if (hidden && node.contains(document.activeElement)) toggle.focus();
        node.hidden = hidden;
      }
      previousFloor = floor;
      previousChecked = toggle.checked;
    }
    if (!toggle.checked) return;

    const radius = 6;
    context.strokeStyle = '#111820';
    for (const group of groups.values()) {
      if (group.floor !== floor) continue;
      const px = canvas.width / 2 + (group.x - x) / scale;
      const py = canvas.height / 2 + (group.y - y) / scale;
      if (px < -radius || py < -radius || px >= canvas.width + radius || py >= canvas.height + radius) continue;
      const angle = 2 * Math.PI / group.colours.size;
      let start = 0;
      for (const colour of group.colours) {
        context.beginPath();
        if (group.colours.size > 1) context.moveTo(px, py);
        context.arc(px, py, radius, start, start + angle);
        context.closePath();
        context.fillStyle = colour;
        context.fill();
        context.stroke();
        start += angle;
      }
    }
  }

  // The shared viewer resizes its backing canvas and updates the URL on each
  // draw. Paint after that draw, including tile loads and viewport changes.
  new MutationObserver(paint).observe(canvas, {
    attributes: true,
    attributeFilter: ['width', 'height'],
  });
  paint();
});
