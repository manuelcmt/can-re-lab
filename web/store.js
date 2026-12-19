// Browser storage of the lab (IndexedDB "can-lab"): vehicle profiles (DBC text, vehicle details,
// signal provenance, saved gauges), recordings (CANREC1 bytes) and settings. Nothing leaves the
// machine; profiles export as .dbc / .json, recordings as .canrec.

const DB = 'can-lab';
const VERSION = 1;

function open() {
  return new Promise((resolve, reject) => {
    const r = indexedDB.open(DB, VERSION);
    r.onupgradeneeded = () => {
      const db = r.result;
      if (!db.objectStoreNames.contains('profiles')) db.createObjectStore('profiles', { keyPath: 'id' });
      if (!db.objectStoreNames.contains('recordings')) db.createObjectStore('recordings', { keyPath: 'name' });
      if (!db.objectStoreNames.contains('settings')) db.createObjectStore('settings');
    };
    r.onsuccess = () => resolve(r.result);
    r.onerror = () => reject(r.error);
  });
}

const req = (r) => new Promise((resolve, reject) => { r.onsuccess = () => resolve(r.result); r.onerror = () => reject(r.error); });

export class Store {
  #db = null;
  async #tx(store, mode = 'readonly') {
    this.#db ??= await open();
    return this.#db.transaction(store, mode).objectStore(store);
  }
  async all(store) { return req((await this.#tx(store)).getAll()); }
  async get(store, key) { return req((await this.#tx(store)).get(key)); }
  async put(store, value, key) { return req((await this.#tx(store, 'readwrite')).put(value, key)); }
  async delete(store, key) { return req((await this.#tx(store, 'readwrite')).delete(key)); }
  async setting(key, fallback = null) { return (await this.get('settings', key)) ?? fallback; }
  async setSetting(key, value) { return this.put('settings', value, key); }
}

export function slugify(name) {
  const s = name.toLowerCase().normalize('NFKD').replace(/[^a-z0-9]+/g, '-').replace(/^-+|-+$/g, '');
  return s || 'vehicle';
}

/** Vehicle profiles: a DBC plus details, per-signal provenance and saved gauges. The active
 * profile's DBC is loaded into the engine; every schema change is written back with save(). */
export class Profiles {
  constructor(store, engine) {
    this.store = store;
    this.engine = engine;
    this.active = null; // the active profile object
    this.listeners = new Set();
  }

  onChange(fn) { this.listeners.add(fn); }
  #changed() { for (const fn of this.listeners) fn(this.active); }

  async list() {
    const all = await this.store.all('profiles');
    return all.sort((a, b) => a.name.localeCompare(b.name));
  }

  async init() {
    const id = await this.store.setting('activeProfile');
    if (id) await this.activate(id).catch(() => this.activate(null));
    else this.#changed();
  }

  /** `from`: 'empty' | 'copy' (the active profile) | 'file' (with dbcText). */
  async create({ name, make = '', model = '', year = '', notes = '' }, { from = 'empty', dbcText = '' } = {}) {
    if (!name?.trim()) throw new Error('name the profile');
    const existing = new Set((await this.list()).map((p) => p.id));
    let id = slugify(name);
    for (let i = 2; existing.has(id); i++) id = `${slugify(name)}-${i}`;
    let dbc = '';
    let signals = {};
    let gauges = [];
    if (from === 'copy') {
      if (!this.active) throw new Error('no active profile to copy');
      dbc = (await this.engine.call('export_dbc')).text;
      signals = structuredClone(this.active.signals ?? {});
      gauges = structuredClone(this.active.gauges ?? []);
    } else if (from === 'file') {
      dbc = dbcText;
    }
    const now = Date.now();
    const p = { id, name: name.trim(), make, model, year, notes, dbc, signals, gauges, created: now, updated: now };
    await this.store.put('profiles', p);
    await this.activate(id);
    return p;
  }

  async activate(id) {
    if (!id) {
      this.active = null;
      await this.engine.call('load_dbc', { text: '' });
      await this.store.setSetting('activeProfile', null);
      this.#changed();
      return null;
    }
    const p = await this.store.get('profiles', id);
    if (!p) throw new Error(`no profile '${id}'`);
    await this.engine.call('load_dbc', { text: p.dbc ?? '' });
    this.active = p;
    await this.store.setSetting('activeProfile', id);
    this.#changed();
    return p;
  }

  async updateDetails(details) {
    if (!this.active) throw new Error('no active profile');
    Object.assign(this.active, details, { updated: Date.now() });
    await this.store.put('profiles', this.active);
    this.#changed();
  }

  /** Writes the engine's DBC back into the active profile (after any schema change). */
  async save() {
    if (!this.active) return;
    this.active.dbc = (await this.engine.call('export_dbc')).text;
    this.active.updated = Date.now();
    await this.store.put('profiles', this.active);
    this.#changed();
  }

  /** Provenance of a signal, merged: {method, recording, verified, field, factor, offset, unit, at}. */
  async noteSignal(key, info) {
    if (!this.active) return;
    this.active.signals ??= {};
    this.active.signals[key] = { ...(this.active.signals[key] ?? {}), ...info, at: Date.now() };
    await this.save();
  }

  async forgetSignal(key) {
    if (!this.active?.signals?.[key]) return;
    delete this.active.signals[key];
    this.active.gauges = (this.active.gauges ?? []).filter((g) => g.signal !== key);
    await this.save();
  }

  async setGauges(gauges) {
    if (!this.active) return;
    this.active.gauges = gauges;
    await this.save();
  }

  async remove(id) {
    await this.store.delete('profiles', id);
    if (this.active?.id === id) await this.activate(null);
  }

  /** The whole profile as JSON (details, DBC, provenance, gauges), for backup or another machine. */
  exportJson() {
    return JSON.stringify(this.active, null, 2);
  }

  async importJson(text) {
    const p = JSON.parse(text);
    if (!p?.name) throw new Error('not a CAN Lab profile');
    return this.create(p, { from: 'file', dbcText: p.dbc ?? '' }).then(async (np) => {
      np.signals = p.signals ?? {};
      np.gauges = p.gauges ?? [];
      await this.store.put('profiles', np);
      return this.activate(np.id);
    });
  }
}
