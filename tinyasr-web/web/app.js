import { $, NO_SOUND, api, clock, el, failure, icon, isActive, nameOf, partOf, ring, setRing, span, store } from '/util.js';
import { count, explain, lang, t, translatePage } from '/lang.js';
import { choice, dialog, fail, isMenuOpen, menu, toast } from '/ui.js';
import { Transcript } from '/transcript.js';
import { Player } from '/player.js';
import { Sidebar } from '/sidebar.js';

const LANG_MODES = [
  ['auto', t('Detect automatically'), t('For each phrase separately, languages can alternate')],
  ['ru', t('Russian')],
  ['en', t('English')],
  ['uk', t('Ukrainian')],
];
const LANG_NAMES = Object.fromEntries(LANG_MODES.slice(1).map(([code, name]) => [code, lang === 'ru' ? name.toLowerCase() : name]));
const inWindow = !!window.ipc;
translatePage();

const recs = new Map();
const removed = new Set();
/** Deleted ones that can still be brought back. */
const undoable = new Map();
let current = null;
/** Pieces of text that arrived while the recording itself was still loading. */
let early = null;
let opening = 0;

const transcript = new Transcript({
  onSeek(secs) {
    const rec = recs.get(current);
    if (!rec?.source_exists) return toast(t('Recording file not found, nothing to play'));
    transcript.setFollow(true);
    player.seek(secs, true);
  },
  onMenu(e, para, secs) {
    const picked = getSelection().toString();
    menu(e, [
      picked && { icon: 'copy', text: t('Copy selection'), run: () => copy(picked, t('Copied')) },
      { icon: 'copy', text: t('Copy paragraph'), run: () => copy(para.node.data, t('Paragraph copied')) },
      { icon: 'play', text: t('Play from {0}', clock(secs)), run: () => transcript.onSeek(secs) },
      { icon: 'clock', text: t('Copy time'), run: () => copy(clock(secs), t('Time copied')) },
    ]);
  },
});
const player = new Player({
  onTime: (secs, jumped) => transcript.markTime(secs, jumped),
  onState(on) {
    transcript.playing = on;
    transcript.refreshDown();
  },
});
const sidebar = new Sidebar({ recs, onOpen: open, onMenu: (e, rec) => menu(e, recordMenu(rec)) });

// --- Open recording ---

async function open(id, { query, near } = {}) {
  const rec = recs.get(id);
  if (!rec) return;
  if (current !== id) {
    closeSearch();
    await load(id);
    if (current !== id) return;
  }
  if (query) openSearch(query, near);
}

async function load(id) {
  const turn = ++opening;
  current = id;
  document.body.dataset.view = 'room';
  early = [];
  store.set('last', id);
  sidebar.select(id);
  transcript.clear();
  player.open(recs.get(id));
  showRoom();
  try {
    const full = await api(`history/${id}?compact=1`);
    if (turn !== opening) return;
    const { paragraphs, ...meta } = full;
    recs.set(id, meta);
    player.setPeaks(meta.peaks);
    transcript.load({ ...meta, paragraphs });
    const waiting = early;
    early = null;
    waiting.forEach(addChunk);
    showRoom();
    if (isActive(meta)) transcript.toEnd();
    else if (player.places[id]) transcript.markTime(player.places[id], true);
  } catch (e) {
    if (turn === opening) fail(e);
  }
}

function leave() {
  opening++;
  current = null;
  early = null;
  store.set('last', null);
  player.close();
  closeSearch();
  transcript.clear();
  sidebar.select(null);
  document.body.dataset.view = 'list';
  showRoom();
}

function addChunk(ev) {
  if (ev.id !== current) return;
  if (early) {
    early.push(ev);
    return;
  }
  const size = ev.runs.reduce((n, r) => n + r.w.length, 0);
  if (ev.base + size <= transcript.words) return;
  // A piece was missed, for example the computer was asleep: read the whole recording again.
  if (ev.base !== transcript.words) {
    load(current);
    return;
  }
  transcript.append(ev.runs);
}

function describe(rec) {
  if (rec.status === 'queued') return t('in queue');
  if (rec.status === 'processing') return transcript.words ? t('transcribing, text appears as it is ready') : t('listening to the beginning…');
  if (rec.status === 'error' && !rec.word_count) return t('not transcribed');
  const langs = rec.lang.split('+').map((l) => LANG_NAMES[l]).filter(Boolean).join(t(' and '));
  return [rec.total_secs && span(rec.total_secs), rec.word_count ? count(rec.word_count, 'word') : t('no speech found'), rec.word_count && langs].filter(Boolean).join(', ');
}

/** The strip under the title: progress or what went wrong, and one action. */
function noteFor(rec) {
  const part = partOf(rec);
  const at = clock(rec.processed_secs);
  switch (rec.status) {
    case 'queued':
      return { ring: null, title: t('In queue'), sub: t('Starts after the previous recording is done'), button: t('Remove from queue'), run: () => stop(rec) };
    case 'processing': {
      const left = rec.speed_x > 0 && rec.total_secs ? (rec.total_secs - rec.processed_secs) / rec.speed_x : null;
      const eta = left == null || rec.processed_secs / rec.speed_x < 6 ? '' : left < 50 ? t(', less than a minute left') : t(', about {0} left', span(left));
      return {
        ring: part, title: part == null ? t('Transcribing') : t('Transcribing, {0}%', Math.floor(part * 100)),
        sub: rec.total_secs ? t('{0} of {1}', at, clock(rec.total_secs)) + eta : at, button: t('Stop'), run: () => stop(rec),
      };
    }
    case 'error':
      if (failure(rec) === t(NO_SOUND)) return { bad: true, title: t('Nothing to transcribe'), sub: t(NO_SOUND) };
      return { bad: true, title: t('Could not transcribe'), sub: failure(rec), button: rec.source_exists ? t('Retry') : t('Locate file'), run: () => (rec.source_exists ? resume(rec) : relink(rec)) };
    case 'done':
      if (rec.source_exists) return null;
      return { bad: true, title: t('Recording file not found'), sub: rec.source_path, button: t('Locate file'), run: () => relink(rec) };
    default:
      if (!rec.source_exists) return { bad: true, title: t('Stopped at {0}, file not found', at), sub: rec.source_path, button: t('Locate file'), run: () => relink(rec) };
      return { icon: 'pause', title: t('Stopped at {0}', at), sub: rec.total_secs ? t('Total {0}. The finished text is saved', clock(rec.total_secs)) : t('The finished text is saved'), button: t('Continue'), run: () => resume(rec) };
  }
}

let noteRing = null;
function showRoom() {
  const rec = recs.get(current);
  $('room').hidden = !rec;
  $('hello').hidden = !!rec;
  $('helloCard').hidden = recs.size > 0;
  $('helloPill').hidden = recs.size === 0;
  showTitle();
  if (!rec) return;

  $('title').textContent = nameOf(rec);
  $('title').title = rec.source_path;
  $('subtitle').textContent = describe(rec);

  const note = noteFor(rec);
  $('note').hidden = !note;
  if (note) {
    $('note').classList.toggle('bad', !!note.bad);
    $('noteTitle').textContent = note.title;
    $('noteSub').textContent = note.sub || '';
    $('noteBtn').hidden = !note.button;
    $('noteBtn').textContent = note.button || '';
    $('noteBtn').onclick = note.run;
    if ('ring' in note) {
      if (!noteRing) $('noteMark').replaceChildren(icon('wave'), (noteRing = ring()));
      setRing(noteRing, note.ring);
    } else {
      noteRing = null;
      $('noteMark').replaceChildren(icon(note.icon || 'alert'));
    }
  }

  if (!early) {
    transcript.setLive(rec.status === 'processing');
    const none = $('feed').querySelector('.feed-none');
    const empty = rec.status === 'done' && !transcript.words;
    if (empty && !none) {
      const box = el('div', 'feed-none');
      box.append(el('span', 'pill', t('No speech was found in this recording')));
      $('feed').append(box);
    } else if (!empty) none?.remove();
  }
  for (const id of ['searchBtn', 'copyBtn', 'saveBtn']) $(id).disabled = !rec.word_count && !transcript.words;
}

let shownTitle = '';
function showTitle() {
  const busy = [...recs.values()].find((r) => r.status === 'processing');
  const part = busy && partOf(busy);
  const text = busy ? `${part == null ? '' : t('{0}%', Math.floor(part * 100)) + ' – '}${nameOf(busy)} – ${t('Fenek')}` : t('Fenek');
  if (text === shownTitle) return;
  shownTitle = text;
  document.title = text;
  window.ipc?.postMessage(JSON.stringify({ type: 'title', text }));
}

// --- Actions ---

async function copy(text, done) {
  try {
    await navigator.clipboard.writeText(text);
    toast(done, { ms: 1800 });
  } catch {
    toast(t('Could not copy: no access to the clipboard'));
  }
}
const copyAll = () => transcript.words && copy(transcript.text(), t('Full text copied'));

const act = (path, body) => api(path, 'POST', body).then(put).catch(fail);
const stop = (rec) => api(`jobs/${rec.id}/cancel`, 'POST').catch(fail);

function resume(rec) {
  // Stopped at the very beginning: there is nothing to continue, start over.
  if (rec.processed_secs > 0) return act(`jobs/${rec.id}/resume`);
  return again(rec, rec.lang_mode);
}

async function again(rec, lang) {
  if (current === rec.id) {
    transcript.clear();
    player.setPeaks('');
  }
  await act(`jobs/${rec.id}/restart`, { lang });
}

function askAgain(rec) {
  const pick = choice(LANG_MODES, rec.lang_mode === 'mixed' ? 'auto' : rec.lang_mode);
  dialog({ title: t('Transcribe again'), body: [pick], okText: t('Transcribe'), ok: () => void again(rec, pick.value) });
}

function askName(rec) {
  const input = el('input', 'line-in');
  input.value = nameOf(rec);
  input.maxLength = 200;
  input.setAttribute('aria-label', t('Title'));
  dialog({
    title: t('Recording title'),
    body: input,
    okText: t('Save'),
    ok: () => {
      const title = input.value.trim();
      if (!title) return false;
      if (title !== nameOf(rec)) api(`history/${rec.id}`, 'PATCH', { title }).then(put).catch(fail);
    },
  });
  input.select();
}

async function save(rec, format) {
  try {
    const { path } = await api(`history/${rec.id}/save`, 'POST', { format });
    if (path) toast(t('Saved: {0}', path.split('\\').pop()));
  } catch (e) {
    fail(e);
  }
}

async function relink(rec) {
  try {
    const { paths } = await api('pick-file', 'POST');
    if (paths.length) put(await api(`history/${rec.id}`, 'PATCH', { source_path: paths[0] }));
  } catch (e) {
    fail(e);
  }
}

function remove(rec) {
  const next = current === rec.id ? sidebar.neighbor(1) ?? sidebar.neighbor(-1) : null;
  recs.delete(rec.id);
  removed.add(rec.id);
  if (current === rec.id) {
    if (next && next !== rec.id && innerWidth > 720) open(next);
    else leave();
  }
  sidebar.render();
  showRoom();
  const gone = () => {
    undoable.delete(rec.id);
    return fetch(`/api/history/${rec.id}`, { method: 'DELETE', keepalive: true });
  };
  undoable.set(rec.id, gone);
  toast(t('Recording deleted'), {
    action: t('Undo'),
    ms: 6000,
    run() {
      undoable.delete(rec.id);
      removed.delete(rec.id);
      put(rec);
      open(rec.id);
      refresh();
    },
    expire: () => undoable.has(rec.id) && gone(),
  });
}

const saveItems = (rec) => [
  { icon: 'text', text: t('Text'), run: () => save(rec, 'txt') },
  { icon: 'clock', text: t('Text with timestamps'), run: () => save(rec, 'timed') },
  { icon: 'subs', text: t('SRT subtitles'), run: () => save(rec, 'srt') },
  { icon: 'subs', text: t('WebVTT subtitles'), run: () => save(rec, 'vtt') },
];

const recordMenu = (rec) => [
  rec.status === 'processing' && { icon: 'close', text: t('Stop'), run: () => stop(rec) },
  rec.word_count > 0 && { icon: 'save', text: t('Save text'), run: () => save(rec, 'txt') },
  rec.word_count > 0 && { icon: 'subs', text: t('Save subtitles'), run: () => save(rec, 'srt') },
  { icon: 'edit', text: t('Rename'), run: () => askName(rec) },
  rec.source_exists
    ? { icon: 'folder', text: t('Show in folder'), run: () => api(`history/${rec.id}/reveal`, 'POST').catch(fail) }
    : { icon: 'link', text: t('Locate file'), run: () => relink(rec) },
  rec.source_exists && !isActive(rec) && { icon: 'again', text: t('Transcribe again'), run: () => askAgain(rec) },
  '-',
  { icon: 'trash', text: t('Delete'), bad: true, run: () => remove(rec) },
];

// --- New files ---

async function addPaths(paths) {
  if (!paths.length) return;
  try {
    const { items, errors } = await api('jobs/local', 'POST', { paths, lang: store.get('lang', 'auto') });
    added(items);
    if (errors.length) toast(errors.length === 1 ? `${explain(errors[0].message)}: ${errors[0].path}` : t('Files that could not be added: {0}', errors.length), { ms: 6000 });
  } catch (e) {
    toast(e.code === 'missing_path' || e.json?.items ? t('There is no audio or video in the folder') : e.message, { ms: 6000 });
  }
}

function added(items) {
  if (!items.length) return;
  items.forEach(put);
  sidebar.clearSearch();
  open(items[0].id);
  if (items.length > 1) toast(t('Added: {0}', count(items.length, 'file')));
}

async function pickFiles() {
  try {
    await addPaths((await api('pick-file', 'POST')).paths);
  } catch (e) {
    if (e.code !== 'already_open') fail(e);
  }
}

/** An ordinary browser does not show file paths, so the contents are copied. */
async function upload(files) {
  for (const file of files) {
    const note = toast(t('Copying “{0}”…', file.name), { ms: 36e5 });
    try {
      const q = new URLSearchParams({ filename: file.name, lang: store.get('lang', 'auto') });
      const resp = await fetch(`/api/jobs?${q}`, { method: 'POST', body: file });
      const json = await resp.json();
      if (!resp.ok) throw new Error(json.message);
      added(json.items);
    } catch (e) {
      toast(t('“{0}”: {1}', file.name, explain(e.message) || t('could not read the file')), { ms: 6000 });
    } finally {
      note.expire();
    }
  }
}

function showDrop(n) {
  $('drop').hidden = n === 0;
  document.body.toggleAttribute('data-drag', n > 0);
  if (n) $('dropTitle').textContent = n > 1 ? t('Release to transcribe {0}', count(n, 'file')) : t('Release to transcribe');
}

if (!inWindow) {
  $('drop').querySelector('span').textContent = '';
  let depth = 0;
  addEventListener('dragenter', (e) => {
    if (!e.dataTransfer.types.includes('Files')) return;
    e.preventDefault();
    if (++depth === 1) showDrop(e.dataTransfer.items.length);
  });
  addEventListener('dragover', (e) => e.preventDefault());
  addEventListener('dragleave', () => {
    if (depth && --depth === 0) showDrop(0);
  });
  addEventListener('drop', (e) => {
    e.preventDefault();
    depth = 0;
    showDrop(0);
    upload([...e.dataTransfer.files]);
  });
}

/** The program window calls this. */
window.fenek = {
  dragEnter: (n) => showDrop(n),
  dragLeave: () => showDrop(0),
  dropPaths(paths) {
    showDrop(0);
    addPaths(paths);
  },
  closing() {
    flush().finally(() => window.ipc.postMessage('{"type":"closed"}'));
  },
};

function flush() {
  if (player.rec) player.savePlace($('media').currentTime);
  return Promise.allSettled([...undoable.values()].map((gone) => gone()));
}
addEventListener('pagehide', flush);

// --- Search in the text ---

const seekCount = ([n, all]) => {
  $('seekN').textContent = $('seekInput').value.trim() ? (all ? t('{0} of {1}', n, all.toLocaleString(lang)) : t('not found')) : '';
  $('seekPrev').disabled = $('seekNext').disabled = !all;
};

function openSearch(query, near) {
  if (!recs.get(current) || !transcript.words) return;
  $('seekBar').hidden = false;
  $('top').hidden = true;
  if (query != null) {
    $('seekInput').value = query;
    seekCount(transcript.search(query, true, near));
  } else {
    const picked = getSelection().toString().trim();
    if (picked && picked.length < 80) $('seekInput').value = picked;
    seekCount(transcript.search($('seekInput').value));
    $('seekInput').focus();
    $('seekInput').select();
  }
}

function closeSearch() {
  if ($('seekBar').hidden) return;
  $('seekBar').hidden = true;
  $('top').hidden = false;
  transcript.search('');
}

$('searchBtn').onclick = () => openSearch();
$('seekClose').onclick = closeSearch;
$('seekInput').oninput = (e) => seekCount(transcript.search(e.target.value));
$('seekPrev').onclick = () => seekCount(transcript.step(-1));
$('seekBar').onsubmit = (e) => {
  e.preventDefault();
  seekCount(transcript.step(1));
};
$('seekInput').onkeydown = (e) => {
  if (e.key === 'Enter' && e.shiftKey) {
    e.preventDefault();
    seekCount(transcript.step(-1));
  }
};

// --- Menu and settings ---

function setLook(key, value) {
  store.set(key, value);
  window.applyLook();
}

function settings() {
  const row = (title, hint, control) => {
    const box = el('div', 'set');
    const label = el('div', '', title);
    if (hint) label.append(el('small', '', hint));
    box.append(label, control);
    return box;
  };
  const speech = choice(LANG_MODES, store.get('lang', 'auto'), '', (v) => store.set('lang', v));
  const about = el('p', 'about', t('Fenek'));
  api('health').then((h) => (about.textContent = t('Fenek {0}, TinyASR model, GPL-3.0 license', h.version)), () => {});
  dialog({
    title: t('Settings'),
    body: [
      row(t('Theme'), '', choice([['system', t('Same as Windows')], ['light', t('Light')], ['dark', t('Dark')]], store.get('theme', 'system'), 'tabs', (v) => setLook('theme', v))),
      row(t('Text size'), '', choice([[13, 'S'], [15, 'M'], [17, 'L'], [20, 'XL']], store.get('fontSize', 15), 'tabs', (v) => setLook('fontSize', v))),
      row(t('Speech language'), t('For new files'), el('span')),
      speech,
      row(t('Interface language'), '', choice([['ru', 'Русский'], ['en', 'English']], lang, 'tabs', (v) => {
        store.set('ui', v);
        location.reload();
      })),
      about,
    ],
  });
}

function shortcuts() {
  const box = el('div', 'keys');
  for (const [key, what] of [
    [t('Space'), t('Play or pause')],
    ['← →', t('Back or forward 5 seconds')],
    ['J L', t('Back or forward 10 seconds')],
    ['V', t('Show or hide the video')],
    ['F', t('Video in full screen')],
    ['M', t('Mute or unmute')],
    ['Ctrl+O', t('Add files')],
    ['Ctrl+F', t('Find in the text of the recording')],
    ['Ctrl+K', t('Search all recordings')],
    ['Ctrl+Shift+C', t('Copy all text')],
    ['Alt+↑ ↓', t('Previous or next recording')],
    ['F2', t('Rename the recording')],
    ['Delete', t('Delete the recording')],
  ]) box.append(el('kbd', '', key), el('span', '', what));
  dialog({ title: t('Keyboard shortcuts'), body: box });
}

$('menuBtn').onclick = (e) => {
  const dark = document.documentElement.dataset.theme === 'dark';
  menu(e.currentTarget, [
    { icon: 'plus', text: t('Add files'), key: 'Ctrl+O', run: pickFiles },
    { icon: 'moon', text: t('Night mode'), on: dark, run: () => setLook('theme', dark ? 'light' : 'dark') },
    { icon: 'gear', text: t('Settings'), run: settings },
    { icon: 'keys', text: t('Keyboard shortcuts'), run: shortcuts },
  ]);
};
$('addBtn').onclick = $('helloAdd').onclick = pickFiles;
$('backBtn').onclick = leave;
$('copyBtn').onclick = copyAll;
$('saveBtn').onclick = (e) => menu(e.currentTarget, saveItems(recs.get(current)));
$('moreBtn').onclick = (e) => menu(e.currentTarget, recordMenu(recs.get(current)));

// The browser menu (Back, Reload) is of no use in the program.
addEventListener('contextmenu', (e) => {
  if (!e.target.closest('input')) e.preventDefault();
});

addEventListener('keydown', (e) => {
  if (isMenuOpen() || document.querySelector('dialog[open]')) return;
  const ctrl = e.ctrlKey || e.metaKey;
  const typing = e.target.closest('input');
  const rec = recs.get(current);
  // By key position, so that it works in the Russian layout too.
  const combo = (ctrl ? 'Ctrl+' : '') + (e.altKey ? 'Alt+' : '') + (e.shiftKey ? 'Shift+' : '') + e.code;
  const anywhere = {
    'Ctrl+KeyO': pickFiles,
    'Ctrl+KeyF': () => (rec ? openSearch() : $('find').focus()),
    'Ctrl+KeyK': () => $('find').select(),
    'Ctrl+Shift+KeyC': copyAll,
    'Alt+ArrowDown': () => open(sidebar.neighbor(1)),
    'Alt+ArrowUp': () => open(sidebar.neighbor(-1)),
    Escape: () => {
      if (!$('seekBar').hidden) closeSearch();
      else if (current) leave();
    },
  };
  const outside = rec && {
    Space: () => player.toggle(),
    ArrowLeft: () => player.skip(-5),
    ArrowRight: () => player.skip(5),
    KeyJ: () => player.skip(-10),
    KeyL: () => player.skip(10),
    KeyV: () => player.showScreen($('screen').hidden),
    KeyF: () => player.fullscreen(),
    KeyM: () => player.toggleMute(),
    F2: () => askName(rec),
    Delete: () => remove(rec),
  };
  const run = anywhere[combo] ?? (!typing && outside && outside[combo]);
  if (!run) return;
  // Space on a focused button presses it instead of the player.
  if (e.code === 'Space' && e.target.matches('button:focus-visible') && !e.target.closest('.list')) return;
  e.preventDefault();
  run();
});

// --- Connection to the program ---

/** Fresh details of a recording. */
function put(rec) {
  if (removed.has(rec.id)) return;
  const before = recs.get(rec.id);
  recs.set(rec.id, rec);
  const finished = before && isActive(before) && !isActive(rec) && rec.status !== 'cancelled';
  if (finished && (rec.id !== current || !document.hasFocus())) sidebar.markUnread(rec.id, rec.id !== current);
  sidebar.update(rec);
  if (rec.id !== current) return showTitle();
  player.sync(rec);
  // It is being transcribed again: the old text is out of date.
  if (rec.word_count === 0 && transcript.words && rec.status === 'queued') transcript.clear();
  showRoom();
}

function progress(ev) {
  const rec = recs.get(ev.id);
  if (!rec) return;
  const { processed_secs, total_secs, speed_x } = ev;
  Object.assign(rec, { processed_secs, total_secs, speed_x });
  if (ev.runs) rec.word_count = ev.base + ev.runs.reduce((n, r) => n + r.w.length, 0);
  sidebar.update(rec);
  if (ev.id === current) {
    if (ev.peaks) player.setPeaks(ev.peaks);
    showRoom();
  } else showTitle();
}

async function refresh() {
  const { items } = await api('history');
  recs.clear();
  for (const rec of items) if (!removed.has(rec.id)) recs.set(rec.id, rec);
  sidebar.render();
}

let started = false;
function connect() {
  const events = new EventSource('/api/events');
  const on = (name, fn) => events.addEventListener(name, (e) => fn(JSON.parse(e.data)));
  events.onopen = async () => {
    try {
      await refresh();
    } catch {
      return;
    }
    if (!started) {
      started = true;
      const last = store.get('last', null);
      const busy = [...recs.values()].find(isActive);
      if (innerWidth > 720 && recs.has(busy?.id ?? last)) load(busy?.id ?? last);
      else showRoom();
      document.fonts.ready.then(() => requestAnimationFrame(() => window.ipc?.postMessage('{"type":"ready"}')));
    } else if (current) {
      if (recs.has(current)) load(current);
      else leave();
    }
  };
  on('item', put);
  on('progress', progress);
  on('chunk', (ev) => {
    addChunk(ev);
    progress(ev);
  });
  on('removed', ({ id }) => {
    removed.add(id);
    recs.delete(id);
    if (current === id) leave();
    sidebar.render();
    showRoom();
  });
  on('engine', ({ error }) => error && toast(explain(error), { ms: 60000 }));
}
connect();
