import { $, api, clamp, clock, drag, el, failure, fold, icon, isActive, nameOf, partOf, ring, setRing, store, when } from '/util.js';
import { t } from '/lang.js';

const TONES = ['#c0563f', '#b0701c', '#4d8a3c', '#2a8a92', '#3a7fc0', '#a8527c'];
const toneOf = (id) => TONES[[...id].reduce((n, c) => (n * 31 + c.charCodeAt(0)) >>> 0, 7) % TONES.length];

/** The list of recordings on the left and the search in it. */
export class Sidebar {
  constructor({ onOpen, onMenu, recs }) {
    this.recs = recs;
    this.rows = new Map();
    this.unread = new Set(store.get('unread', []));
    this.current = null;
    this.query = '';
    this.hits = new Map();
    this.list = $('list');
    this.onOpen = onOpen;

    this.list.addEventListener('click', (e) => {
      const row = e.target.closest('.row');
      if (row) onOpen(row.dataset.id, row.dataset.hit ? { query: this.query, near: +row.dataset.hit } : {});
    });
    this.list.addEventListener('contextmenu', (e) => {
      const row = e.target.closest('.row');
      e.preventDefault();
      if (!row) return;
      row.classList.add('menu-open');
      onMenu(e, recs.get(row.dataset.id)).onClose(() => row.classList.remove('menu-open'));
    });
    this.list.addEventListener('keydown', (e) => {
      const step = { ArrowDown: 1, ArrowUp: -1 }[e.key];
      if (!step) return;
      e.preventDefault();
      const all = [...this.list.querySelectorAll('.row')];
      all[all.indexOf(document.activeElement) + step]?.focus();
    });

    const find = $('find');
    let timer = 0;
    find.addEventListener('input', () => {
      this.query = find.value.trim();
      $('findX').hidden = !find.value;
      this.hits.clear();
      this.render();
      clearTimeout(timer);
      if (this.query.length > 1) timer = setTimeout(() => this.searchText(this.query), 140);
    });
    find.addEventListener('keydown', (e) => {
      if (e.key === 'Escape') this.clearSearch();
      else if (e.key === 'ArrowDown') this.list.querySelector('.row')?.focus();
      else if (e.key === 'Enter') this.list.querySelector('.row')?.click();
      else return;
      e.preventDefault();
      e.stopPropagation();
    });
    $('findX').onclick = () => {
      this.clearSearch();
      find.focus();
    };

    drag($('grip'), () => ({
      move: (e) => document.documentElement.style.setProperty('--side', `${clamp(e.clientX, 260, innerWidth * 0.46)}px`),
      end: () => store.set('sideWidth', $('side').offsetWidth),
    }));
    // Tomorrow "20:15" has to become a day of the week.
    setInterval(() => this.render(), 10 * 60e3);
  }

  clearSearch() {
    $('find').value = '';
    $('findX').hidden = true;
    this.query = '';
    this.hits.clear();
    this.render();
  }

  async searchText(query) {
    const { items } = await api('search?q=' + encodeURIComponent(query)).catch(() => ({ items: [] }));
    if (query !== this.query) return;
    this.hits = new Map(items.map((h) => [h.id, h]));
    this.searched = query;
    this.render();
  }

  // --- Rows ---

  row(rec) {
    let r = this.rows.get(rec.id);
    if (!r) {
      const node = el('button', 'row');
      node.dataset.id = rec.id;
      const ava = el('span', 'ava');
      ava.style.setProperty('--tone', toneOf(rec.id));
      ava.append(icon(rec.source_kind === 'mic' ? 'mic' : 'wave'));
      const a = el('span', 'row-a');
      const b = el('span', 'row-b');
      r = { node, ava, name: el('span', 'row-name'), when: el('time', 'row-when'), say: el('span', 'row-say'), len: el('span', 'row-len'), dot: el('span', 'row-new') };
      a.append(r.name, r.when);
      b.append(r.say, r.len, r.dot);
      const text = el('span');
      text.style.minWidth = 0;
      text.append(a, b);
      node.append(ava, text);
      this.rows.set(rec.id, r);
    }
    this.fill(r, rec);
    return r.node;
  }

  fill(r, rec) {
    const put = (node, text) => {
      if (node.textContent !== text) node.textContent = text;
    };
    put(r.name, nameOf(rec));
    r.name.title = rec.title;
    put(r.when, when(rec.created_at));
    put(r.len, rec.total_secs && !isActive(rec) ? clock(rec.total_secs) : '');
    r.dot.hidden = !this.unread.has(rec.id);
    r.node.classList.toggle('cur', rec.id === this.current);
    r.node.setAttribute('aria-current', rec.id === this.current);

    const hit = this.query && this.hits.get(rec.id);
    delete r.node.dataset.hit;
    if (hit) {
      r.node.dataset.hit = hit.secs;
      // The found word has to fit into the visible part of the row.
      const before = hit.before.length > 18 ? '…' + hit.before.slice(-18).replace(/^\S*\s/, '') : hit.before;
      r.say.replaceChildren(before, el('mark', '', hit.found), hit.after);
      r.say.className = 'row-say';
    } else {
      const [text, cls] = this.saying(rec);
      put(r.say, text);
      r.say.className = 'row-say ' + cls;
    }

    // A frame of the video
    if (rec.media_type === 'video' && rec.source_exists && !isActive(rec) && !r.img) {
      r.img = el('img');
      r.img.alt = '';
      r.img.loading = 'lazy';
      r.img.decoding = 'async';
      r.img.onload = () => r.img.classList.add('ok');
      r.img.onerror = () => r.img.remove();
      r.img.src = `/api/thumb/${rec.id}`;
      r.ava.append(r.img);
    }
    const busy = rec.status === 'processing';
    r.ava.classList.toggle('busy', busy);
    if (busy) {
      if (!r.ring) r.ava.append((r.ring = ring()));
      setRing(r.ring, partOf(rec));
    } else if (r.ring) {
      r.ring.remove();
      r.ring = null;
    }
  }

  saying(rec) {
    const part = partOf(rec);
    switch (rec.status) {
      case 'queued': return [t('In queue'), 'on'];
      case 'processing': return [part == null ? t('Transcribing…') : t('Transcribing, {0}%', Math.floor(part * 100)), 'on'];
      case 'recording': return [t('Recording…'), 'rec'];
      case 'error': return [failure(rec), 'bad'];
      case 'done': return rec.word_count ? [rec.preview, ''] : [t('No speech found'), ''];
      default: return [t('Stopped at {0}', clock(rec.processed_secs)), ''];
    }
  }

  /** Updates one recording without touching the others. */
  update(rec) {
    if (this.rows.has(rec.id)) this.fill(this.rows.get(rec.id), rec);
    else this.render();
  }

  order() {
    return [...this.recs.values()].sort((a, b) => b.created_at.localeCompare(a.created_at) || b.id.localeCompare(a.id));
  }

  render() {
    const all = this.order();
    for (const id of this.rows.keys()) if (!this.recs.has(id)) this.rows.delete(id);
    const out = [];
    if (!this.query) out.push(...all.map((r) => this.row(r)));
    else {
      const needle = fold(this.query);
      const named = all.filter((r) => fold(r.title).includes(needle));
      const inside = all.filter((r) => this.hits.has(r.id) && !named.includes(r));
      if (named.length) out.push(el('div', 'list-h', t('In titles')), ...named.map((r) => this.row(r)));
      if (inside.length) out.push(el('div', 'list-h', t('In text')), ...inside.map((r) => this.row(r)));
      if (!out.length && (this.searched === this.query || this.query.length < 2)) {
        out.push(el('p', 'list-none', t('Nothing found for “{0}”', this.query)));
      }
    }
    // Needless moves break focus and scrolling.
    const now = this.list.children;
    if (out.length === now.length && out.every((n, i) => n === now[i])) return;
    const focused = document.activeElement;
    this.list.replaceChildren(...out);
    if (focused?.isConnected && focused !== document.activeElement) focused.focus({ preventScroll: true });
  }

  select(id) {
    const before = this.current;
    this.current = id;
    if (id) this.markUnread(id, false);
    for (const x of [before, id]) {
      const rec = this.recs.get(x);
      if (rec && this.rows.has(x)) this.fill(this.rows.get(x), rec);
    }
    this.rows.get(id)?.node.scrollIntoView({ block: 'nearest' });
  }

  markUnread(id, on) {
    if (this.unread.has(id) === on) return;
    if (on) this.unread.add(id);
    else this.unread.delete(id);
    store.set('unread', [...this.unread].filter((x) => this.recs.has(x)));
    const rec = this.recs.get(id);
    if (rec && this.rows.has(id)) this.fill(this.rows.get(id), rec);
  }

  /** The neighbouring recording in the list. */
  neighbor(step) {
    const all = this.order();
    const i = all.findIndex((r) => r.id === this.current);
    return all[i < 0 ? 0 : i + step]?.id;
  }
}
