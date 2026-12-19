// The lab workspace, all in the browser: vehicle profiles (a DBC plus details, provenance and
// saved gauges, in IndexedDB), the live traffic views (ID table, per-ID bit heatmap with the
// profile's signals drawn over it, payload history), the identified signals with their
// verification, the saved gauges, and the "find a signal" dialog. Data comes from the lab engine
// (wasm in a worker, engine.js). Plain DOM, polled.

const PALETTE = ['#7c3aed', '#0891b2', '#16a34a', '#d97706', '#db2777', '#2563eb', '#65a30d', '#9333ea'];
const CLASS_NAME = { '.': 'static', C: 'counter / checksum', S: 'continuous', E: 'event' };

const $ = (id) => document.getElementById(id);
export const el = (tag, props = {}, ...kids) => {
  const e = document.createElementNS(tag === 'svg' || props.svg ? 'http://www.w3.org/2000/svg' : 'http://www.w3.org/1999/xhtml', tag);
  for (const [k, v] of Object.entries(props)) {
    if (k === 'svg') continue;
    if (k === 'class') e.setAttribute('class', v);
    else if (k === 'dataset') Object.assign(e.dataset, v);
    else if (k.startsWith('on')) e[k] = v;
    else if (v !== undefined && v !== null && v !== false) e.setAttribute(k, v === true ? '' : v);
  }
  e.append(...kids.flat().filter((x) => x !== null && x !== undefined && x !== false));
  return e;
};
const svg = (tag, props = {}, ...kids) => el(tag, { ...props, svg: true }, ...kids);
const fmt = (v) => (!Number.isFinite(v) ? '–' : Math.abs(v) >= 1000 ? v.toFixed(0) : Math.abs(v) >= 100 ? v.toFixed(1) : Number(v.toPrecision(4)).toString());

function download(name, data, type = 'text/plain') {
  const a = el('a', { href: URL.createObjectURL(new Blob([data], { type })), download: name });
  document.body.append(a);
  a.click();
  setTimeout(() => { URL.revokeObjectURL(a.href); a.remove(); }, 1000);
}

export class Workspace {
  constructor({ engine, profiles, recordings, wizard, log = () => {} }) {
    Object.assign(this, { engine, profiles, recordings, wizard, log });
    this.selected = null; // id label, e.g. "0x2E4"
    this.layout = { messages: [] };
    this.bus = null;
    this.values = {};
    this.prevData = new Map(); // id -> [bytes] of the last poll, for change highlighting
    this.changedAt = new Map(); // id -> per-byte last change time (ms)
    this.seen = new Map(); // signal key -> [min, max] observed this session (gauge ranges)
    this.trends = new Map(); // signal key -> [[t, v]] (trend gauges)
    this.listeners = new Set();
  }

  onSelect(fn) { this.listeners.add(fn); }

  start() {
    this.#wireProfileBar();
    this.#wireWizard();
    this.#wireViews();
    $('idFilter').oninput = () => this.#renderTable();
    $('showMuted').onchange = () => this.#renderTable();
    this.profiles.onChange(() => { this.renderProfiles(); this.refreshLayout(); });
    this.wizard.on((ev) => this.#wizardEvent(ev));
    this.renderProfiles();
    this.refreshLayout();
    setInterval(() => this.#pollBus(), 500);
    setInterval(() => this.#pollDetail(), 300);
    setInterval(() => this.#pollValues(), 100);
    this.#pollBus();
  }

  // --- profiles ---

  async renderProfiles() {
    const list = await this.profiles.list();
    const a = this.profiles.active;
    const count = (p) => (p.dbc?.match(/^ SG_ /gm) ?? []).length;
    $('profileSel').replaceChildren(el('option', { value: '' }, '— no vehicle profile —'),
      ...list.map((p) => el('option', { value: p.id, selected: p.id === a?.id }, `${p.name}${p.year ? ` (${p.year})` : ''} · ${count(p)} signals`)));
    $('profileSel').value = a?.id ?? '';
    $('profileInfo').textContent = a ? [a.make, a.model, a.year].filter(Boolean).join(' ') + (a.notes ? ` — ${a.notes}` : '')
      : 'Choose or create a vehicle profile: its DBC decodes the bus and the wizard extends it.';
    for (const id of ['profileEdit', 'profileExport', 'profileExportJson']) $(id).disabled = !a;
    if (a && $('wizStatus').textContent.startsWith('Start by creating')) $('wizStatus').textContent = '';
  }

  async refreshLayout() {
    try {
      this.layout = await this.engine.call('layout');
      this.#renderTable();
      this.#renderDetail(this.lastHeat);
      this.#renderSignals();
      this.#renderGauges();
    } catch (e) { this.log(`layout: ${e.message}`); }
  }

  #wireProfileBar() {
    $('profileSel').onchange = async (e) => {
      try { await this.profiles.activate(e.target.value || null); this.log(`vehicle profile: ${this.profiles.active?.name ?? '(none)'}`); } catch (err) { this.log(`profile: ${err.message}`); }
    };
    $('profileNew').onclick = () => {
      $('profileForm').reset();
      $('pfError').textContent = '';
      $('pfFrom').value = this.profiles.active ? 'copy' : 'empty';
      $('pfFileRow').hidden = true;
      $('profileDlg').showModal();
    };
    $('pfFrom').onchange = () => { $('pfFileRow').hidden = !['file', 'json'].includes($('pfFrom').value); };
    $('profileForm').onsubmit = async (e) => {
      e.preventDefault();
      if (e.submitter?.value === 'cancel') return $('profileDlg').close();
      const details = { name: $('pfName').value, make: $('pfMake').value, model: $('pfModel').value, year: $('pfYear').value, notes: $('pfNotes').value };
      try {
        const from = $('pfFrom').value;
        if (from === 'file' || from === 'json') {
          const f = $('pfFile').files[0];
          if (!f) throw new Error('choose a file');
          const text = await f.text();
          if (from === 'json') await this.profiles.importJson(text);
          else await this.profiles.create(details, { from: 'file', dbcText: text });
        } else {
          await this.profiles.create(details, { from });
        }
        this.log(`profile ${this.profiles.active.name} created and active`);
        $('profileDlg').close();
      } catch (err) {
        $('pfError').textContent = err.message;
      }
    };
    $('profileEdit').onclick = () => {
      const a = this.profiles.active;
      if (!a) return;
      $('peName').value = a.name; $('peMake').value = a.make; $('peModel').value = a.model; $('peYear').value = a.year; $('peNotes').value = a.notes;
      $('profileEditDlg').showModal();
    };
    $('profileEditForm').onsubmit = async (e) => {
      e.preventDefault();
      const a = this.profiles.active;
      if (e.submitter?.value === 'delete') {
        if (a && confirm(`Delete the vehicle profile "${a.name}" from this browser? Export it first if you want to keep it.`)) await this.profiles.remove(a.id);
      } else if (e.submitter?.value !== 'cancel') {
        await this.profiles.updateDetails({ name: $('peName').value, make: $('peMake').value, model: $('peModel').value, year: $('peYear').value, notes: $('peNotes').value });
      }
      $('profileEditDlg').close();
    };
    $('profileExport').onclick = async () => {
      const a = this.profiles.active;
      if (!a) return;
      const { text } = await this.engine.call('export_dbc');
      download(`${a.id}.dbc`, text);
    };
    $('profileExportJson').onclick = () => {
      const a = this.profiles.active;
      if (a) download(`${a.id}.canlab.json`, this.profiles.exportJson(), 'application/json');
    };
  }

  // --- views (tabs) ---

  #wireViews() {
    for (const b of document.querySelectorAll('[data-view]')) {
      b.onclick = () => this.show(b.dataset.view);
    }
  }

  show(view) {
    for (const b of document.querySelectorAll('[data-view]')) b.setAttribute('aria-selected', b.dataset.view === view);
    for (const v of document.querySelectorAll('.view')) v.hidden = v.id !== `view-${view}`;
    if (view === 'signals') this.#renderSignals();
    if (view === 'gauges') this.#renderGauges();
  }

  // --- ID table ---

  #message(id) { return this.layout.messages.find((x) => x.id === id.split('@')[0]); }

  async #pollBus() {
    if (this.busBusy) return;
    this.busBusy = true;
    try {
      this.bus = await this.engine.call('bus_summary', { limit: 2000 });
      const now = performance.now();
      for (const r of this.bus.ids) {
        const bytes = r.data ? r.data.split(' ') : [];
        const prev = this.prevData.get(r.id);
        const ch = this.changedAt.get(r.id) ?? [];
        bytes.forEach((b, i) => { if (prev && prev[i] !== b) ch[i] = now; });
        this.changedAt.set(r.id, ch);
        this.prevData.set(r.id, bytes);
      }
      $('busStats').textContent = this.bus.total_frames
        ? `${this.bus.active_ids} IDs · ${fmt(this.bus.frames_per_sec)} fr/s${this.bus.bus_load_pct != null ? ` · load ${this.bus.bus_load_pct}%` : ''} · ${this.bus.total_frames} frames`
        : 'no bus: connect an adapter';
      this.#renderTable();
      if (!this.selected && this.bus.ids.length) this.select(this.bus.ids[0].id);
    } catch (e) {
      $('busStats').textContent = `engine: ${e.message}`;
    } finally {
      this.busBusy = false;
    }
  }

  #renderTable() {
    if (!this.bus) return;
    const f = $('idFilter').value.trim().toLowerCase();
    const showMuted = $('showMuted').checked;
    const now = performance.now();
    const rows = this.bus.ids.filter((r) => (showMuted || !r.muted)).filter((r) => {
      if (!f) return true;
      const m = this.#message(r.id);
      return r.id.toLowerCase().includes(f) || (m && (m.name.toLowerCase().includes(f) || m.signals.some((s) => s.name.toLowerCase().includes(f))));
    });
    $('idTable').tBodies[0].replaceChildren(...rows.map((r) => {
      const m = this.#message(r.id);
      const ch = this.changedAt.get(r.id) ?? [];
      const bytes = r.data ? r.data.split(' ') : [];
      const covered = new Set((m?.signals ?? []).flatMap((s) => s.bits));
      const [nc, ns, ne] = r.dynamic_bits;
      const dyn = nc + ns + ne;
      return el('tr', { class: `${r.id === this.selected ? 'sel' : ''}${r.stale ? ' stale' : ''}${r.muted ? ' muted' : ''}`, tabindex: 0,
        onclick: () => this.select(r.id), onkeydown: (e) => { if (e.key === 'Enter') this.select(r.id); } },
      el('td', { class: 'mono' }, r.id),
      el('td', { title: m ? m.signals.map((s) => s.name).join(', ') : '' }, m ? m.name : el('span', { class: 'dim' }, '—')),
      el('td', { class: 'num' }, r.hz.toFixed(1)),
      el('td', { class: 'num' }, r.dlc),
      el('td', { class: 'mono payload' }, ...bytes.map((b, i) => {
        const age = now - (ch[i] ?? -1e9);
        return el('span', { class: age < 600 ? 'hot' : age < 3000 ? 'warm' : '' }, b);
      })),
      el('td', { class: 'mono', title: `${nc} counter/checksum, ${ns} continuous, ${ne} event bits` },
        nc ? el('span', { class: 'cls-C' }, `C${nc} `) : '', ns ? el('span', { class: 'cls-S' }, `S${ns} `) : '', ne ? el('span', { class: 'cls-E' }, `E${ne}`) : '', dyn ? '' : el('span', { class: 'dim' }, 'static')),
      el('td', {}, m?.signals.length ? `${m.signals.length} signal${m.signals.length > 1 ? 's' : ''}` : '', covered.size === 0 && dyn ? el('span', { class: 'todo' }, ' unexplained') : ''),
      el('td', {}, el('input', { type: 'checkbox', title: 'mute: hide this ID', checked: r.muted,
        onclick: (e) => e.stopPropagation(),
        onchange: async (e) => { try { await this.engine.call('mute', { id: r.id, muted: e.target.checked }); } catch (err) { this.log(err.message); } } })));
    }));
    $('idCount').textContent = `${rows.length} of ${this.bus.ids.length}`;
  }

  // --- detail: heatmap, signals, payload history ---

  select(id) {
    this.selected = id;
    this.lastHeat = null;
    this.#renderTable();
    this.#pollDetail();
    for (const fn of this.listeners) fn(id);
  }

  async #pollDetail() {
    if (!this.selected || this.detailBusy || $('view-traffic').hidden) return;
    this.detailBusy = true;
    try {
      const h = await this.engine.call('heatmap', { id: this.selected, history: 24 });
      this.lastHeat = h;
      this.#renderDetail(h);
    } catch (e) {
      $('detailHead').textContent = `${this.selected}: ${e.message}`;
    } finally {
      this.detailBusy = false;
    }
  }

  #renderDetail(h) {
    if (!h) return;
    const m = this.#message(h.id);
    const sigs = m?.signals ?? [];
    $('detailHead').replaceChildren(el('span', { class: 'mono big' }, h.id), ' ', m ? el('b', {}, m.name) : '', ` · ${h.hz.toFixed(1)} Hz · DLC ${h.dlc} · ${h.count} frames`);
    const owner = new Map(); // bit -> signal index
    sigs.forEach((s, k) => s.bits.forEach((b) => owner.set(b, k)));
    const dyn = new Map(h.dynamic_bits.map((b) => [b.bit, b]));
    const maxCh = Math.max(1, ...h.dynamic_bits.map((b) => b.changes));
    const rows = [el('tr', {}, el('th', {}, 'byte'), ...[7, 6, 5, 4, 3, 2, 1, 0].map((b) => el('th', {}, `b${b}`)), el('th', {}, 'hex'))];
    const bytes = h.data ? h.data.split(' ') : [];
    for (let byte = 0; byte < Math.min(8, Math.max(1, h.dlc)); byte++) {
      const cells = [7, 6, 5, 4, 3, 2, 1, 0].map((bit) => {
        const k = byte * 8 + bit;
        const cls = h.grid[byte]?.[7 - bit] ?? '.';
        const d = dyn.get(k);
        const o = owner.get(k);
        const heat = d ? Math.max(0.12, Math.log1p(d.changes) / Math.log1p(maxCh)) : 0;
        const style = [`--heat:${heat.toFixed(2)}`];
        if (o !== undefined) style.push(`--sig:${PALETTE[o % PALETTE.length]}`);
        const title = `bit ${k} (byte ${byte} bit ${bit}) · ${CLASS_NAME[cls] ?? cls}` + (d ? ` · ${d.changes} changes, toggle ratio ${d.toggle_ratio}, last ${d.last_change_age_ms} ms ago` : ' · never changed') + (o !== undefined ? ` · ${sigs[o].name}` : (d ? ' · not in the profile' : ''));
        return el('td', { class: `bit cls-${cls === '.' ? 'n' : cls}${o !== undefined ? ' owned' : ''}${d && o === undefined && cls !== 'C' ? ' todo' : ''}`, style: style.join(';'), title },
          d ? String(d.value) : el('span', { class: 'dim' }, String((parseInt(bytes[byte] ?? '0', 16) >> bit) & 1)));
      });
      rows.push(el('tr', {}, el('th', {}, byte), ...cells, el('td', { class: 'mono' }, bytes[byte] ?? '')));
    }
    $('heat').replaceChildren(...rows);
    const prov = this.profiles.active?.signals ?? {};
    const dec = new Map((h.decoded ?? []).map((d) => [d.name, d]));
    $('detailSignals').replaceChildren(...(sigs.length ? sigs.map((s, k) => {
      const key = `${h.id.split('@')[0]}/${s.name}`;
      const d = dec.get(s.name);
      return el('li', {},
        el('span', { class: 'swatch', style: `background:${PALETTE[k % PALETTE.length]}` }), ' ',
        el('b', {}, s.name), ' ', el('span', { class: 'mono val' }, d ? `${fmt(d.value)} ${s.unit}` : '–'), ' ',
        el('span', { class: 'dim mono' }, `${s.start_bit}|${s.length}${s.byte_order === 'big_endian' ? '@0' : '@1'}${s.is_signed ? '-' : '+'} ×${s.factor}${s.offset ? ` ${s.offset > 0 ? '+' : ''}${s.offset}` : ''}`), ' ',
        this.#badge(prov[key], s));
    }) : [el('li', { class: 'dim' }, 'No signals in the profile for this ID yet.')]));
    const todo = h.dynamic_bits.filter((b) => !owner.has(b.bit) && b.class !== 'COUNTER_OR_CRC').length;
    $('detailTodo').textContent = todo ? `${todo} changing bit${todo > 1 ? 's' : ''} not explained by the profile (red outline).` : '';
    const hist = h.history.slice().reverse();
    $('history').replaceChildren(...hist.map((e, i) => {
      const bs = e.data.split(' ');
      const older = hist[i + 1]?.data.split(' ');
      return el('tr', {}, el('td', { class: 'num dim' }, `${(e.t_ms / 1000).toFixed(2)} s`),
        el('td', { class: 'mono' }, ...bs.map((b, j) => el('span', { class: older && older[j] !== b ? 'hot' : '' }, `${b} `))));
    }));
  }

  #badge(p, s) {
    const verified = p?.verified ?? '';
    if (!verified) return el('span', { class: 'badge', title: s?.comment ?? '' }, 'unverified');
    return el('span', { class: `badge ${verified.startsWith('PASS') ? 'pass' : 'warn'}`, title: [verified, p.method, p.recording && `recording ${p.recording}`].filter(Boolean).join(' · ') }, verified.split(':')[0]);
  }

  // --- identified signals ---

  #allSignals() {
    return this.layout.messages.flatMap((m) => m.signals.map((s) => ({ ...s, can_id: m.id, message: m.name, key: `${m.id}/${s.name}` })));
  }

  #renderSignals() {
    if ($('view-signals').hidden) return;
    const prov = this.profiles.active?.signals ?? {};
    const sigs = this.#allSignals();
    $('signalCount').textContent = this.profiles.active ? `${sigs.length} in ${this.profiles.active.name}` : 'no vehicle profile';
    $('signalTable').tBodies[0].replaceChildren(...(sigs.length ? sigs.map((s) => {
      const p = prov[s.key] ?? {};
      return el('tr', {},
        el('td', {}, el('b', {}, s.name)),
        el('td', { class: 'mono' }, el('a', { href: '#', onclick: (e) => { e.preventDefault(); this.show('traffic'); this.select(s.can_id); } }, s.can_id), ` ${s.message}`),
        el('td', { class: 'mono' }, `${s.start_bit}|${s.length} ${s.byte_order === 'big_endian' ? 'BE' : 'LE'} ${s.is_signed ? 's' : 'u'}`),
        el('td', { class: 'mono' }, `×${s.factor}${s.offset ? ` ${s.offset > 0 ? '+' : ''}${s.offset}` : ''} ${s.unit}`),
        el('td', { class: 'mono val num', dataset: { live: s.key } }, '–'),
        el('td', {}, this.#badge(p, s)),
        el('td', { class: 'dim small' }, [p.method, p.recording].filter(Boolean).join(' · ') || (s.comment ?? '')),
        el('td', {}, el('button', { onclick: () => this.pinGauge(s.key) }, 'Gauge'), ' ',
          el('button', { onclick: () => this.removeSignal(s) }, 'Remove')));
    }) : [el('tr', {}, el('td', { colspan: 8, class: 'dim' }, 'No signals yet. Use “Find a signal…” or ask the assistant.'))]));
  }

  async removeSignal(s) {
    if (!confirm(`Remove ${s.name} (${s.can_id}) from the profile?`)) return;
    await this.engine.call('remove_signal', { can_id: s.can_id, name: s.name });
    await this.profiles.forgetSignal(s.key);
    await this.profiles.save();
    this.log(`removed ${s.key}`);
  }

  // --- saved gauges ---

  async pinGauge(key, style = 'dial') {
    if (!this.profiles.active) throw new Error('no vehicle profile');
    if (!this.#allSignals().some((s) => s.key === key)) throw new Error(`no signal ${key} in the profile`);
    const g = (this.profiles.active.gauges ?? []).filter((x) => x.signal !== key);
    g.push({ signal: key, style });
    await this.profiles.setGauges(g);
    this.show('gauges');
  }

  async #pollValues() {
    if (this.valuesBusy) return;
    this.valuesBusy = true;
    try {
      this.values = await this.engine.call('values');
      const now = performance.now();
      for (const [k, v] of Object.entries(this.values)) {
        const s = this.seen.get(k) ?? [v.value, v.value];
        this.seen.set(k, [Math.min(s[0], v.value), Math.max(s[1], v.value)]);
        const tr = this.trends.get(k) ?? [];
        tr.push([now, v.value]);
        while (tr.length && tr[0][0] < now - 30000) tr.shift();
        this.trends.set(k, tr);
      }
      for (const td of document.querySelectorAll('[data-live]')) {
        const v = this.values[td.dataset.live];
        td.textContent = v ? `${fmt(v.value)} ${v.unit}` : '–';
      }
      this.#updateGauges();
    } catch { /* engine starting */ } finally {
      this.valuesBusy = false;
    }
  }

  /** A gauge's scale: its own if set, else what the bus showed (this session and the wizard run that
   * found the signal), padded and symmetric around zero for a signed signal; else the DBC's range. */
  #range(g, s) {
    if (Number.isFinite(g.min) && Number.isFinite(g.max) && g.max > g.min) return [g.min, g.max];
    const spans = [this.seen.get(g.signal), this.profiles.active?.signals?.[g.signal]?.range].filter((r) => r && r[1] > r[0]);
    if (spans.length) {
      const lo = Math.min(...spans.map((r) => r[0]));
      const hi = Math.max(...spans.map((r) => r[1]));
      const pad = (hi - lo) * 0.1;
      if (lo < 0 && hi > 0) { const m = Math.max(-lo, hi) + pad; return [-m, m]; }
      return [lo >= 0 && lo - pad < 0 ? 0 : lo - pad, hi + pad];
    }
    return [s?.min ?? 0, s?.max ?? 100];
  }

  #renderGauges() {
    const gauges = this.profiles.active?.gauges ?? [];
    $('gaugeEmpty').hidden = gauges.length > 0;
    const sigs = new Map(this.#allSignals().map((s) => [s.key, s]));
    $('gaugeGrid').replaceChildren(...gauges.map((g, i) => {
      const s = sigs.get(g.signal);
      const card = el('div', { class: `gcard g-${g.style}`, dataset: { gauge: g.signal } },
        el('div', { class: 'ghead' }, el('b', {}, s?.name ?? g.signal), el('span', { class: 'dim mono' }, ` ${g.signal.split('/')[0]}`),
          el('select', { 'aria-label': 'gauge style', onchange: async (e) => { gauges[i] = { ...g, style: e.target.value }; await this.profiles.setGauges(gauges); } },
            ...['dial', 'bar', 'trend', 'number'].map((x) => el('option', { value: x, selected: x === g.style }, x))),
          el('button', { title: 'remove this gauge', onclick: async () => { await this.profiles.setGauges(gauges.filter((_, j) => j !== i)); } }, '×')),
        g.style === 'dial' ? svg('svg', { viewBox: '0 0 120 80', class: 'dial' },
          svg('path', { d: 'M15 70 A50 50 0 0 1 105 70', class: 'track' }), svg('path', { d: 'M15 70 A50 50 0 0 1 105 70', class: 'arc', pathLength: 100 }),
          svg('line', { x1: 60, y1: 70, x2: 60, y2: 26, class: 'needle' }))
          : g.style === 'bar' ? el('div', { class: 'gbar' }, el('div', { class: 'gfill' }))
            : g.style === 'trend' ? svg('svg', { viewBox: '0 0 200 60', class: 'trend', preserveAspectRatio: 'none' }, svg('polyline', { points: '' })) : '',
        el('div', { class: 'gval mono' }, '–'), el('div', { class: 'grange dim mono' }, ''),
        s ? '' : el('div', { class: 'todo' }, 'this signal is no longer in the profile'));
      return card;
    }));
    this.#updateGauges();
  }

  #updateGauges() {
    const sigs = new Map(this.#allSignals().map((s) => [s.key, s]));
    for (const card of document.querySelectorAll('[data-gauge]')) {
      const key = card.dataset.gauge;
      const g = (this.profiles.active?.gauges ?? []).find((x) => x.signal === key) ?? { signal: key };
      const s = sigs.get(key);
      const v = this.values[key];
      const [lo, hi] = this.#range(g, s);
      const f = v ? Math.max(0, Math.min(1, (v.value - lo) / ((hi - lo) || 1))) : 0;
      card.querySelector('.gval').textContent = v ? `${fmt(v.value)} ${v.unit}` : '–';
      card.querySelector('.grange').textContent = `${fmt(lo)} … ${fmt(hi)}${v && v.age_ms > 2000 ? ' · stale' : ''}`;
      const needle = card.querySelector('.needle');
      if (needle) {
        needle.setAttribute('transform', `rotate(${-90 + 180 * f} 60 70)`);
        card.querySelector('.arc').style.strokeDasharray = `${f * 100} 100`;
      }
      const fill = card.querySelector('.gfill');
      if (fill) fill.style.width = `${f * 100}%`;
      const line = card.querySelector('.trend polyline');
      if (line) {
        const tr = this.trends.get(key) ?? [];
        const now = performance.now();
        line.setAttribute('points', tr.map(([t, x]) => `${(200 * (1 - (now - t) / 30000)).toFixed(1)},${(58 - 56 * Math.max(0, Math.min(1, (x - lo) / ((hi - lo) || 1)))).toFixed(1)}`).join(' '));
      }
    }
  }

  // --- find a signal ---

  #wireWizard() {
    const open = (canId) => {
      if (!this.profiles.active) {
        this.log('find a signal: create or choose a vehicle profile first');
        $('profileNew').click();
        return;
      }
      $('wizForm').reset();
      $('wizId').value = canId ?? '';
      $('wizIdRow').hidden = !canId;
      $('wizOther').hidden = true;
      $('wizError').textContent = '';
      $('wizDlg').showModal();
    };
    $('findSignal').onclick = () => open(null);
    $('findHere').onclick = () => open(this.selected?.split('@')[0]);
    $('wizControl').onchange = () => { $('wizOther').hidden = $('wizControl').value !== 'other'; };
    $('wizForm').onsubmit = async (e) => {
      e.preventDefault();
      if (e.submitter?.value === 'cancel') return $('wizDlg').close();
      const body = { control: $('wizControl').value, name: $('wizName').value.trim() };
      if ($('wizId').value && $('wizUseId').checked) body.can_id = $('wizId').value;
      if (body.control === 'other') Object.assign(body, { unit: $('wizUnit').value, min: Number($('wizMin').value), max: Number($('wizMax').value) });
      try {
        await this.wizard.start(body);
        $('wizDlg').close();
      } catch (err) {
        $('wizError').textContent = err.message;
      }
    };
    $('wizCancel').onclick = () => this.wizard.cancel();
  }

  #wizardEvent(ev) {
    const s = $('wizStatus');
    $('wizCancel').hidden = !['recording', 'analysing', 'choose'].includes(ev.stage);
    const f = ev.field ? `${ev.field.can_id} ${ev.field.start_bit}|${ev.field.length} ${ev.field.byte_order === 'big_endian' ? 'BE' : 'LE'} ${ev.field.is_signed ? 'signed' : 'unsigned'}` : '';
    const text = {
      recording: `Recording for ${ev.name}: follow the instructions below.`,
      analysing: `Analysing: ${ev.step}${f ? ` (${f})` : ''}…`,
      choose: `Found ${f} (R² ${Number(ev.field?.r2).toFixed(3)}). Pick the reading that makes sense below.${(ev.warnings ?? []).length ? ` Note: ${ev.warnings.join(' ')}` : ''}`,
      done: `${ev.name} added to the profile on ${ev.can_id}: verification ${ev.verdict}${ev.verdict !== 'PASS' && ev.reasons?.length ? ` (${ev.reasons.join('; ')})` : ''}.`,
      failed: `Find a signal stopped: ${ev.error}`,
      cancelled: 'Find a signal cancelled.',
    }[ev.stage] ?? ev.stage;
    s.textContent = text;
    s.className = `wiz-${ev.stage}`;
    this.log(`find a signal: ${text}`);
    if (ev.stage === 'done') {
      this.refreshLayout();
      if (ev.can_id) { this.show('traffic'); this.select(ev.can_id); }
    }
  }
}
