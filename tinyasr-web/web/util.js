import { explain, lang, t } from '/lang.js';

export const $ = (id) => document.getElementById(id);

export function el(tag, cls, text) {
  const node = document.createElement(tag);
  if (cls) node.className = cls;
  if (text != null) node.textContent = text;
  return node;
}

const mold = document.createElement('template');
export function svg(html) {
  mold.innerHTML = html;
  return mold.content.firstElementChild;
}
export const icon = (name) => svg(`<svg class="i" aria-hidden="true"><use href="#i-${name}"/></svg>`);
export const setIcon = (button, name) => button.querySelector('use').setAttribute('href', '#i-' + name);
export const ring = () => svg('<svg class="ring" viewBox="0 0 44 44" aria-hidden="true"><circle cx="22" cy="22" r="20"/></svg>');
/** Progress ring: `part` from 0 to 1, or null when the length is unknown. */
export function setRing(node, part) {
  node.classList.toggle('wait', part == null);
  node.firstElementChild.style.strokeDashoffset = 126 * (1 - Math.max(part ?? 0.25, 0.03));
}

export const store = {
  get(key, fallback) {
    try {
      return JSON.parse(localStorage.getItem('tinyasr.' + key)) ?? fallback;
    } catch {
      return fallback;
    }
  },
  set(key, value) {
    try {
      localStorage.setItem('tinyasr.' + key, JSON.stringify(value));
    } catch { /* storage is unavailable: the setting lives until the window is closed */ }
  },
};

export const clamp = (v, lo, hi) => Math.min(Math.max(v, lo), hi);

export function clock(secs) {
  const s = Math.max(0, Math.floor(secs || 0));
  const mmss = String(s % 60).padStart(2, '0');
  const m = Math.floor(s / 60);
  return m < 60 ? `${m}:${mmss}` : `${Math.floor(m / 60)}:${String(m % 60).padStart(2, '0')}:${mmss}`;
}

export function span(secs) {
  const min = Math.round(secs / 60);
  if (secs < 60) return t('{0} s', Math.max(1, Math.round(secs)));
  if (min < 60) return t('{0} min', min);
  return min % 60 ? t('{0} h {1} min', Math.floor(min / 60), min % 60) : t('{0} h', min / 60);
}

const hhmm = new Intl.DateTimeFormat(lang, { hour: '2-digit', minute: '2-digit' });
const weekday = new Intl.DateTimeFormat(lang, { weekday: 'short' });
const date = new Intl.DateTimeFormat(lang, { day: '2-digit', month: '2-digit', year: '2-digit' });
/** Time of a recording in the list, as in Telegram: hours today, a day this week, then a date. */
export function when(iso) {
  const d = new Date(iso);
  const midnight = new Date().setHours(0, 0, 0, 0);
  if (d >= midnight) return hhmm.format(d);
  return midnight - d < 6 * 864e5 ? weekday.format(d) : date.format(d);
}

const MEDIA = /\.(mp4|mkv|mov|webm|avi|wmv|m4v|ts|flv|3gp|mpe?g|mp3|og[ga]|opus|m4a|wav|flac|aac|wma|amr|aiff)$/i;
export const nameOf = (rec) => rec.title.replace(MEDIA, '') || rec.title;
export const isActive = (rec) => ['queued', 'processing', 'recording'].includes(rec.status);
export const partOf = (rec) => (rec.total_secs > 0 ? clamp(rec.processed_secs / rec.total_secs, 0, 1) : null);

const languages = new Intl.DisplayNames([lang], { type: 'language', languageDisplay: 'standard' });
/** Name of a language by its code, with a capital letter. */
export function langName(code) {
  // The only one the browser does not know.
  const name = code === 'ba' ? t('Bashkir') : languages.of(code);
  return name[0].toUpperCase() + name.slice(1);
}

/** Text in the form used for search. The length does not change, so match positions fit the original text. */
export function fold(text) {
  let low = text.toLowerCase();
  if (low.length !== text.length) {
    low = Array.from({ length: text.length }, (_, i) => {
      const c = text[i].toLowerCase();
      return c.length === 1 ? c : text[i];
    }).join('');
  }
  return low.replaceAll('ё', 'е');
}

export async function api(path, method = 'GET', body) {
  let resp;
  try {
    resp = await fetch('/api/' + path, {
      method,
      headers: { 'X-UI-Language': lang, ...(body && { 'Content-Type': 'application/json' }) },
      body: body && JSON.stringify(body),
    });
  } catch {
    throw new Error(t('The program is not responding. Restart it'));
  }
  const json = await resp.json().catch(() => null);
  if (!resp.ok) throw Object.assign(new Error(explain(json?.message) || t('Error {0}', resp.status)), { code: json?.error, json });
  return json;
}

/** At most once per frame. */
export function perFrame(fn) {
  let id = 0;
  return () => {
    id ||= requestAnimationFrame(() => {
      id = 0;
      fn();
    });
  };
}

/** Dragging with the mouse: `move(event)` until release, then `end()`. */
export function drag(handle, start) {
  handle.addEventListener('pointerdown', (e) => {
    if (e.button) return;
    const { move, end } = start(e) ?? {};
    if (!move) return;
    e.preventDefault();
    handle.setPointerCapture(e.pointerId);
    const stop = () => {
      handle.removeEventListener('pointermove', move);
      handle.removeEventListener('lostpointercapture', stop);
      end?.();
    };
    handle.addEventListener('pointermove', move);
    handle.addEventListener('lostpointercapture', stop);
  });
}

export const NO_SOUND = 'The file has no audio track';

/** Why it failed. Old recordings hold the output of ffmpeg or a Russian message instead. */
export function failure(rec) {
  const text = rec.error || 'Could not transcribe';
  return explain(text.includes('does not contain any stream') ? NO_SOUND : text);
}
