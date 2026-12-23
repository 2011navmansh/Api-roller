(function () {
  'use strict';

  function send(cmd, data) {
    if (window.__arSend) window.__arSend(cmd, data || {});
  }

  const $ = (id) => document.getElementById(id);

  const ui = {
    running: false,
    maximized: false,
    serverUrl: '',
    port: 8787,
    keys: [],               // [{id, masked, raw, rank, ok, fail, cooldownLeft, cooldownTotal, lastError}]
    provider: { name: '', baseUrl: '', cooldownSeconds: 45, ttfbSeconds: 6 },
    configPath: '',
    selectedModels: [],
    thinking: {},           // id -> [levels]
    metaEfforts: {},        // id -> [levels] from /models response metadata
    metrics: { totalRequests: 0, rotations: 0, active: 0, lastKey: '' },
    fetchedList: [],        // [id] in arrival order
    fetching: false,
    detecting: 0,
    search: '',
    family: 'all',
    logFilter: 'all',
    follow: true,
    logs: [],
    traffic: new Array(40).fill(0),
    prevTotalReq: null
  };

  // ---------- Utilities ----------
  function esc(s) {
    return String(s == null ? '' : s)
      .replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;').replace(/'/g, '&#39;');
  }

  function tail(k) { return String(k || '').slice(-4); }

  function toast(message, kind) {
    const stack = $('toastStack');
    const el = document.createElement('div');
    el.className = 'toast ' + (kind || 'ok');
    el.innerHTML = '<span class="t-bar"></span><span>' + esc(message) + '</span>';
    stack.appendChild(el);
    while (stack.children.length > 4) stack.removeChild(stack.firstChild);
    setTimeout(() => {
      el.classList.add('out');
      setTimeout(() => { if (el.parentNode) el.parentNode.removeChild(el); }, 220);
    }, kind === 'err' ? 4200 : 2600);
  }

  // ---------- Console ----------
  function classifyLog(line) {
    const l = line.toLowerCase();
    if (l.includes('fail') || l.includes('error') || l.includes('not started')) return 'err';
    if (l.includes('cooldown') || l.includes('switch') || l.includes('timeout') || l.includes('rotat') || l.includes('priorit')) return 'rot';
    if (l.includes('success') || l.includes('online') || l.includes('complete') || l.includes('added') || l.includes('fetched') || l.includes('saved')) return 'ok';
    return 'all';
  }

  function appendLog(line, ts) {
    const cls = classifyLog(line);
    const d = ts ? new Date(ts * 1000) : new Date();
    const t = isNaN(d.getTime()) ? new Date().toTimeString().slice(0, 8) : d.toTimeString().slice(0, 8);
    const entry = { t: t, text: String(line), cls: cls };
    ui.logs.push(entry);
    if (ui.logs.length > 600) ui.logs.shift();
    $('consoleCount').textContent = ui.logs.length;

    if (!ui.follow) return;
    if (ui.logFilter !== 'all' && cls !== ui.logFilter) return;
    const body = $('consoleBody');
    body.appendChild(makeLogRow(entry));
    while (body.children.length > 450) body.removeChild(body.firstChild);
    body.scrollTop = body.scrollHeight;
  }

  function makeLogRow(l) {
    const row = document.createElement('div');
    row.className = 'log-line ' + l.cls;
    row.innerHTML = '<span class="lt">' + esc(l.t) + '</span><span class="lm">' + esc(l.text) + '</span>';
    return row;
  }

  function rebuildConsole() {
    const body = $('consoleBody');
    const frag = document.createDocumentFragment();
    const filtered = ui.logs.filter(l => ui.logFilter === 'all' || l.cls === ui.logFilter).slice(-400);
    filtered.forEach(l => frag.appendChild(makeLogRow(l)));
    body.innerHTML = '';
    body.appendChild(frag);
    if (ui.follow) body.scrollTop = body.scrollHeight;
  }

  // ---------- Snapshot state ----------
  function applySnapshot(s) {
    if (s.server) {
      ui.running = !!s.server.running;
      ui.serverUrl = s.server.url || '';
      ui.port = s.server.port || 8787;
    }
    if (s.provider) ui.provider = s.provider;
    ui.keys = (s.keys || []).slice().sort((a, b) => (a.rank - b.rank)).map(k => Object.assign({}, k));
    if (s.selectedModels) ui.selectedModels = s.selectedModels;
    if (s.thinking) ui.thinking = s.thinking;
    if (s.metrics) ui.metrics = s.metrics;
    ui.configPath = s.configPath || '';

    if (Array.isArray(s.fetched) && s.fetched.length) {
      const ids = [];
      s.fetched.forEach(item => {
        const id = typeof item === 'string' ? item : item.id;
        if (!id) return;
        ids.push(id);
        if (item && Array.isArray(item.meta) && item.meta.length) {
          ui.metaEfforts[id] = item.meta;
          if (!ui.thinking[id]) ui.thinking[id] = item.meta;
        }
      });
      if (ids.length) {
        const set = new Set(ui.fetchedList);
        ids.forEach(id => set.add(id));
        ui.fetchedList = Array.from(set);
      }
    }

    // Merge any meta efforts from fetched /models into thinking display where detect hasn't run
    for (const id of Object.keys(ui.metaEfforts)) {
      if (!ui.thinking[id] && ui.metaEfforts[id]) {
        ui.thinking[id] = ui.metaEfforts[id];
      }
    }

    // Add fetched ids to master list (preserve fetched order, append any newly fetched)
    if (ui.fetchedList.length === 0 && ui.selectedModels.length > 0) {
      ui.fetchedList = ui.selectedModels.slice();
    }

    renderServerControls();
    syncInputs(s);
    renderKeys();
    renderStats();
    renderModels();

    if (ui.configPath) {
      $('configPath').textContent = ui.configPath.split(/[\\/]/).pop();
      $('configPath').title = ui.configPath;
    }
  }

  function formatDuration(secs) {
    secs = Math.max(0, Math.floor(secs || 0));
    if (secs >= 86400 && secs % 86400 === 0) return (secs / 86400) + 'd';
    if (secs >= 3600) {
      const h = Math.floor(secs / 3600);
      const m = Math.floor((secs % 3600) / 60);
      return m ? h + 'h ' + m + 'm' : h + 'h';
    }
    if (secs >= 60) {
      const m = Math.floor(secs / 60);
      const s = secs % 60;
      return s ? m + 'm ' + s + 's' : m + 'm';
    }
    return secs + 's';
  }

  function readCooldownTotalSec() {
    const val = parseFloat($('cooldownInput').value);
    const mult = parseInt($('cooldownUnit').value, 10) || 1;
    return Math.min(30 * 24 * 3600, Math.max(5, Math.round((isNaN(val) ? 45 : val) * mult)));
  }

  let lastCdMult = 1;
  function setCooldownFromSeconds(totalSec) {
    totalSec = Math.max(5, Math.floor(totalSec || 45));
    const unitEl = $('cooldownUnit');
    const cdEl = $('cooldownInput');
    // Pick the cleanest unit so preset values read nicely (e.g. 6 hour, 12 hour, 30 min)
    let mult = 1;
    if (totalSec % 3600 === 0) mult = 3600;
    else if (totalSec % 60 === 0) mult = 60;
    unitEl.value = String(mult);
    cdEl.value = String(Math.round(totalSec / mult));
    lastCdMult = mult;
    refreshCooldownUI();
  }

  function refreshCooldownUI() {
    const total = readCooldownTotalSec();
    $('cooldownTotalLabel').textContent = formatDuration(total) + ' total';
    document.querySelectorAll('#cooldownPresets .cd-preset').forEach(btn => {
      const bSec = parseInt(btn.getAttribute('data-cd-sec'), 10);
      btn.classList.toggle('active', bSec === total);
    });
  }

  function syncInputs(s) {
    const portEl = $('portInput');
    const baseEl = $('baseUrlInput');
    const cdEl = $('cooldownInput');
    const unitEl = $('cooldownUnit');
    const ttfbEl = $('ttfbInput');
    if (document.activeElement !== portEl) portEl.value = ui.port;
    if (document.activeElement !== baseEl) baseEl.value = ui.provider.baseUrl || '';
    if (document.activeElement !== cdEl && document.activeElement !== unitEl) {
      setCooldownFromSeconds(ui.provider.cooldownSeconds || 45);
    } else {
      refreshCooldownUI();
    }
    if (document.activeElement !== ttfbEl) ttfbEl.value = ui.provider.ttfbSeconds || 6;
    $('ttfbNoteVal').textContent = ui.provider.ttfbSeconds || 6;
  }

  function renderServerControls() {
    const running = ui.running;
    $('serverStatePill').className = 'state-pill ' + (running ? 'on' : '');
    $('serverStateText').textContent = running ? 'LIVE' : 'OFFLINE';
    $('tbStatusDot').className = 'status-dot' + (running ? ' live' : '');

    const powerBtn = $('powerBtn');
    powerBtn.className = 'power-btn' + (running ? ' running' : '');
    $('powerTitle').textContent = running ? 'Stop server' : 'Start server';
    const url = ui.serverUrl || ('http://127.0.0.1:' + (parseInt($('portInput').value, 10) || ui.port) + '/v1');
    $('powerSub').textContent = running ? url.replace(/^https?:\/\//, '') + ' active' : 'Bind local proxy port';
    $('tbUrl').textContent = url;
    $('portInput').disabled = running;
    $('applyPortBtn').disabled = running;
  }

  // ---------- Metrics & sparkline ----------
  function renderStats() {
    let ready = 0, cd = 0;
    for (const k of ui.keys) {
      if (k.cooldownLeft > 0) cd++; else ready++;
    }

    setVal($('mTotal'), ui.metrics.totalRequests || 0);
    $('mRate').textContent = (ui.metrics.active || 0) > 0 ? (ui.metrics.active + ' in-flight') : (ui.running ? 'listening' : 'stopped');
    setVal($('mRotations'), ui.metrics.rotations || 0);
    $('mRotTag').textContent = cd > 0 ? (cd + ' cooling') : (ui.keys.length ? 'healthy pool' : 'pool empty');

    const activeCount = ui.running ? ready : 0;
    setVal($('mActive'), activeCount);
    $('mActiveSub').textContent = ui.running ? 'healthy now' : 'idle';
    $('mPoolRatio').textContent = ready + '/' + ui.keys.length;

    const hb = $('healthBars');
    if (!ui.keys.length) {
      hb.innerHTML = '<div class="hb empty"></div>'.repeat(12);
    } else {
      hb.innerHTML = ui.keys.map(k =>
        '<div class="hb ' + (k.cooldownLeft > 0 ? 'cd' : 'ok') + '" title="' + esc(k.masked) + '"></div>'
      ).join('');
    }

    const cur = ui.metrics.totalRequests || 0;
    const delta = ui.prevTotalReq === null ? 0 : Math.max(0, cur - ui.prevTotalReq);
    ui.prevTotalReq = cur;
    ui.traffic.push(delta);
    ui.traffic.shift();
    drawSpark();

    if (delta > 0 || (ui.metrics.active || 0) > 0) {
      const dot = $('pulseDot');
      dot.classList.add('beat');
      clearTimeout(dot._t);
      dot._t = setTimeout(() => dot.classList.remove('beat'), 350);
    }
  }

  function setVal(el, v) {
    if (el.textContent !== String(v)) {
      el.textContent = v;
      el.classList.remove('flash');
      void el.offsetWidth;
      el.classList.add('flash');
    }
  }

  function drawSpark() {
    const vals = ui.traffic;
    const max = Math.max(1, ...vals);
    const w = 160, h = 34;
    const pts = vals.map((v, i) => {
      const x = (i / (vals.length - 1)) * w;
      const y = h - (v / max) * (h - 4) - 1;
      return x.toFixed(1) + ',' + y.toFixed(1);
    });
    const line = 'M' + pts.join(' L');
    const area = line + ' L' + w + ',' + h + ' L0,' + h + ' Z';
    $('trafficSpark').innerHTML =
      '<path d="' + area + '" fill="rgba(216,255,62,0.09)"></path>' +
      '<path d="' + line + '" fill="none" stroke="#d8ff3e" stroke-width="1.6" stroke-linejoin="round"></path>';
  }

  // ---------- Key pool ----------
  function renderKeys() {
    const list = $('keyList');
    // Build order: rank ascending
    const ordered = ui.keys.slice().sort((a, b) => a.rank - b.rank);
    $('keyCountBadge').textContent = ordered.length;
    $('keyEmpty').style.display = ordered.length ? 'none' : 'flex';

    // Rotation circuit
    const circ = $('circuit');
    if (!ordered.length) {
      circ.innerHTML = '<span class="c-node">empty pool</span>';
    } else {
      const parts = [];
      ordered.slice(0, 14).forEach((k, i) => {
        if (i > 0) parts.push('<span class="c-arrow">→</span>');
        const cd = k.cooldownLeft > 0;
        parts.push('<span class="c-node ' + (i === 0 ? 'p1' : (cd ? 'cd' : '')) + '" title="' + esc(k.masked) + '">' +
          (i + 1) + '·' + esc(tail(k.raw)) + '</span>');
      });
      if (ordered.length > 14) parts.push('<span class="c-arrow">+' + (ordered.length - 14) + '</span>');
      circ.innerHTML = parts.join('');
    }

    const existing = new Map();
    Array.from(list.children).forEach(el => {
      if (el.dataset && el.dataset.raw) existing.set(el.dataset.raw, el);
    });

    const frag = document.createDocumentFragment();
    ordered.forEach((k, idx) => {
      let card = existing.get(k.raw);
      if (card) existing.delete(k.raw);
      else card = buildKeyCard(k.raw);
      updateKeyCard(card, k, idx);
      frag.appendChild(card);
    });
    existing.forEach(el => el.remove());
    list.innerHTML = '';
    list.appendChild(frag);
  }

  function buildKeyCard(rawKey) {
    const card = document.createElement('div');
    card.className = 'key-card';
    card.dataset.raw = rawKey;
    card.innerHTML =
      '<div class="kc-top">' +
        '<span class="prio-badge"></span>' +
        '<span class="kc-key"></span>' +
        '<span class="kc-tag"></span>' +
        '<div class="kc-actions">' +
          '<button class="icon-btn sm" data-act="up" title="Move up priority"><svg viewBox="0 0 24 24"><path d="M18 15l-6-6-6 6"/></svg></button>' +
          '<button class="icon-btn sm" data-act="down" title="Move down priority"><svg viewBox="0 0 24 24"><path d="M6 9l6 6 6-6"/></svg></button>' +
          '<button class="icon-btn sm" data-act="top" title="Promote to Priority #1"><svg viewBox="0 0 24 24"><path d="M5 16l-2-9 6 4 3-7 3 7 6-4-2 9z"/></svg></button>' +
          '<button class="icon-btn sm" data-act="copy" title="Copy API key"><svg viewBox="0 0 24 24"><rect x="9" y="9" width="11" height="11" rx="2"/><path d="M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1"/></svg></button>' +
          '<button class="icon-btn sm danger" data-act="del" title="Remove key"><svg viewBox="0 0 24 24"><path d="M3 6h18M8 6V4h8v2M6 6l1 14h10l1-14"/></svg></button>' +
        '</div>' +
      '</div>' +
      '<div class="kc-bottom">' +
        '<div class="kc-stats"><span>ok <b data-f="ok">0</b></span><span>fail <b data-f="fail">0</b></span></div>' +
        '<span class="kc-cd"></span>' +
      '</div>' +
      '<div class="cd-bar" style="width:0"></div>';

    card.querySelector('.kc-key').textContent = maskKey(rawKey);
    card.title = 'Double-click to set Priority #1';

    card.addEventListener('dblclick', (e) => {
      if (e.target.closest('button')) return;
      send('prioritizeKey', { raw: rawKey });
    });

    card.querySelector('.kc-actions').addEventListener('click', (e) => {
      const btn = e.target.closest('button');
      if (!btn) return;
      e.stopPropagation();
      const act = btn.dataset.act;
      if (act === 'up' || act === 'down') {
        const cur = orderedRanks();
        const i = cur.indexOf(rawKey);
        const j = act === 'up' ? i - 1 : i + 1;
        if (i < 0 || j < 0 || j >= cur.length) return;
        // Swap in local order and promote target to position j via prioritize only for #1,
        // for adjacent moves we send prioritizeKey for #1 or do direct: backend supports prioritizeKey.
        // For general move, prioritize the target at index j only handles top; use prioritizeKey for top and simple info otherwise:
        if (j === 0) {
          send('prioritizeKey', { raw: rawKey });
        } else {
          // Move by prioritizing keys above j in reverse then rawKey so rawKey lands at index j? Simpler: local pool order is rank-based;
          // use prioritize on keys 0..j-1 then current item at j:
          const seq = cur.slice();
          const [item] = seq.splice(i, 1);
          seq.splice(j, 0, item);
          // Send promote of element now at j-1? Instead backend only supports prioritize-to-top; emulate exact reorder:
          reorderViaPrioritize(seq, j);
        }
      } else if (act === 'top') {
        send('prioritizeKey', { raw: rawKey });
      } else if (act === 'copy') {
        send('copy', { text: rawKey });
      } else if (act === 'del') {
        card.classList.add('removing');
        setTimeout(() => send('deleteKey', { raw: rawKey }), 110);
      }
    });

    return card;
  }

  // Since prioritizeKey moves a key to #1 with full cooldown reset, avoid spamming resets on minor moves:
  // Implement adjacent move by prioritizing the desired #1 ONLY when target index is 0; for other indices
  // prioritize the keys that must come after desired item in reverse order (only affects top segment).
  function reorderViaPrioritize(desiredOrder, targetIdx) {
    // Keep prefix [0..targetIdx-1] stable by re-promoting them in order, then targetIdx item, then keep tail via promoting? 
    // Simpler & predictable: promote items targetIdx..0 in reverse so targetIdx lands at top? That changes top.
    // Best clean UX: promote desiredOrder[targetIdx] to #1 if targetIdx === 0; otherwise just do exact sequence by
    // promoting tail reversed (preserves relative order of promoted ones, resets cooldowns of few).
    for (let i = desiredOrder.length - 1; i > targetIdx; i--) {
      // Don't reset cooldowns of whole pool — only promote prefix needed
    }
    // Minimal exact approach: promote keys 0..targetIdx in order (at most targetIdx+1 promotes)
    let chain = Promise.resolve();
    // Just send sequentially with tiny delay so backend processes in order
    desiredOrder.slice(0, targetIdx + 1).forEach((k, idx) => {
      setTimeout(() => send('prioritizeKey', { raw: k }), idx * 40);
    });
  }

  function orderedRanks() {
    return ui.keys.slice().sort((a, b) => a.rank - b.rank).map(k => k.raw);
  }

  function updateKeyCard(card, k, idx) {
    card.classList.toggle('p1', idx === 0);
    card.classList.toggle('cd', k.cooldownLeft > 0);

    card.querySelector('.prio-badge').textContent = '#' + (idx + 1);

    const tag = card.querySelector('.kc-tag');
    let cls = 'ok', txt = 'READY';
    if (k.cooldownLeft > 0) {
      cls = 'cd'; txt = 'CD ' + k.cooldownLeft + 's';
    } else if (k.fail > 0 && k.lastError) {
      cls = 'fail'; txt = 'RECOVERED';
    } else if (idx === 0) {
      cls = 'top'; txt = 'TOP #1';
    }
    tag.className = 'kc-tag ' + cls;
    if (tag.textContent !== txt) tag.textContent = txt;

    card.querySelector('[data-f="ok"]').textContent = (k.ok || 0).toLocaleString();
    card.querySelector('[data-f="fail"]').textContent = (k.fail || 0).toLocaleString();

    card.querySelector('.kc-cd').textContent = k.cooldownLeft > 0 ? 'cooling · ' + k.cooldownLeft + 's left' : (idx === 0 ? 'first in rotation' : 'in queue #' + (idx + 1));

    const bar = card.querySelector('.cd-bar');
    if (k.cooldownLeft > 0) {
      const total = Math.max(k.cooldownTotal || 0, ui.provider.cooldownSeconds || 45, k.cooldownLeft);
      bar.style.width = Math.max(3, Math.min(100, (k.cooldownLeft / total) * 100)) + '%';
      bar.style.display = 'block';
    } else {
      bar.style.display = 'none';
    }

    let strip = card.querySelector('.err-strip');
    if (k.cooldownLeft > 0 && k.lastError) {
      if (!strip) {
        strip = document.createElement('div');
        strip.className = 'err-strip';
        card.appendChild(strip);
      }
      strip.textContent = k.lastError;
    } else if (strip) {
      strip.remove();
    }
  }

  function maskKey(k) {
    const s = String(k || '');
    if (s.length <= 10) return s.slice(0, 3) + '····' + s.slice(-4);
    return s.slice(0, 7) + '········' + s.slice(-4);
  }

  function submitKeys() {
    const raw = $('keyInput').value.trim();
    if (!raw) return;
    send('addKeys', { text: raw });
    $('keyInput').value = '';
  }

  // ---------- Models matrix ----------
  const FAMILIES = [
    { id: 'all', label: 'All', test: () => true },
    { id: 'openai', label: 'GPT / o', test: id => /^(gpt|o1|o3|o4|chatgpt|text-embedding)/i.test(id) },
    { id: 'claude', label: 'Claude', test: id => /claude/i.test(id) },
    { id: 'gemini', label: 'Gemini', test: id => /gemini/i.test(id) },
    { id: 'deepseek', label: 'DeepSeek', test: id => /deepseek/i.test(id) },
    { id: 'qwen', label: 'Qwen', test: id => /qwen/i.test(id) },
    { id: 'llama', label: 'Llama', test: id => /llama/i.test(id) },
    { id: 'other', label: 'Other', test: id => !/^(gpt|o1|o3|o4|chatgpt|text-embedding)|claude|gemini|deepseek|qwen|llama/i.test(id) }
  ];

  function allKnownModels() {
    const set = new Set(ui.fetchedList);
    ui.selectedModels.forEach(id => set.add(id));
    return Array.from(set);
  }

  function filteredModels() {
    const q = ui.search.trim().toLowerCase();
    const fam = FAMILIES.find(f => f.id === ui.family) || FAMILIES[0];
    return allKnownModels().filter(id => fam.test(id) && (!q || id.toLowerCase().includes(q)));
  }

  function renderModels() {
    const all = allKnownModels();
    $('modelCountBadge').textContent = all.length;
    $('selCountPill').textContent = ui.selectedModels.length + ' selected';

    const chipWrap = $('familyChips');
    const html = FAMILIES.map(f => {
      const count = f.id === 'all' ? all.length : all.filter(f.test).length;
      if (f.id !== 'all' && count === 0) return '';
      const active = ui.family === f.id ? ' active' : '';
      return '<button class="f-chip' + active + '" data-fam="' + f.id + '">' + esc(f.label) + '<span class="fc-count">' + count + '</span></button>';
    }).join('');
    if (chipWrap.dataset.html !== html) {
      chipWrap.innerHTML = html;
      chipWrap.dataset.html = html;
    }

    const shown = filteredModels();
    $('bulkInfo').textContent = all.length
      ? (shown.length === all.length ? all.length + ' models' : shown.length + ' of ' + all.length + ' shown')
      : (ui.fetching ? 'Fetching models from provider…' : 'Fetch models to populate matrix');

    const empty = $('modelEmpty');
    empty.style.display = shown.length === 0 ? 'flex' : 'none';
    if (shown.length === 0) {
      $('modelEmptyTitle').textContent = all.length ? 'No models match your filter' : 'No models loaded yet';
      $('modelEmptyDesc').innerHTML = all.length
        ? 'Try changing the search term or family filter.'
        : '<span class="accent-btn-inline">Fetch models</span> to load models — thinking levels auto-detect as soon as you select one.';
    }

    const selSet = new Set(ui.selectedModels);
    const list = $('modelList');
    const frag = document.createDocumentFragment();
    for (const id of shown) {
      const sel = selSet.has(id);
      const row = document.createElement('div');
      row.className = 'model-row' + (sel ? ' selected' : '');
      row.dataset.id = id;

      const lv = ui.thinking[id] || ui.metaEfforts[id] || [];
      let chipsHtml = '';
      if (sel && lv.length) {
        chipsHtml = '<div class="mr-chips">' + lv.map(l =>
          '<span class="th-chip' + (l === 'default' ? ' std' : '') + '">' + esc(l) + '</span>'
        ).join('') + '</div>';
      }

      row.innerHTML =
        '<div class="mr-main">' +
          '<span class="mr-check"><svg viewBox="0 0 24 24"><path d="M5 12l4 4L19 6"/></svg></span>' +
          '<span class="mr-name" title="' + esc(id) + '">' + esc(id) + '</span>' +
          (sel ? '<button class="mr-think-btn" data-act="detect" title="Re-detect thinking levels">' + (lv.length ? '↻ levels' : 'detecting…') + '</button>' : '') +
        '</div>' + chipsHtml;

      row.querySelector('.mr-main').addEventListener('click', (e) => {
        if (e.target.closest('[data-act="detect"]')) return;
        send('selectModel', { id: id, on: !sel });
      });
      const dbtn = row.querySelector('[data-act="detect"]');
      if (dbtn) dbtn.addEventListener('click', (e) => {
        e.stopPropagation();
        send('detectThinking', { ids: [id] });
      });
      frag.appendChild(row);
    }
    list.innerHTML = '';
    list.appendChild(frag);
  }

  // ---------- IPC incoming ----------
  window.__arReceive = function (msg) {
    if (!msg || !msg.type) return;
    switch (msg.type) {
      case 'snapshot':
        applySnapshot(msg);
        break;
      case 'logs':
        if (Array.isArray(msg.logs)) {
          ui.logs = [];
          $('consoleBody').innerHTML = '';
          msg.logs.forEach(l => {
            if (typeof l === 'string') appendLog(l);
            else if (l && l.message) appendLog(l.message, l.ts || l.time);
          });
        }
        break;
      case 'log':
        appendLog(msg.line || '');
        break;
      case 'toast':
        toast(msg.message || msg.msg || '', msg.kind || msg.level || 'ok');
        break;
      case 'maxState':
        ui.maximized = !!msg.maximized;
        break;
      case 'fetchStart':
        ui.fetching = true;
        $('fetchBtnLabel').textContent = 'Fetching…';
        $('fetchIcon').classList.add('spin');
        $('fetchModelsBtn').disabled = true;
        break;
      case 'fetchDone':
        ui.fetching = false;
        $('fetchBtnLabel').textContent = 'Fetch models';
        $('fetchIcon').classList.remove('spin');
        $('fetchModelsBtn').disabled = false;
        if (msg.ok && Array.isArray(msg.fetched)) {
          const ids = [];
          msg.fetched.forEach(item => {
            const id = typeof item === 'string' ? item : item.id;
            if (!id) return;
            ids.push(id);
            if (item && Array.isArray(item.meta) && item.meta.length) {
              ui.metaEfforts[id] = item.meta;
              if (!ui.thinking[id]) ui.thinking[id] = item.meta;
            }
          });
          ui.fetchedList = ids;
          toast(ids.length + ' models fetched. Selecting a model auto-detects its thinking levels.', 'ok');
        }
        renderModels();
        break;
      case 'detectStart':
        ui.detecting = msg.count || 0;
        $('detectBtnLabel').textContent = 'Detecting (' + ui.detecting + ')…';
        $('detectBtn').disabled = true;
        $('detectBtn').querySelector('svg').classList.add('spin');
        renderModels();
        break;
      case 'detectDone':
        ui.detecting = 0;
        $('detectBtnLabel').textContent = 'Detect thinking';
        $('detectBtn').disabled = false;
        $('detectBtn').querySelector('svg').classList.remove('spin');
        if (msg.thinking) {
          ui.thinking = Object.assign({}, ui.thinking, msg.thinking);
        }
        renderModels();
        break;
      default:
        break;
    }
  };

  // ---------- Window & controls events ----------
  $('winMin').addEventListener('click', () => send('winMin'));
  $('winMax').addEventListener('click', () => send('winMax'));
  $('winClose').addEventListener('click', () => send('winClose'));

  const titlebar = $('titlebar');
  titlebar.addEventListener('mousedown', (e) => {
    if (e.target.closest('button')) return;
    send('winDrag');
  });
  titlebar.addEventListener('dblclick', (e) => {
    if (e.target.closest('button')) return;
    send('winMax');
  });

  document.querySelectorAll('.rg').forEach(el => {
    el.addEventListener('mousedown', (e) => {
      e.preventDefault();
      send('winResize', { dir: el.dataset.dir });
    });
  });

  $('tbCopyUrl').addEventListener('click', (e) => {
    e.stopPropagation();
    const url = ui.serverUrl || ('http://127.0.0.1:' + (ui.port || 8787) + '/v1');
    send('copy', { text: url });
  });

  $('powerBtn').addEventListener('click', () => {
    if (ui.running) {
      send('stopServer');
    } else {
      const port = parseInt($('portInput').value, 10) || 8787;
      const base = $('baseUrlInput').value.trim();
      send('setPort', { port: port });
      if (base) send('saveProvider', { baseUrl: base });
      send('startServer');
    }
  });

  $('portInput').addEventListener('keydown', (e) => {
    if (e.key === 'Enter') {
      send('setPort', { port: parseInt($('portInput').value, 10) || 8787 });
      $('portInput').blur();
    }
  });
  $('applyPortBtn').addEventListener('click', () => {
    send('setPort', { port: parseInt($('portInput').value, 10) || 8787 });
  });

  // Cooldown unit selector + presets
  $('cooldownUnit').addEventListener('change', () => {
    const newMult = parseInt($('cooldownUnit').value, 10) || 1;
    const cdEl = $('cooldownInput');
    const prevVal = parseFloat(cdEl.value);
    if (!isNaN(prevVal) && prevVal > 0) {
      const totalSec = prevVal * lastCdMult;
      const converted = totalSec / newMult;
      cdEl.value = Number.isInteger(converted) ? String(converted) : String(Math.round(converted * 100) / 100);
    }
    lastCdMult = newMult;
    refreshCooldownUI();
  });

  $('cooldownInput').addEventListener('input', refreshCooldownUI);
  document.querySelectorAll('#cooldownPresets .cd-preset').forEach(btn => {
    btn.addEventListener('click', () => {
      setCooldownFromSeconds(parseInt(btn.getAttribute('data-cd-sec'), 10));
    });
  });

  $('saveProviderBtn').addEventListener('click', () => {
    const cdSec = readCooldownTotalSec();
    send('saveProvider', {
      baseUrl: $('baseUrlInput').value.trim(),
      cooldownSeconds: cdSec,
      ttfbSeconds: Math.max(1, parseInt($('ttfbInput').value, 10) || 6)
    });
    $('ttfbNoteVal').textContent = parseInt($('ttfbInput').value, 10) || 6;
  });

  ['baseUrlInput', 'cooldownInput', 'ttfbInput'].forEach(id => {
    $(id).addEventListener('keydown', (e) => {
      if (e.key === 'Enter') $('saveProviderBtn').click();
    });
  });

  // Keys
  $('addKeysBtn').addEventListener('click', submitKeys);
  $('keyInput').addEventListener('keydown', (e) => {
    if (e.key === 'Enter' && (e.ctrlKey || e.metaKey)) {
      e.preventDefault();
      submitKeys();
    }
  });
  $('clearKeyInputBtn').addEventListener('click', () => { $('keyInput').value = ''; $('keyInput').focus(); });
  $('clearCooldownsBtn').addEventListener('click', () => send('clearCooldowns'));
  $('openConfigBtn').addEventListener('click', () => send('openConfig'));

  // Models
  $('fetchModelsBtn').addEventListener('click', () => {
    if (!ui.keys.length) {
      toast('Add at least 1 API key first.', 'warn');
      return;
    }
    send('saveProvider', { baseUrl: $('baseUrlInput').value.trim() });
    send('fetchModels');
  });

  $('detectBtn').addEventListener('click', () => {
    send('detectThinking', { ids: ui.selectedModels });
  });

  const searchEl = $('modelSearch');
  searchEl.addEventListener('input', () => {
    ui.search = searchEl.value;
    $('clearSearchBtn').classList.toggle('hidden', !ui.search);
    $('searchKbd').classList.toggle('hidden', !!ui.search);
    renderModels();
  });
  $('clearSearchBtn').addEventListener('click', () => {
    searchEl.value = '';
    ui.search = '';
    $('clearSearchBtn').classList.add('hidden');
    $('searchKbd').classList.remove('hidden');
    renderModels();
  });

  $('familyChips').addEventListener('click', (e) => {
    const btn = e.target.closest('[data-fam]');
    if (!btn) return;
    ui.family = btn.dataset.fam;
    renderModels();
  });

  $('selectShownBtn').addEventListener('click', () => {
    const ids = filteredModels();
    if (!ids.length) return;
    send('selectFiltered', { ids: ids, on: true });
  });
  $('clearShownBtn').addEventListener('click', () => {
    const ids = filteredModels();
    if (!ids.length) return;
    send('selectFiltered', { ids: ids, on: false });
  });

  // Console
  function setConsole(open) {
    $('consolePanel').classList.toggle('open', open);
    if (open && ui.follow) $('consoleBody').scrollTop = $('consoleBody').scrollHeight;
  }
  $('consoleBar').addEventListener('click', (e) => {
    if (e.target.closest('button') && !e.target.closest('#consoleToggle')) return;
    setConsole(!$('consolePanel').classList.contains('open'));
  });
  $('consoleToggle').addEventListener('click', (e) => {
    e.stopPropagation();
    setConsole(!$('consolePanel').classList.contains('open'));
  });
  $('logFilters').addEventListener('click', (e) => {
    const b = e.target.closest('[data-lf]');
    if (!b) return;
    ui.logFilter = b.dataset.lf;
    document.querySelectorAll('.lf-btn').forEach(x => x.classList.toggle('active', x === b));
    rebuildConsole();
  });
  $('followBtn').addEventListener('click', () => {
    ui.follow = !ui.follow;
    $('followBtn').classList.toggle('active', ui.follow);
    if (ui.follow) $('consoleBody').scrollTop = $('consoleBody').scrollHeight;
  });
  $('consoleBody').addEventListener('scroll', () => {
    const b = $('consoleBody');
    const atBottom = b.scrollHeight - b.scrollTop - b.clientHeight < 24;
    if (!atBottom && ui.follow) {
      ui.follow = false;
      $('followBtn').classList.remove('active');
    } else if (atBottom && !ui.follow) {
      ui.follow = true;
      $('followBtn').classList.add('active');
    }
  });
  $('clearConsoleBtn').addEventListener('click', () => {
    ui.logs = [];
    $('consoleCount').textContent = '0';
    $('consoleBody').innerHTML = '';
  });

  document.addEventListener('keydown', (e) => {
    const tag = document.activeElement && document.activeElement.tagName;
    const typing = tag === 'INPUT' || tag === 'TEXTAREA';
    if (e.key === '/' && !typing) {
      e.preventDefault();
      searchEl.focus();
    } else if (e.key === 'Escape' && document.activeElement === searchEl) {
      searchEl.blur();
    } else if ((e.ctrlKey || e.metaKey) && (e.key === 'b' || e.key === 'B')) {
      e.preventDefault();
      setConsole(!$('consolePanel').classList.contains('open'));
    }
  });

  send('ready');
})();
