import { $, clock, el, fold, icon, perFrame } from '/util.js';
import { t } from '/lang.js';

const PART_SECS = 600;
const marks = globalThis.CSS?.highlights;

function setMark(name, ranges, priority = 0) {
  if (!marks) return;
  if (!ranges.length) {
    marks.delete(name);
    return;
  }
  const h = new Highlight(...ranges);
  h.priority = priority;
  marks.set(name, h);
}

/** The words of a run as text that goes after `before` characters; tells where every word starts. */
function glue(run, before, onWord) {
  const joined = new Set(run.j);
  let text = '';
  run.w.forEach((w, i) => {
    if (before + text.length && !joined.has(i)) text += ' ';
    onWord?.(before + text.length, i);
    text += w;
  });
  return text;
}

/** The last index for which `key(i) <= value`, or -1 if there is none. */
function lastAtMost(length, key, value) {
  let lo = 0;
  let hi = length;
  while (lo < hi) {
    const mid = (lo + hi) >> 1;
    if (key(mid) <= value) lo = mid + 1;
    else hi = mid;
  }
  return lo - 1;
}

/**
 * The transcript. A paragraph is one text node; words exist only as positions in it,
 * so a recording of many hours scrolls as easily as a one-minute one.
 */
export class Transcript {
  constructor({ onSeek, onMenu, onEdit }) {
    this.feed = $('feed');
    this.down = $('downBtn');
    this.onSeek = onSeek;
    this.onMenu = onMenu;
    this.onEdit = onEdit;
    this.clear();

    let moved = false;
    let downAt = null;
    this.feed.addEventListener('pointerdown', (e) => {
      downAt = [e.clientX, e.clientY];
      moved = false;
    });
    this.feed.addEventListener('pointermove', (e) => {
      if (downAt && Math.hypot(e.clientX - downAt[0], e.clientY - downAt[1]) > 4) moved = true;
      this.pointer = e;
      this.hover();
    });
    this.feed.addEventListener('pointerleave', () => {
      this.pointer = null;
      this.hover();
    });
    this.feed.addEventListener('click', (e) => {
      downAt = null;
      if (e.target.closest('.fix')) return;
      const pen = e.target.closest('.pen');
      if (pen) return this.edit(this.paras[pen.closest('.msg').dataset.i]);
      const at = e.target.closest('.at');
      if (at) return this.onSeek(this.paras[at.closest('.msg').dataset.i].s);
      // Text was being selected, it was not a click on a word.
      if (moved || e.detail > 1 || !getSelection().isCollapsed) return;
      const hit = this.wordAt(e);
      if (hit) this.onSeek(this.startOf(hit));
    });
    this.feed.addEventListener('contextmenu', (e) => {
      const para = this.paras[e.target.closest('.msg')?.dataset.i];
      if (!para || e.target.closest('.fix')) return;
      e.preventDefault();
      const hit = this.wordAt(e);
      this.onMenu(e, para, this.startOf(hit) ?? para.s, hit && para.at[hit.w]);
    });
    // The person is scrolling: stop following the playback.
    const manual = () => {
      this.touched = performance.now();
      this.setFollow(false);
    };
    this.feed.addEventListener('wheel', manual, { passive: true });
    this.feed.addEventListener('touchmove', manual, { passive: true });
    this.feed.addEventListener('keydown', (e) => {
      if (['PageUp', 'PageDown', 'Home', 'End', 'ArrowUp', 'ArrowDown'].includes(e.key)) manual();
    });
    this.feed.addEventListener('pointerdown', (e) => {
      if (e.target === this.feed && e.offsetX >= this.feed.clientWidth) manual();
    });
    this.feed.addEventListener('scroll', perFrame(() => {
      this.atEnd = this.feed.scrollHeight - this.feed.scrollTop - this.feed.clientHeight < 60;
      this.refreshDown();
      // Show the time at the top only when the person scrolls, not when text arrives by itself.
      if (performance.now() - (this.touched ?? -1e9) < 1000) {
        this.touched = performance.now();
        this.feed.classList.add('moving');
      }
      clearTimeout(this.still);
      this.still = setTimeout(() => this.feed.classList.remove('moving'), 900);
    }), { passive: true });
    this.down.onclick = () => {
      if (this.live) this.toEnd(true);
      else if (this.now) {
        this.setFollow(true);
        this.reveal(this.now, true);
      } else this.toEnd(true);
    };
    new ResizeObserver(() => {
      if (this.live && this.atEnd) this.toEnd();
    }).observe(this.feed);
  }

  clear() {
    this.editing?.finish(true);
    this.soft = [];
    this.paras = [];
    this.words = 0;
    this.langs = new Set();
    this.now = null;
    this.playing = false;
    this.follow = true;
    this.live = false;
    this.atEnd = true;
    this.hits = [];
    this.hit = -1;
    this.query = '';
    this.part = null;
    this.typing = null;
    this.feed.replaceChildren();
    this.feed.scrollTop = 0;
    for (const name of ['word', 'hover', 'found', 'found-now']) setMark(name, []);
    this.refreshDown();
  }

  load(rec) {
    this.clear();
    // A short recording does not need time marks.
    this.divided = (rec.total_secs || 0) > PART_SECS * 1.5;
    this.perLine = Math.max(24, Math.min(this.feed.clientWidth - 70, 710) / (parseFloat(getComputedStyle(this.feed).getPropertyValue('--fs')) * 0.5));
    const hold = document.createDocumentFragment();
    this.root = hold;
    for (const p of rec.paragraphs) this.addPara(p);
    this.root = this.feed;
    this.feed.append(hold);
  }

  // --- Filling ---

  addPara(run) {
    const prev = this.paras.at(-1);
    const p = { i: this.paras.length, s: run.s, e: run.e, l: run.l, at: [], times: [], node: document.createTextNode('') };
    const partNo = this.divided ? Math.floor(p.s / PART_SECS) : 0;
    let first = !prev || prev.l !== p.l || p.s - prev.e > 20;
    if (!this.part || this.partNo !== partNo) {
      this.partNo = partNo;
      this.part = el('section', 'part');
      if (this.divided) {
        const head = el('div', 'part-t');
        head.append(el('span', 'pill', clock(partNo * PART_SECS)));
        this.part.append(head);
      }
      this.root.append(this.part);
      first = true;
    }
    p.el = el('div', first ? 'msg first last' : 'msg last');
    if (!first) prev.el.classList.remove('last');
    p.el.dataset.i = p.i;
    p.bubble = el('div', 'bubble');
    // Arabic and Hebrew are written from right to left.
    p.bubble.dir = 'auto';
    p.txt = el('span', 'txt');
    p.txt.append(p.node);
    p.time = el('button', 'at');
    p.time.title = t('Play from here');
    p.time.dir = 'ltr';
    const pen = el('button', 'pen');
    pen.title = t('Correct the text');
    pen.setAttribute('aria-label', t('Correct the text'));
    // The same is in the menu: a second stop at every paragraph would only be in the way of the Tab key.
    pen.tabIndex = -1;
    pen.append(icon('edit'));
    p.bubble.append(p.txt, p.time, pen);
    p.el.append(p.bubble);
    this.paras.push(p);

    if (p.l && !this.langs.has(p.l)) {
      this.langs.add(p.l);
      if (this.langs.size > 1) this.paras.forEach((x) => this.stamp(x));
    }
    this.stamp(p);
    this.addWords(p, run);
    this.part.append(p.el);
    return p;
  }

  stamp(p) {
    p.time.replaceChildren(...(this.langs.size > 1 && p.l ? [el('i', '', p.l.split('-')[0].toUpperCase())] : []), clock(p.s));
  }

  addWords(p, run) {
    p.node.appendData(glue(run, p.node.length, (at, i) => {
      p.at.push(at);
      p.times.push(run.s * 1000 + run.t[i * 2], run.s * 1000 + run.t[i * 2 + 1]);
    }));
    p.e = run.e;
    p.folded = null;
    this.words += run.w.length;
    // Approximate height while the paragraph is off screen: the closer it is, the calmer the scrollbar.
    const lines = Math.ceil((p.node.length + 9) / this.perLine);
    p.el.style.containIntrinsicSize = `auto ${lines * 22 + 17}px`;
  }

  /** New words during transcription. */
  append(runs) {
    const stick = this.atEnd;
    this.clearSoft();
    for (const run of runs) {
      const p = this.paras[run.p];
      if (p) this.addWords(p, run);
      else this.addPara(run).el.classList.add('fresh');
    }
    if (this.typing) this.feed.append(this.typing);
    if (this.query) this.search(this.query, false);
    if (stick) this.toEnd();
  }

  /** Words from the microphone that are not final yet. They stand where the final ones will. */
  partial(runs) {
    const stick = this.atEnd;
    this.clearSoft();
    for (const run of runs) {
      const p = this.paras[run.p];
      if (p) {
        const span = el('span', 'soft', glue(run, p.node.length));
        p.txt.append(span);
        this.soft.push(span);
        continue;
      }
      const row = el('div', 'msg first last');
      const bubble = el('div', 'bubble');
      bubble.dir = 'auto';
      bubble.append(el('span', 'soft', glue(run, 0)));
      row.append(bubble);
      (this.part ?? this.feed).append(row);
      this.soft.push(row);
    }
    if (stick) this.toEnd();
  }

  clearSoft() {
    this.soft.forEach((node) => node.remove());
    this.soft = [];
  }

  /** `live`: text is being added at the end; `dots`: show that more is coming. */
  setLive(live, dots = live) {
    this.live = live;
    if (!live) this.clearSoft();
    if (dots === !!this.typing) return this.refreshDown();
    this.typing?.remove();
    this.typing = null;
    if (dots) {
      this.typing = el('div', 'part');
      const row = el('div', 'msg first last');
      const bubble = el('div', 'bubble typing');
      bubble.append(el('i'), el('i'), el('i'));
      row.append(bubble);
      this.typing.append(row);
      this.feed.append(this.typing);
    }
    this.refreshDown();
  }

  // --- Corrections ---

  /** Turns a paragraph into a text field; `caret` is the place of the cursor, `draft` is a text that was not saved. */
  edit(p, caret = p.node.length, draft = p.node.data) {
    this.editing?.finish(true);
    const field = el('textarea');
    field.value = draft;
    field.spellcheck = true;
    field.lang = p.l || '';
    field.dir = 'auto';
    field.setAttribute('aria-label', t('Text of the paragraph'));
    const save = el('button', 'link', t('Save'));
    const cancel = el('button', 'link', t('Cancel'));
    const end = el('div', 'fix-end');
    end.append(el('small', '', t('Enter saves, Esc cancels')), cancel, save);
    const box = el('div', 'fix');
    box.append(field, end);

    const follow = this.follow;
    this.setFollow(false);
    const finish = (keep) => {
      if (this.editing?.field !== field) return;
      this.editing = null;
      const text = field.value.trim().replace(/\s+/g, ' ');
      box.remove();
      p.el.classList.remove('editing');
      if (follow) this.setFollow(true);
      if (keep && text !== p.node.data) this.onEdit(p, text);
    };
    this.editing = { field, finish };
    save.onclick = () => finish(true);
    cancel.onclick = () => finish(false);
    // Pressing a button must not take the focus from the field first.
    end.onpointerdown = (e) => e.preventDefault();
    field.onblur = () => document.hasFocus() && finish(true);
    field.onkeydown = (e) => {
      if (e.isComposing || !['Enter', 'Escape'].includes(e.key)) return;
      e.preventDefault();
      e.stopPropagation();
      finish(e.key === 'Enter');
      this.feed.focus({ preventScroll: true });
    };
    p.bubble.append(box);
    p.el.classList.add('editing');
    field.focus({ preventScroll: true });
    field.setSelectionRange(caret, caret);
  }

  /** Puts the corrected words into a paragraph. */
  replace(index, run) {
    const p = this.paras[index];
    const now = this.now?.p === p ? this.startOf(this.now) : null;
    this.words -= p.at.length;
    p.at = [];
    p.times = [];
    p.node.data = '';
    this.addWords(p, run);
    if (this.query) this.search(this.query, false);
    if (now != null) this.markTime(now, true);
  }

  text() {
    return this.paras.map((p) => p.node.data).join('\n\n');
  }

  // --- Words ---

  range({ p, w }) {
    const r = new Range();
    r.setStart(p.node, p.at[w]);
    r.setEnd(p.node, w + 1 < p.at.length ? this.wordEnd(p, w) : p.node.length);
    return r;
  }

  wordEnd(p, w) {
    const next = p.at[w + 1];
    return p.node.data[next - 1] === ' ' ? next - 1 : next;
  }

  startOf(hit) {
    return hit && hit.p.times[hit.w * 2] / 1000;
  }

  wordAt({ clientX: x, clientY: y }) {
    const pos = document.caretPositionFromPoint?.(x, y);
    const node = pos?.offsetNode;
    const row = node?.nodeType === 3 && node.parentElement.closest('.msg');
    const p = row && this.paras[row.dataset.i];
    if (!p || p.node !== node) return null;
    const w = lastAtMost(p.at.length, (i) => p.at[i], pos.offset);
    if (w < 0) return null;
    const hit = { p, w };
    // A click in the empty space to the right of a line is not a click on a word.
    for (const r of this.range(hit).getClientRects()) {
      if (x >= r.left - 4 && x <= r.right + 4 && y >= r.top - 4 && y <= r.bottom + 4) return hit;
    }
    return null;
  }

  hover = perFrame(() => {
    const e = this.pointer;
    const hit = e && !e.buttons && e.target.closest?.('.txt') ? this.wordAt(e) : null;
    const key = hit ? hit.p.i * 1e6 + hit.w : -1;
    if (key === this.hoverKey) return;
    this.hoverKey = key;
    setMark('hover', hit ? [this.range(hit)] : []);
  });

  find(secs) {
    const i = lastAtMost(this.paras.length, (k) => this.paras[k].s, secs + 0.02);
    const p = this.paras[i];
    if (!p?.at.length) return null;
    const w = lastAtMost(p.at.length, (k) => p.times[k * 2], secs * 1000 + 20);
    return { p, w: Math.max(0, w) };
  }

  /** Marks the word being spoken and keeps it in view. */
  markTime(secs, force) {
    const hit = this.find(secs);
    if (hit?.p === this.now?.p && hit?.w === this.now?.w && !force) return;
    this.now = hit;
    setMark('word', hit ? [this.range(hit)] : [], 1);
    if (hit && this.follow) this.reveal(hit, force);
    this.refreshDown();
  }

  unmark() {
    this.now = null;
    setMark('word', []);
    this.refreshDown();
  }

  setFollow(on) {
    if (this.follow === on) return;
    this.follow = on;
    this.refreshDown();
  }

  // --- Scrolling ---

  /** Shows a word if it is out of view. Long distances are jumped at once. */
  reveal(hit, center) {
    const box = this.feed.getBoundingClientRect();
    const r = this.range(hit).getBoundingClientRect();
    const top = r.top - box.top;
    if (top > 50 && r.bottom < box.bottom - (center ? 40 : box.height * 0.22)) return;
    const delta = top - box.height * 0.3;
    if (Math.abs(delta) < box.height * 1.6) {
      this.feed.scrollBy({ top: delta, behavior: this.smooth() });
      return;
    }
    // The heights of unseen paragraphs are approximate: get close first, then adjust.
    hit.p.el.scrollIntoView({ block: 'center' });
    requestAnimationFrame(() => {
      const y = this.range(hit).getBoundingClientRect().top - box.top;
      this.feed.scrollBy({ top: y - box.height * 0.3 });
    });
  }

  /** Shows the place where these words were said. */
  goTo(secs) {
    const hit = this.find(secs);
    if (!hit) return;
    this.reveal(hit, true);
    this.flash(hit.p);
  }

  smooth() {
    return matchMedia('(prefers-reduced-motion: reduce)').matches ? 'auto' : 'smooth';
  }

  toEnd(smooth) {
    const f = this.feed;
    const far = f.scrollHeight - f.scrollTop > f.clientHeight * 3;
    this.atEnd = true;
    f.scrollTo({ top: f.scrollHeight, behavior: smooth && !far ? this.smooth() : 'auto' });
    if (far) requestAnimationFrame(() => (f.scrollTop = f.scrollHeight));
  }

  refreshDown() {
    let show = false;
    let label = t('Down');
    if (this.live) show = !this.atEnd;
    else if (this.now && !this.follow) {
      show = this.playing;
      label = t('To the playback position');
    }
    this.down.hidden = !show;
    this.down.title = label;
    this.down.setAttribute('aria-label', label);
  }

  flash(p) {
    p.el.classList.remove('flash');
    void p.el.offsetWidth;
    p.el.classList.add('flash');
  }

  // --- Search ---

  /** Returns [index of the current one, total]. Starts from the match closest to `near` seconds or to the visible place. */
  search(query, jump = true, near = null) {
    const needle = fold(query.trim().replace(/\s+/g, ' '));
    this.query = needle && query;
    const current = this.hits[this.hit];
    this.hits = [];
    this.hit = -1;
    if (needle) {
      for (const p of this.paras) {
        p.folded ??= fold(p.node.data);
        for (let i = p.folded.indexOf(needle); i >= 0; i = p.folded.indexOf(needle, i + needle.length)) {
          this.hits.push({ p, i, n: needle.length });
        }
      }
    }
    if (this.hits.length) {
      let from = 0;
      if (jump) {
        const row = near == null ? this.firstVisible() : (this.find(near)?.p.i ?? 0);
        from = this.hits.findIndex((h) => h.p.i >= row);
      } else if (current) {
        from = this.hits.findIndex((h) => h.p === current.p && h.i === current.i);
      }
      this.hit = Math.max(0, from);
    }
    setMark('found', this.hits.map((h) => this.hitRange(h)), 2);
    this.showHit(jump);
    return [this.hit + 1, this.hits.length];
  }

  step(by) {
    if (!this.hits.length) return [0, 0];
    this.hit = (this.hit + by + this.hits.length) % this.hits.length;
    this.showHit(true);
    return [this.hit + 1, this.hits.length];
  }

  hitRange(h) {
    const r = new Range();
    r.setStart(h.p.node, h.i);
    r.setEnd(h.p.node, h.i + h.n);
    return r;
  }

  showHit(scroll) {
    const h = this.hits[this.hit];
    setMark('found-now', h ? [this.hitRange(h)] : [], 3);
    if (h && scroll) {
      this.setFollow(false);
      this.reveal({ p: h.p, w: Math.max(0, lastAtMost(h.p.at.length, (i) => h.p.at[i], h.i)) }, true);
    }
  }

  firstVisible() {
    const box = this.feed.getBoundingClientRect();
    return Math.max(0, lastAtMost(this.paras.length, (i) => this.paras[i].el.getBoundingClientRect().top, box.top));
  }
}
