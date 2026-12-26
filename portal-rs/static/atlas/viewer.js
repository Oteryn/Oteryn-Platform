'use strict';
(() => {
  const view = document.getElementById('atlas');
  if (!view) return;
  const data = JSON.parse(view.dataset.map);
  const npcNames = new Map(Object.entries(data.npc_names ?? {}));
  const wikiNpcs = new Map(Object.entries(data.npc_wiki_links ?? {}));
  const npcThumbnails = new Map(Object.entries(data.npc_thumbnails ?? {}));
  const lang = document.documentElement.lang;
  const publicAtlas = view.hasAttribute('data-public-atlas');
  const pathCoordinates = publicAtlas && location.pathname.split('/').length === 6;
  const alternate = document.querySelector('.foot-langs a[hreflang]:not([aria-current])');
  if (publicAtlas) {
    const entryUrl = new URL(location.href);
    entryUrl.searchParams.set('version', data.publication);
    replaceAtlasUrl(entryUrl.href);
  }
  const canvas = view.querySelector('canvas'), ctx = canvas.getContext('2d');
  if (!ctx) return;
  view.hidden = false;
  const controls = document.getElementById('atlas-controls');
  if (controls) {
    document.getElementById('atlas-floors').hidden = true;
    setupDrawer(controls);
    controls.hidden = false;
  }
  if (data.fullscreen && document.fullscreenEnabled) {
    const viewer = document.getElementById('atlas-viewer');
    const fullscreen = document.createElement('button');
    fullscreen.id = 'atlas-fullscreen';
    fullscreen.type = 'button';
    fullscreen.textContent = data.fullscreen.enter;
    const outcome = document.createElement('span');
    outcome.setAttribute('role', 'status');
    view.after(fullscreen, outcome);
    fullscreen.onclick = async () => {
      announce(outcome, '');
      try {
        if (document.fullscreenElement === viewer) await document.exitFullscreen();
        else await viewer.requestFullscreen();
      } catch { announce(outcome, data.fullscreen.failed); }
    };
    document.addEventListener('fullscreenchange', () => {
      fullscreen.textContent = document.fullscreenElement === viewer ? data.fullscreen.exit : data.fullscreen.enter;
      fullscreen.focus();
    });
  }
  const floor = document.getElementById('floor'), status = document.getElementById('status');
  const tiles = document.getElementById('tiles'), markers = document.getElementById('markers');
  const tileStatus = document.getElementById('tile-status');
  const list = document.getElementById('entities');
  const zoomIn = document.getElementById('in'), zoomOut = document.getElementById('out');
  const cache = new Map();
  const failedImages = new Set();
  let lastVisibleImages = new Set();
  let redrawFrame;
  function scheduleDraw() {
    if (redrawFrame !== undefined) return;
    redrawFrame = requestAnimationFrame(() => {
      redrawFrame = undefined;
      draw();
    });
  }
  function imageFor(url, visibleImages) {
    visibleImages.add(url);
    if (!cache.has(url)) {
      const image = new Image();
      cache.set(url, image);
      image.onload = scheduleDraw;
      image.onerror = () => {
        if (!lastVisibleImages.has(url)) {
          cache.delete(url);
          return;
        }
        cache.set(url, null);
        failedImages.add(url);
        scheduleDraw();
      };
      image.src = url;
    }
    return cache.get(url);
  }
  let markerFloor = null, markersShown = false;
  let historyTimer, shareUrl;
  let x = data.x, y = data.y, z = data.floor, zoom = data.zoom;
  for (const m of data.manifests) {
    const option = document.createElement('option');
    option.value = m.floor; option.textContent = m.floor; floor.append(option);
  }
  floor.value = z;
  let overlay = () => {};
  const manifest = () => data.manifests.find(m => m.floor === z);
  function draw() {
    const m = manifest();
    zoom = Math.max(m.levels[0].z, Math.min(zoom, m.levels.at(-1).z));
    x = Math.max(m.bounds.min_x, Math.min(Math.round(x), m.bounds.max_x - 1));
    y = Math.max(m.bounds.min_y, Math.min(Math.round(y), m.bounds.max_y - 1));
    const level = m.levels.find(l => l.z === zoom);
    const scale = 2 ** (m.levels.at(-1).z - zoom);
    canvas.width = view.clientWidth; canvas.height = view.clientHeight;
    ctx.fillStyle = '#111820'; ctx.fillRect(0,0,canvas.width,canvas.height);
    const left = (x-m.bounds.min_x)/scale-canvas.width/2;
    const top = (y-m.bounds.min_y)/scale-canvas.height/2;
    const visibleImages = new Set();
    let missing = false;
    if (tiles.checked) {
      for (let tx=Math.max(0,Math.floor(left/256));tx<Math.min(level.columns,Math.ceil((left+canvas.width)/256));tx++) {
        for (let ty=Math.max(0,Math.floor(top/256));ty<Math.min(level.rows,Math.ceil((top+canvas.height)/256));ty++) {
          const url = `/atlas/tiles/${encodeURIComponent(m.world_version)}/${z}/${zoom}/${tx}/${ty}.webp?publication=${data.publication}`;
          const image = imageFor(url, visibleImages);
          if (image && image.complete && image.naturalWidth) ctx.drawImage(image,tx*256-left,ty*256-top);
          if (image === null) missing = true;
        }
      }
    }
    const updateMarkerList = markerFloor !== z || markersShown !== markers.checked;
    if (updateMarkerList) {
      if (list.contains(document.activeElement)) markers.focus();
      list.replaceChildren();
      markerFloor = z;
      markersShown = markers.checked;
    }
    function thumbnail(url, mx, my) {
      const image = url && imageFor(url, visibleImages);
      if (!image?.complete || !image.naturalWidth) return false;
      const ratio = 32 / Math.max(image.naturalWidth, image.naturalHeight);
      const width = image.naturalWidth * ratio, height = image.naturalHeight * ratio;
      ctx.drawImage(image, mx - width / 2, my - height / 2, width, height);
      return true;
    }
    if (markers.checked) for (const marker of data.markers.filter(mk => mk.floor === z)) {
      const mx = (marker.x - m.bounds.min_x) / scale - left;
      const my = (marker.y - m.bounds.min_y) / scale - top;
      if (mx >= -16 && mx <= canvas.width + 16 && my >= -16 && my <= canvas.height + 16) {
        if (!thumbnail(npcThumbnails.get(marker.entity_key), mx, my)) {
          ctx.fillStyle = '#ffdc78'; ctx.beginPath();
          ctx.arc(mx, my, 6, 0, 2 * Math.PI); ctx.fill();
        }
      }
      if (updateMarkerList) {
        const li = document.createElement('li');
        const label = `${npcNames.get(marker.entity_key) ?? marker.entity_key} (${marker.x}, ${marker.y}, ${marker.floor})`;
        li.append(wikiEntityLabel(wikiNpcs.get(marker.entity_key), label));
        list.append(li);
      }
    }
    shareUrl = viewportUrl(location.href);
    overlay({x,y,z,zoom,scale,left,top,m,canvas,ctx,shareUrl,thumbnail});
    // Retry failed images when they next enter view. A failed visible
    // image must not spin in a request/redraw loop.
    lastVisibleImages = visibleImages;
    for (const url of failedImages) {
      if (!visibleImages.has(url)) {
        failedImages.delete(url);
        cache.delete(url);
      }
    }
    announce(status, status.dataset.position.replace(/%(x|y|floor|zoom)/g,
      (_, key) => ({x, y, floor: z, zoom})[key]));
    announce(tileStatus, missing ? tileStatus.dataset.missing : '');
    if (alternate) alternate.href = viewportUrl(alternate.href);
    if (historyTimer === undefined && shareUrl !== location.href) {
      // Coalesce pointer moves and tile callbacks below Safari's history update limit.
      historyTimer = setTimeout(() => {
        historyTimer = undefined;
        replaceAtlasUrl(shareUrl);
      }, 350);
    }
    zoomIn.setAttribute('aria-disabled', zoom === m.levels.at(-1).z);
    zoomOut.setAttribute('aria-disabled', zoom === m.levels[0].z);
  }
  function viewportUrl(href) {
    const url = new URL(href);
    if (pathCoordinates) {
      url.pathname = `/${url.pathname.split('/')[1]}/atlas/${z}/${x}/${y}`;
    } else {
      for (const [key, value] of Object.entries({x, y, z})) url.searchParams.set(key, value);
    }
    if (publicAtlas) url.searchParams.set('version', data.publication);
    url.searchParams.set('zoom', zoom);
    return url.href;
  }
  function move(dx,dy) { const scale=2**(manifest().levels.at(-1).z-zoom); x+=dx*scale; y+=dy*scale; draw(); }
  function zoomBy(button, step) {
    if (button.getAttribute('aria-disabled') === 'true') return;
    zoom += step;
    draw();
  }
  zoomIn.onclick = () => zoomBy(zoomIn, 1);
  zoomOut.onclick = () => zoomBy(zoomOut, -1);
  for (const [id,dx,dy] of [['north',0,-64],['south',0,64],['west',-64,0],['east',64,0]]) document.getElementById(id).onclick = () => move(dx,dy);
  floor.onchange = () => { z=Number(floor.value); draw(); };
  tiles.onchange = markers.onchange = draw;
  view.onkeydown = event => {
    if (event.altKey || event.ctrlKey || event.metaKey) return;
    const actions = {ArrowLeft:()=>move(-64,0),ArrowRight:()=>move(64,0),ArrowUp:()=>move(0,-64),ArrowDown:()=>move(0,64),'+':()=>zoomBy(zoomIn,1),'-':()=>zoomBy(zoomOut,-1)};
    if (actions[event.key]) { event.preventDefault(); actions[event.key](); }
  };
  let drag;
  view.onpointerdown = event => { drag={x:event.clientX,y:event.clientY}; view.setPointerCapture(event.pointerId); view.focus({preventScroll:true}); };
  view.onpointermove = event => { if(drag) { const dx=drag.x-event.clientX,dy=drag.y-event.clientY; drag={x:event.clientX,y:event.clientY}; move(dx,event.pointerType === 'touch' ? 0 : dy); } };
  view.onpointerup = view.onpointercancel = () => { drag=null; };
  new ResizeObserver(draw).observe(view);
  draw();
  atlasSpawns(data.publication, data.manifests, draw, scheduleDraw, fn => { overlay=fn; draw(); });
})();

function setupDrawer(drawer) {
  const summary = drawer.querySelector('summary');
  const phone = matchMedia('(max-width: 40rem)');
  function layout() {
    if (phone.matches && drawer.contains(document.activeElement)) summary.focus();
    drawer.open = !phone.matches;
  }
  layout();
  phone.addEventListener('change', layout);
  drawer.addEventListener('keydown', event => {
    if (event.key === 'Escape' && drawer.open) {
      event.preventDefault();
      drawer.open = false;
      summary.focus();
    }
  });
}

function announce(node, value) {
  if (node.textContent !== value) node.textContent = value;
}

function replaceAtlasUrl(url) {
  if (url === location.href) return;
  try {
    history.replaceState(null, '', url);
  } catch (error) {
    if (error.name !== 'SecurityError') throw error;
  }
}

function wikiEntityLabel(url, label) {
  if (typeof url !== 'string') return document.createTextNode(label);
  const link = document.createElement('a');
  link.href = url;
  link.textContent = label;
  return link;
}

// Uses the shared viewer coordinate frame and its keyboard navigation.
async function atlasSpawns(publication, manifests, redraw, scheduleDraw, install) {
  const lang = document.documentElement.lang;
  let text;
  try {
    const response = await fetch(`/atlas/spawns-text/${lang}`, {cache:'no-store'});
    if (!response.ok) return;
    text = await response.json();
  } catch { return; }
  const element = (tag, content) => {
    const node = document.createElement(tag);
    if (content) node.textContent = content;
    return node;
  };
  const button = (key, action) => {
    const node = element('button',text[key]); node.type='button'; node.onclick=action; return node;
  };
  const panel=element('section'), heading=element('h2',text.spawns);
  const viewer = document.getElementById('atlas-viewer');
  heading.id = 'spawn-layer-title';
  panel.setAttribute('aria-labelledby', heading.id);
  const drawer = element('details');
  drawer.className = 'atlas-drawer';
  drawer.id = 'atlas-spawns';
  panel.className='spawn-panel'; panel.append(heading);
  drawer.append(element('summary', text.spawns), panel);
  viewer.append(drawer);
  setupDrawer(drawer);
  const toggleLabel=element('label',text.spawns), toggle=element('input');
  toggle.type='checkbox'; toggle.checked=true; toggleLabel.prepend(toggle);
  const place=element('a',text.place);
  const controls=element('nav');
  controls.setAttribute('aria-labelledby', heading.id);
  controls.append(toggleLabel, place);
  // Spawn loading owns `notice`; marker and report outcomes own `outcome`, so a late spawn load cannot erase them.
  const count=element('p'), notice=element('p'), outcome=element('p'), list=element('ul');
  notice.setAttribute('role','status'); count.setAttribute('role','status'); outcome.setAttribute('role','status');
  panel.append(controls,count,notice,outcome,list);
  let state, points=[], privateMarkers=[], csrf=null, timer, controller, requestKey='', loadedKey='';
  let listed = [], listedZoom;
  toggle.onchange=() => {
    if (!toggle.checked && loadedKey !== requestKey) {
      clearTimeout(timer);
      controller?.abort();
      requestKey = '';
      list.removeAttribute('aria-busy');
      announce(notice, '');
    }
    redraw();
  };
  function link(cell, label) {
    const a=element('a',label);
    const zoom = cell.floor === state.z ? `&zoom=${state.zoom}` : '';
    a.href=`/${lang}/atlas/${cell.floor}/${cell.x}/${cell.y}?version=${publication}${zoom}`;
    return a;
  }
  function visible(cell) {
    if(cell.floor!==state.z) return false;
    const px=(cell.x-state.m.bounds.min_x)/state.scale-state.left;
    const py=(cell.y-state.m.bounds.min_y)/state.scale-state.top;
    return px>=0 && py>=0 && px<state.canvas.width && py<state.canvas.height;
  }
  function dot(cell, label, colour) {
    const px=(cell.x-state.m.bounds.min_x)/state.scale-state.left;
    const py=(cell.y-state.m.bounds.min_y)/state.scale-state.top;
    state.ctx.fillStyle=colour; state.ctx.beginPath(); state.ctx.arc(px,py,10,0,2*Math.PI); state.ctx.fill();
    state.ctx.fillStyle='#111820'; state.ctx.font='bold 12px system-ui'; state.ctx.textAlign='center'; state.ctx.fillText(label,px,py+4);
  }
  function requestSpawns() {
    const b=state.m.bounds, clamp=n=>Math.max(0,Math.min(65535,Math.floor(n)));
    const params=new URLSearchParams({version:state.m.world_version,publication,lang,floor:state.z,
      min_x:clamp(Math.max(b.min_x,b.min_x+state.left*state.scale)),
      min_y:clamp(Math.max(b.min_y,b.min_y+state.top*state.scale)),
      max_x:clamp(Math.min(b.max_x-1,b.min_x+(state.left+state.canvas.width)*state.scale)),
      max_y:clamp(Math.min(b.max_y-1,b.min_y+(state.top+state.canvas.height)*state.scale))});
    const key=params.toString();
    if(key===requestKey) return;
    requestKey=key; loadedKey=''; points=[];
    clearTimeout(timer); if(controller) controller.abort();
    announce(notice, text.loading);
    list.setAttribute('aria-busy', 'true');
    timer=setTimeout(async () => {
      const request = new AbortController();
      controller = request;
      try {
        const response=await fetch(`/atlas/spawns?${key}`, {signal:request.signal,cache:'no-store'});
        if(!response.ok) throw new Error('unavailable');
        const result=await response.json();
        if(request.signal.aborted) return;
        points=result; loadedKey=key; announce(notice, '');
      } catch {
        if (!request.signal.aborted) {
          points=[]; announce(notice, text['spawns-unavailable']);
        }
      } finally {
        if (!request.signal.aborted) {
          list.removeAttribute('aria-busy');
          scheduleDraw();
        }
      }
    },180);
  }
  install(current => {
    state=current; place.href=state.shareUrl;
    if (toggle.checked) requestSpawns();
    const shown=toggle.checked ? points.filter(p=>visible(p.cell)) : [];
    announce(count, toggle.checked && loadedKey===requestKey
      ? `${text.monsters}: ${shown.length}; ${text.sites}: ${new Set(shown.map(p=>p.spawn)).size}` : '');
    const updateList = listedZoom !== state.zoom || shown.length !== listed.length
      || shown.some((point, index) => point !== listed[index]);
    if (updateList) {
      if (list.contains(document.activeElement)) toggle.focus();
      list.replaceChildren();
      listed = shown;
      listedZoom = state.zoom;
    }
    const groups=new Map();
    for(const point of shown) {
      // Grid in screen pixels: zooming in separates groups into individual points.
      const size=state.scale>1 ? 32*state.scale : 1;
      const key=`${Math.floor(point.cell.x/size)},${Math.floor(point.cell.y/size)}`;
      if(!groups.has(key)) groups.set(key,[]); groups.get(key).push(point);
    }
    for(const group of groups.values()) {
      const {cell, thumbnail} = group[0];
      const px = (cell.x-state.m.bounds.min_x)/state.scale-state.left;
      const py = (cell.y-state.m.bounds.min_y)/state.scale-state.top;
      if (group.length > 1 || !state.thumbnail(thumbnail, px, py)) dot(cell,String(group.length),'#ffdc78');
      if (!updateList) continue;
      const item=element('li');
      item.append(link(cell,`${text.monsters}: ${group.length}; ${text.sites}: ${new Set(group.map(p=>p.spawn)).size} (${cell.x}, ${cell.y}, ${cell.floor})`));
      const details=element('details'), summary=element('summary',text.spawns); details.append(summary);
      for(const point of group) {
        const row=element('p');
        const creature = wikiEntityLabel(point.wiki_url, point.name ?? point.creature);
        const respawn = point.respawn_ms == null
          ? text['no-ordinary-respawn']
          : `${text.respawn}: ${point.respawn_ms / 1000}`;
        row.append(creature,document.createTextNode(`; ${respawn}; `),link(point.cell,`${point.cell.x}, ${point.cell.y}, ${point.cell.floor}`));
        details.append(row);
      }
      item.append(details); list.append(item);
    }
    for(const marker of privateMarkers) if (visible(marker) && privateWaypoint(marker)) dot(marker,'◆','#a7dcff');
  });
  const privateTitle=element('h2',text.private), privateList=element('ul');
  privateTitle.id='private-markers-title';
  privateTitle.tabIndex=-1;
  privateList.setAttribute('aria-labelledby', privateTitle.id);

  function privateWaypoint(marker) {
    if (marker.version !== publication) return false;
    const bounds = manifests.find(m => m.floor === marker.floor)?.bounds;
    return !!bounds && marker.x >= bounds.min_x && marker.x < bounds.max_x
      && marker.y >= bounds.min_y && marker.y < bounds.max_y;
  }

  function appendPrivate(marker) {
    const item=element('li');
    const label = publication
      ? `${marker.label} (${marker.x}, ${marker.y}, ${marker.floor})`
      : marker.label;
    const waypoint=privateWaypoint(marker)
      ? link(marker,marker.label)
      : element('span',label);
    waypoint.id=`private-marker-${marker.id}`;
    const remove=button('remove',async()=>{
      if (remove.getAttribute('aria-disabled') === 'true') return;
      remove.setAttribute('aria-disabled', 'true');
      announce(outcome, '');
      try {
        await mutate(`/atlas/private-markers/${marker.id}`,'DELETE');
        if (item.contains(document.activeElement)) {
          const neighbor=item.nextElementSibling || item.previousElementSibling;
          (neighbor?.querySelector('button') || privateTitle).focus();
        }
        item.remove();
        privateMarkers=privateMarkers.filter(entry=>entry.id!==marker.id);
        redraw();
        announce(outcome, text.saved);
      } catch {
        remove.removeAttribute('aria-disabled');
        announce(outcome, text.failed);
      }
    });
    remove.setAttribute('aria-describedby', waypoint.id);
    item.append(waypoint,remove);
    privateList.append(item);
  }
  async function mutate(url,method,body) {
    const response=await fetch(url,{method,headers:{'Content-Type':'application/json','x-csrf-token':csrf},body:body ? JSON.stringify(body) : undefined});
    if(!response.ok) throw new Error('unavailable');
    return response;
  }
  try {
    const response=await fetch('/atlas/private-markers',{cache:'no-store'});
    if (response.status===401) {
      panel.append(element('p',text['sign-in']));
      return;
    }
    if (!response.ok) throw new Error('unavailable');
    const data=await response.json();
    csrf=data.csrf_token;
    privateMarkers=data.markers;
  } catch { announce(outcome, text.failed); return; }
  panel.append(privateTitle,privateList);
  privateMarkers.forEach(appendPrivate);
  redraw();

  function form(key, submit, min, max, url, onSaved) {
    const form=element('form'), label=element('label',text[key]), input=element('textarea');
    input.required=true; input.minLength=min; input.maxLength=max; label.append(input);
    const send=element('button',text[submit]); send.type='submit'; form.append(label,send);
    let attempt;
    form.onsubmit=async event=>{
      event.preventDefault();
      if (send.getAttribute('aria-disabled') === 'true') return;
      send.setAttribute('aria-disabled','true');
      input.readOnly=true;
      announce(outcome, '');
      try {
        const payload = {
          version:publication, x:state.x, y:state.y, floor:state.z, text:input.value,
        };
        if (!attempt || Object.entries(payload).some(([key, value]) => attempt[key] !== value)) {
          attempt = {...payload, operation_id:crypto.randomUUID()};
        }
        const response = await mutate(url,'POST',attempt);
        if (onSaved) await onSaved(response);
        attempt=undefined;
        input.value='';
        announce(outcome, text.saved);
      } catch { announce(outcome, text.failed); } finally {
        input.readOnly=false;
        send.removeAttribute('aria-disabled');
      }
    }; panel.append(form);
  }
  form('label','save',1,80,'/atlas/private-markers',async response=>{
    const saved=await response.json();
    const current=await fetch('/atlas/private-markers',{cache:'no-store'});
    if (!current.ok) throw new Error('unavailable');
    const {markers}=await current.json();
    const marker=markers.find(entry=>entry.id===saved.id);
    if (marker && !privateMarkers.some(entry=>entry.id===marker.id)) {
      privateMarkers.push(marker);
      appendPrivate(marker);
      redraw();
    }
  });
  panel.append(element('h2',text.report));
  form('description','send',10,2000,'/atlas/map-reports');
}
// Owner-only hunting-place layer. Labels come from the server i18n layer.
(() => {
  const atlas = document.getElementById('atlas');
  const lang = document.documentElement.lang;
  if (!atlas || !['pl', 'en'].includes(lang)) return;
  fetch(`/${lang}/atlas/places`, {
    credentials: 'same-origin',
    cache: 'no-store',
    redirect: 'manual',
    headers: { 'x-oteryn-atlas-layer': 'hunting-places' },
  })
    .then(response => response.ok ? response.text() : null)
    .then(markup => {
      if (!markup) return;
      const page = new DOMParser().parseFromString(markup, 'text/html');
      const places = page.querySelector('main.journal-places');
      if (!places) return;
      const heading = places.querySelector(':scope > h1');
      const rows = places.querySelector(':scope > ul.places');
      if (!heading || !rows) return;
      const link = document.createElement('a');
      link.href = `/${lang}/atlas/places`;
      link.textContent = heading.textContent;
      const layer = document.createElement('details');
      layer.className = 'hunting-places-layer';
      const summary = document.createElement('summary');
      summary.textContent = heading.textContent;
      layer.append(summary, link);
      const help = places.querySelector(':scope > p');
      if (help) {
        const description = document.createElement('p');
        description.textContent = help.textContent;
        layer.append(description);
      }
      layer.append(document.importNode(rows, true));
      document.getElementById('atlas-viewer').append(layer);
    }).catch(() => {});
})();
