import { $, api, clock, el, icon, span, store } from '/util.js';
import { explain, t } from '/lang.js';
import { choice, dialog } from '/ui.js';

const BUSY = ['queued', 'waiting', 'starting', 'working'];
/** Fewer words than this have nothing to shorten. The same number is in notes.rs. */
const MIN_WORDS = 60;
/** Seconds of work for a word of the text, until it is measured on this computer. */
const USUAL_PACE = 0.07;

/**
 * Notes on the open recording: topics with the main points, written by the neural network on this computer.
 * They come from the program as a whole or, while they are being written, from topic number `base`.
 */
export class Notes {
  constructor({ onSeek, onShow, onMenu, onChange, onError }) {
    this.feed = $('notes');
    this.onSeek = onSeek;
    this.onShow = onShow;
    this.onChange = onChange;
    this.onError = onError;
    this.clear();
    this.feed.addEventListener('click', (e) => {
      const row = e.target.closest('.topic');
      if (!row) return;
      const secs = this.sections[row.dataset.i]?.start;
      if (e.target.closest('.at')) this.onSeek(secs);
      else if (e.target.closest('.pen')) this.onShow(secs);
    });
    this.feed.addEventListener('contextmenu', (e) => {
      if (!e.target.closest('.bubble:not(.typing)')) return;
      e.preventDefault();
      const section = this.sections[e.target.closest('.topic')?.dataset.i];
      onMenu(e, section ? this.lines(section) : this.state.brief, section?.start);
    });
  }

  clear() {
    this.id = null;
    this.state = null;
    this.sections = [];
    this.rows = [];
    this.now = -1;
    this.wanted = null;
    this.feed.replaceChildren();
    this.brief = this.card = this.typing = this.sign = null;
  }

  get busy() {
    return BUSY.includes(this.state?.state);
  }

  open(rec) {
    this.clear();
    this.id = rec.id;
    return this.refresh(rec);
  }

  /** The recording has changed: the notes may be out of date now. */
  async refresh(rec) {
    this.rec = rec;
    try {
      const state = await api(`notes/${rec.id}`);
      if (this.id === rec.id) this.update(state);
    } catch (e) {
      if (this.id === rec.id) this.onError(e);
    }
  }

  /** Fresh details from the program. */
  update(state) {
    if (state.id !== this.id) return;
    // Something was missed: read everything again.
    if (state.base > this.sections.length) return void this.refresh(this.rec);
    if (state.state === 'done' && this.busy && this.rec.word_count) store.set('notesPace', state.spent / this.rec.word_count);
    const stick = this.feed.scrollHeight - this.feed.scrollTop - this.feed.clientHeight < 60;
    this.state = state;
    this.sections.length = state.base;
    this.sections.push(...state.sections);
    this.show();
    if (stick && this.busy) this.feed.scrollTop = this.feed.scrollHeight;
    this.onChange();
  }

  show() {
    const { state, brief } = this.state;
    const empty = !this.sections.length && !brief;
    this.card?.remove();
    this.card = empty && !this.busy ? this.invite() : null;
    if (this.card) this.feed.append(this.card);

    if (!brief) {
      this.brief?.remove();
      this.brief = null;
    } else {
      if (!this.brief) {
        this.brief = this.bubble(t('In short'));
        this.brief.text = el('p');
        this.brief.bubble.append(this.brief.text);
        this.feed.prepend(this.brief);
      }
      if (this.brief.text.textContent !== brief) this.brief.text.textContent = brief;
    }

    for (const row of this.rows.splice(this.sections.length)) row.remove();
    this.sections.forEach((section, i) => {
      const key = JSON.stringify(section);
      const old = this.rows[i];
      if (old?.key === key) return;
      const row = this.topic(section, i);
      row.key = key;
      const before = this.rows[i - 1] ?? this.brief;
      if (old) old.replaceWith(row);
      else if (before) before.after(row);
      else this.feed.prepend(row);
      this.rows[i] = row;
    });

    const writing = ['starting', 'working'].includes(state);
    if (writing !== !!this.typing) {
      this.typing?.remove();
      this.typing = null;
      if (writing) {
        this.typing = el('div', 'part');
        const row = el('div', 'msg first last');
        const dots = el('div', 'bubble typing');
        dots.append(el('i'), el('i'), el('i'));
        row.append(dots);
        this.typing.append(row);
      }
    }
    if (this.typing) this.feed.append(this.typing);

    const signed = state === 'done';
    if (signed !== !!this.sign) {
      this.sign?.remove();
      this.sign = signed ? el('p', 'part sign', t('Written by a neural network. It can make mistakes: check what matters against the recording.')) : null;
    }
    if (this.sign) this.feed.append(this.sign);
  }

  bubble(title) {
    const part = el('div', 'part');
    const row = el('div', 'msg first last');
    const bubble = el('div', 'bubble');
    bubble.dir = 'auto';
    bubble.append(el('h3', '', title));
    row.append(bubble);
    part.append(row);
    part.bubble = bubble;
    return part;
  }

  topic({ start, title, points }, i) {
    const part = this.bubble(title);
    part.classList.add('topic');
    part.dataset.i = i;
    const list = el('ul');
    list.append(...points.map((p) => el('li', '', p)));
    const at = el('button', 'at', clock(start));
    at.title = t('Play from here');
    at.dir = 'ltr';
    const place = el('button', 'pen');
    place.title = t('Show in the text');
    place.setAttribute('aria-label', t('Show in the text'));
    place.append(icon('text'));
    part.bubble.prepend(at, place);
    part.bubble.append(list);
    if (i === this.now) part.classList.add('now');
    return part;
  }

  /** What to show while there are no notes. */
  invite() {
    const box = el('div', 'hello-card invite');
    box.append(el('h3', '', t('Notes')));
    if (!this.state.model) {
      box.append(
        el('p', '', t('Notes are written by a neural network that has to be downloaded first, 2.8 GB. Run this command in the folder of the program:')),
        el('code', '', '.\\prepare.ps1 -Notes'),
      );
      return box;
    }
    if (this.rec.word_count < MIN_WORDS) {
      box.append(el('p', '', t('This text is too short: it is quicker to read it whole.')));
      return box;
    }
    box.append(el('p', '', t('A neural network will read the text and write down the main points by topic, with the time of each. It runs on this computer, nothing is sent to the internet.')));
    box.append(this.language(this.wanted ?? this.state.lang, (v) => (this.wanted = v)));
    const button = el('button', 'btn', t('Make notes'));
    button.onclick = () => this.make(false, this.wanted ?? this.state.lang);
    const secs = this.rec.word_count * store.get('notesPace', USUAL_PACE);
    const end = el('div', 'hello-do');
    end.append(button, el('small', '', t('About {0}', span(Math.max(60, secs)))));
    box.append(end);
    return box;
  }

  /** The language to write in: the one of the recording until another is picked. */
  language(value, onPick) {
    const row = el('div', 'set');
    const name = t('Language of the notes');
    const pick = choice([['ru', 'Русский'], ['en', 'English']], value, 'tabs', onPick);
    pick.setAttribute('aria-label', name);
    row.append(el('div', '', name), pick);
    return row;
  }

  askAgain() {
    let { lang } = this.state;
    dialog({
      title: t('Make the notes again'),
      body: [el('p', '', t('The present notes will be replaced with new ones')), this.language(lang, (v) => (lang = v))],
      okText: t('Make'),
      ok: () => void this.make(true, lang),
    });
  }

  /** Without `lang` the notes stay in the language they were in. */
  make(again = false, lang = 'auto') {
    const { id } = this;
    return api(`notes/${id}`, 'POST', { again, lang }).then((state) => this.update(state), this.onError);
  }

  stop() {
    return api(`notes/${this.id}/stop`, 'POST').catch(this.onError);
  }

  /** The strip under the title: progress or what went wrong, and one action. */
  strip() {
    if (!this.state) return null;
    const { state, ready, left, stale, upto, error } = this.state;
    const stop = { button: t('Stop'), run: () => this.stop() };
    const more = { button: t('Continue'), run: () => this.make() };
    switch (state) {
      case 'queued':
        return { ring: null, title: t('Notes are in queue'), sub: t('Start after the previous ones are ready'), button: t('Remove from queue'), run: stop.run };
      case 'waiting':
        return { ring: ready || null, title: t('Notes are waiting'), sub: t('Transcription goes first, then the notes will continue'), ...stop };
      case 'starting':
        return { ring: ready || null, title: t('Starting the neural network'), sub: t('This takes a few seconds'), ...stop };
      case 'working': {
        const eta = left == null ? t('estimating the time…') : left < 60 ? t('less than a minute left') : t('about {0} left', span(left));
        return { ring: ready, title: t('Writing notes, {0}%', Math.floor(ready * 100)), sub: eta, ...stop };
      }
      case 'stopped':
        return { icon: 'pause', title: t('Notes are ready up to {0}', clock(upto)), sub: t('What is written is saved'), ...more };
      case 'error':
        return { bad: true, title: t('Could not make notes'), sub: explain(error), button: t('Retry'), run: more.run };
      default:
        if (!stale) return null;
        return { icon: 'alert', title: t('The text has changed since the notes were made'), sub: '', button: t('Make again'), run: () => this.make(true) };
    }
  }

  /** Marks the topic being played. */
  mark(secs) {
    const now = this.sections.findLastIndex((s) => s.start <= secs + 0.05);
    if (now === this.now) return;
    this.rows[this.now]?.classList.remove('now');
    this.now = now;
    this.rows[now]?.classList.add('now');
  }

  lines({ title, start, points }) {
    return [`${title} (${clock(start)})`, ...points.map((p) => `• ${p}`)].join('\n');
  }

  text() {
    return [this.state?.brief, ...this.sections.map((s) => this.lines(s))].filter(Boolean).join('\n\n');
  }
}
