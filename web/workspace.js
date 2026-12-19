// The lab workspace: vehicle profiles (a DBC plus details), the live ID table, the per-ID bit
// heatmap with the profile's signals drawn over it, recent payloads and decoded values, and the
// "find a signal" wizard that extends the active profile. Data comes from the MCP server's HTTP
// API (the bridge feeds it the bus): /api/bus, /api/heatmap, /api/layout, /api/profiles*,
// /api/wizard*. No framework: plain DOM, polled.
//
//   const ws = new Workspace({ base: () => 'http://127.0.0.1:8765', log });
//   ws.start(); ws.onEvent(ev);   // bridge events: dbc / profile / wizard / recording

const PALETTE = ['#7c3aed', '#0891b2', '#16a34a', '#d97706', '#db2777', '#2563eb', '#65a30d', '#9333ea'];
const CLASS_NAME = { '.': 'static', C: 'counter / checksum', S: 'continuous', E: 'event' };

const $ = (id) => document.getElementById(id);
const el = (tag, props = {}, ...kids) => {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(props)) {
    if (k === 'class') e.className = v;
    else if (k === 'dataset') Object.assign(e.dataset, v);
    else if (k.startsWith('on')) e[k] = v;
    else if (v !== undefined && v !== null && v !== false) e.setAttribute(k, v === true ? '' : v);
  }
  e.append(...kids.flat().filter((x) => x !== null && x !== undefined && x !== false));
  return e;
};

export class Workspace {
  constructor({ base, log = () => {} }) {
    this.base = base;
    this.log = log;
    this.selected = null; // id label, e.g. "0x2E4"
    this.layout = { messages: [], profile: null };
    this.profiles = [];
    this.bus = null;
    this.prevData = new Map(); // id -> [bytes] of the last poll, for change highlighting
    this.changedAt = new Map(); // id -> per-byte last change time (ms)
    this.timers = [];
    this.busy = false;
  }

  async api(path, body) {
    const r = await fetch(`${this.base()}${path}`, body === undefined ? {} : {
      method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body),
    });
    const t = await r.text();
    const v = t ? JSON.parse(t) : {};
    if (!r.ok) throw new Error(v.error ?? `${r.status}`);
    return v;
  }

  start() {
    this.#wireProfileBar();
    this.#wireWizard();
    $('idFilter').oninput = () => this.#renderTable();
    $('showMuted').onchange = () => this.#renderTable();
    this.refreshProfiles();
    this.refreshLayout();
    this.timers.push(setInterval(() => this.#pollBus(), 500));
    this.timers.push(setInterval(() => this.#pollDetail(), 300));
    this.#pollBus();
  }

  onEvent(ev) {
    if (ev.type === 'dbc' || ev.type === 'profile') {
      this.refreshLayout();
      this.refreshProfiles();
    } else if (ev.type === 'wizard') this.#wizardEvent(ev);
  }

  // --- profiles ---

  async refreshProfiles() {
    try {
      const r = await this.api('/api/profiles');
      this.profiles = r.profiles;
      const sel = $('profileSel');
      sel.replaceChildren(el('option', { value: '' }, '— no profile —'),
        ...r.profiles.map((p) => el('option', { value: p.id, selected: p.active }, `${p.name}${p.year ? ` (${p.year})` : ''} · ${p.signal_count} signals`)));
      sel.value = r.active ?? '';
      const a = r.profiles.find((p) => p.active);
      $('profileInfo').textContent = a ? [a.make, a.model, a.year].filter(Boolean).join(' ') + (a.notes ? ` — ${a.notes}` : '') : 'Choose or create a vehicle profile: its DBC decodes the bus and the wizard extends it.';
      $('profileExport').href = a ? `${this.base()}/api/profiles/dbc?id=${encodeURIComponent(a.id)}` : '#';
      $('profileExport').toggleAttribute('aria-disabled', !a);
    } catch (e) {
      $('profileInfo').textContent = `profiles unavailable: ${e.message}`;
    }
  }

  async refreshLayout() {
    try {
      this.layout = await this.api('/api/layout');
      this.#renderTable();
      this.#renderDetail(this.lastHeat);
    } catch { /* server down: the bus poll reports it */ }
  }

  #wireProfileBar() {
    $('profileSel').onchange = async (e) => {
      try {
        const r = await this.api('/api/profiles/active', { id: e.target.value || null });
        this.log(`profile ${e.target.value || '(none)'} active: ${r.dbc_signals} signals`);
      } catch (err) { this.log(`profile: ${err.message}`); }
      this.refreshProfiles();
      this.refreshLayout();
    };
    $('profileNew').onclick = () => {
      $('profileForm').reset();
      $('pfFrom').value = this.profiles.some((p) => p.active) ? 'copy' : 'empty';
      $('profileDlg').showModal();
    };
    $('pfFrom').onchange = () => { $('pfFileRow').hidden = $('pfFrom').value !== 'file'; };
    $('profileForm').onsubmit = async (e) => {
      e.preventDefault();
      if (e.submitter?.value === 'cancel') return $('profileDlg').close();
      const body = { name: $('pfName').value, make: $('pfMake').value, model: $('pfModel').value, year: $('pfYear').value, notes: $('pfNotes').value };
      try {
        if ($('pfFrom').value === 'file') {
          const f = $('pfFile').files[0];
          if (!f) throw new Error('choose a .dbc file');
          body.dbc_text = await f.text();
        } else if ($('pfFrom').value === 'copy') {
          body.from = this.profiles.find((p) => p.active)?.id;
        }
        const r = await this.api('/api/profiles', body);
        this.log(`profile ${r.id} created and active (${r.dbc_signals} signals)`);
        $('profileDlg').close();
        this.refreshProfiles();
        this.refreshLayout();
      } catch (err) {
        $('pfError').textContent = err.message;
      }
    };
    $('profileEdit').onclick = () => {
      const a = this.profiles.find((p) => p.active);
      if (!a) return;
      $('peName').value = a.name; $('peMake').value = a.make; $('peModel').value = a.model; $('peYear').value = a.year; $('peNotes').value = a.notes;
      $('profileEditDlg').showModal();
    };
    $('profileEditForm').onsubmit = async (e) => {
      e.preventDefault();
      if (e.submitter?.value !== 'cancel') {
        const a = this.profiles.find((p) => p.active);
        try {
          await this.api('/api/profiles/details', { id: a.id, name: $('peName').value, make: $('peMake').value, model: $('peModel').value, year: $('peYear').value, notes: $('peNotes').value });
        } catch (err) { this.log(`profile: ${err.message}`); }
        this.refreshProfiles();
      }
      $('profileEditDlg').close();
    };
  }

  // --- ID table ---

  /** The profile's signals per ID label, with their bit sets. */
  #signalsOf(id) {
    const m = this.layout.messages.find((x) => x.id === id.split('@')[0]);
    return m ? m.signals : [];
  }

  async #pollBus() {
    if (this.busy) return;
    this.busy = true;
    try {
      this.bus = await this.api('/api/bus');
      const now = performance.now();
      for (const r of this.bus.ids) {
        const bytes = r.data ? r.data.split(' ') : [];
        const prev = this.prevData.get(r.id);
        const ch = this.changedAt.get(r.id) ?? [];
        bytes.forEach((b, i) => { if (prev && prev[i] !== b) ch[i] = now; });
        this.changedAt.set(r.id, ch);
        this.prevData.set(r.id, bytes);
      }
      $('busStats').textContent = `${this.bus.active_ids} IDs · ${this.bus.frames_per_sec} fr/s${this.bus.bus_load_pct !== undefined ? ` · load ${this.bus.bus_load_pct}%` : ''} · ${this.bus.total_frames} frames`;
      this.#renderTable();
      if (!this.selected && this.bus.ids.length) this.select(this.bus.ids[0].id);
    } catch (e) {
      $('busStats').textContent = `server unreachable (${e.message})`;
    } finally {
      this.busy = false;
    }
  }

  #renderTable() {
    if (!this.bus) return;
    const f = $('idFilter').value.trim().toLowerCase();
    const showMuted = $('showMuted').checked;
    const now = performance.now();
    const rows = this.bus.ids.filter((r) => (showMuted || !r.muted)).filter((r) => {
      if (!f) return true;
      const m = this.layout.messages.find((x) => x.id === r.id.split('@')[0]);
      return r.id.toLowerCase().includes(f) || (m && (m.name.toLowerCase().includes(f) || m.signals.some((s) => s.name.toLowerCase().includes(f))));
    });
    const tb = $('idTable').tBodies[0];
    tb.replaceChildren(...rows.map((r) => {
      const m = this.layout.messages.find((x) => x.id === r.id.split('@')[0]);
      const ch = this.changedAt.get(r.id) ?? [];
      const bytes = r.data ? r.data.split(' ') : [];
      const covered = new Set((m?.signals ?? []).flatMap((s) => s.bits));
      const [nc, ns, ne] = r.dynamic_bits;
      const dyn = nc + ns + ne;
      const tr = el('tr', { class: `${r.id === this.selected ? 'sel' : ''}${r.stale ? ' stale' : ''}${r.muted ? ' muted' : ''}`, tabindex: 0,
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
      el('td', {}, el('input', { type: 'checkbox', title: 'mute: hide this ID (and keep it out of the assistant\'s survey)', checked: r.muted,
        onclick: (e) => e.stopPropagation(),
        onchange: async (e) => { try { await this.api('/api/mute', { id: r.id, muted: e.target.checked }); } catch (err) { this.log(err.message); } } })));
      return tr;
    }));
    $('idCount').textContent = `${rows.length} of ${this.bus.ids.length}`;
  }

  // --- detail: heatmap, signals, payload history ---

  select(id) {
    this.selected = id;
    this.lastHeat = null;
    this.#renderTable();
    this.#pollDetail();
  }

  async #pollDetail() {
    if (!this.selected || this.detailBusy) return;
    this.detailBusy = true;
    try {
      const h = await this.api(`/api/heatmap?id=${encodeURIComponent(this.selected)}&history=24`);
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
    const sigs = this.#signalsOf(h.id);
    const m = this.layout.messages.find((x) => x.id === h.id.split('@')[0]);
    $('detailHead').replaceChildren(el('span', { class: 'mono big' }, h.id), ' ', m ? el('b', {}, m.name) : '', ` · ${h.hz.toFixed(1)} Hz · DLC ${h.dlc} · ${h.count} frames`);
    const owner = new Map(); // bit -> signal index
    sigs.forEach((s, k) => s.bits.forEach((b) => owner.set(b, k)));
    const dyn = new Map(h.dynamic_bits.map((b) => [b.bit, b]));
    const maxCh = Math.max(1, ...h.dynamic_bits.map((b) => b.changes));
    const grid = $('heat');
    const rows = [el('tr', {}, el('th', {}, 'byte'), ...[7, 6, 5, 4, 3, 2, 1, 0].map((b) => el('th', {}, `b${b}`)), el('th', {}, 'hex'))];
    const bytes = h.data ? h.data.split(' ') : [];
    for (let byte = 0; byte < Math.max(8, h.dlc); byte++) {
      if (byte >= 8) break; // CAN-FD > 8 bytes: the live heatmap covers the first 8
      const cells = [7, 6, 5, 4, 3, 2, 1, 0].map((bit) => {
        const k = byte * 8 + bit;
        const cls = h.grid[byte]?.[7 - bit] ?? '.';
        const d = dyn.get(k);
        const o = owner.get(k);
        const heat = d ? Math.max(0.12, Math.log1p(d.changes) / Math.log1p(maxCh)) : 0;
        const style = [`--heat:${heat.toFixed(2)}`];
        if (o !== undefined) style.push(`--sig:${PALETTE[o % PALETTE.length]}`);
        const title = `bit ${k} (byte ${byte} bit ${bit}) · ${CLASS_NAME[cls] ?? cls}` + (d ? ` · ${d.changes} changes, toggle ratio ${d.toggle_ratio}, last ${d.last_change_age_ms} ms ago${d.baseline_noise ? ' · baseline noise' : ''}` : ' · never changed') + (o !== undefined ? ` · ${sigs[o].name}` : (d ? ' · not in the profile' : ''));
        return el('td', { class: `bit cls-${cls === '.' ? 'n' : cls}${o !== undefined ? ' owned' : ''}${d && o === undefined && cls !== 'C' ? ' todo' : ''}`, style: style.join(';'), title },
          d ? String(d.value) : el('span', { class: 'dim' }, String((parseInt(bytes[byte] ?? '0', 16) >> bit) & 1)));
      });
      rows.push(el('tr', {}, el('th', {}, byte), ...cells, el('td', { class: 'mono' }, bytes[byte] ?? '')));
    }
    grid.replaceChildren(...rows);
    // signals of this ID: decoded value and where it came from
    const prov = this.layout.profile?.signals ?? {};
    const dec = new Map((h.decoded ?? []).map((d) => [d.name, d]));
    $('detailSignals').replaceChildren(...(sigs.length ? sigs.map((s, k) => {
      const p = prov[`${h.id.split('@')[0]}/${s.name}`];
      const d = dec.get(s.name);
      const verified = p?.verified ?? '';
      return el('li', {},
        el('span', { class: 'swatch', style: `background:${PALETTE[k % PALETTE.length]}` }), ' ',
        el('b', {}, s.name), ' ', el('span', { class: 'mono val' }, d ? `${Number(d.value.toPrecision(6))} ${s.unit}` : '–'), ' ',
        el('span', { class: 'dim mono' }, `${s.start_bit}|${s.length}${s.byte_order === 'big_endian' ? '@0' : '@1'}${s.is_signed ? '-' : '+'} ×${s.factor}${s.offset ? ` ${s.offset > 0 ? '+' : ''}${s.offset}` : ''}`), ' ',
        verified ? el('span', { class: `badge ${verified.startsWith('PASS') ? 'pass' : 'warn'}`, title: [p.method, p.recording && `recording ${p.recording}`].filter(Boolean).join(' · ') }, verified.split(':')[0]) : el('span', { class: 'badge', title: s.comment ?? '' }, 'unverified'));
    }) : [el('li', { class: 'dim' }, 'No signals in the profile for this ID yet.')]));
    const todo = h.dynamic_bits.filter((b) => !owner.has(b.bit) && b.class !== 'COUNTER_OR_CRC').length;
    $('detailTodo').textContent = todo ? `${todo} changing bit${todo > 1 ? 's' : ''} not explained by the profile (red outline).` : '';
    // payload history, changed bytes highlighted
    const hist = h.history.slice().reverse();
    $('history').replaceChildren(...hist.map((e, i) => {
      const bs = e.data.split(' ');
      const older = hist[i + 1]?.data.split(' ');
      return el('tr', {}, el('td', { class: 'num dim' }, `${(e.t_ms / 1000).toFixed(2)} s`),
        el('td', { class: 'mono' }, ...bs.map((b, j) => el('span', { class: older && older[j] !== b ? 'hot' : '' }, `${b} `))));
    }));
  }

  // --- wizard ---

  #wireWizard() {
    const open = (canId) => {
      if (!this.profiles.some((p) => p.active)) {
        this.log('wizard: create or choose a vehicle profile first');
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
    $('findHere').onclick = () => open(this.selected);
    $('wizControl').onchange = () => { $('wizOther').hidden = $('wizControl').value !== 'other'; };
    $('wizForm').onsubmit = async (e) => {
      e.preventDefault();
      if (e.submitter?.value === 'cancel') return $('wizDlg').close();
      const body = { control: $('wizControl').value, name: $('wizName').value.trim() };
      if ($('wizId').value && $('wizUseId').checked) body.can_id = $('wizId').value.split('@')[0];
      if (body.control === 'other') Object.assign(body, { unit: $('wizUnit').value, min: Number($('wizMin').value), max: Number($('wizMax').value) });
      try {
        await this.api('/api/wizard/start', body);
        $('wizDlg').close();
        document.getElementById('assistant').scrollIntoView({ behavior: 'smooth' });
      } catch (err) {
        $('wizError').textContent = err.message;
      }
    };
    $('wizCancel').onclick = async () => { try { await this.api('/api/wizard/cancel', {}); } catch (e) { this.log(e.message); } };
  }

  #wizardEvent(ev) {
    const s = $('wizStatus');
    $('wizCancel').hidden = !['recording', 'analysing', 'choose'].includes(ev.stage);
    const f = ev.field ? `${ev.field.can_id} ${ev.field.start_bit}|${ev.field.length} ${ev.field.byte_order === 'big_endian' ? 'BE' : 'LE'} ${ev.field.is_signed ? 'signed' : 'unsigned'}` : '';
    const text = {
      recording: `Recording ${ev.recording}: follow the instructions below.`,
      analysing: `Analysing: ${ev.step}${f ? ` (${f})` : ''}…`,
      choose: `Found ${f} (R² ${ev.field?.r2}). Pick the reading that makes sense below.${(ev.warnings ?? []).length ? ` Note: ${ev.warnings.join(' ')}` : ''}`,
      done: `${ev.signal} added to the profile on ${ev.can_id}: verification ${ev.verdict}${ev.verdict !== 'PASS' && ev.reasons?.length ? ` (${ev.reasons.join('; ')})` : ''}.`,
      failed: `Wizard stopped: ${ev.error}`,
      cancelled: 'Wizard cancelled.',
    }[ev.stage] ?? ev.stage;
    s.textContent = text;
    s.className = `wiz-${ev.stage}`;
    this.log(`wizard: ${text}`);
    if (ev.stage === 'done') {
      this.refreshLayout();
      this.refreshProfiles();
      if (ev.can_id) this.select(ev.can_id);
    }
  }
}
