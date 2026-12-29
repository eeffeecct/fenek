import { $, clamp, el, icon } from '/util.js';
import { t } from '/lang.js';

// --- Menu ---

let closeMenu = null;
export const isMenuOpen = () => closeMenu !== null;

/**
 * Shows a menu at a button or under the cursor.
 * An item is { icon, text, key, bad, on, run }, '-' (a line) or a ready element.
 */
export function menu(at, items) {
  closeMenu?.();
  const box = el('div', 'menu');
  box.setAttribute('role', 'menu');
  box.tabIndex = -1;
  for (const item of items) {
    if (!item) continue;
    if (item === '-') {
      box.append(el('hr'));
      continue;
    }
    if (item instanceof Node) {
      box.append(item);
      continue;
    }
    const b = el('button', item.bad ? 'bad' : '');
    b.setAttribute('role', 'menuitem');
    if (item.icon) b.append(icon(item.icon));
    b.append(item.text);
    if (item.key) b.append(el('kbd', '', item.key));
    if (item.on != null) b.append(el('span', item.on ? 'switch on' : 'switch'));
    b.onclick = () => {
      close();
      item.run();
    };
    box.append(b);
  }
  const back = document.activeElement;
  const button = at instanceof Element ? at : null;
  document.body.append(box);

  const { offsetWidth: w, offsetHeight: h } = box;
  let x = at.clientX;
  let y = at.clientY;
  if (button) {
    const r = button.getBoundingClientRect();
    x = r.left + w > innerWidth - 8 ? r.right - w : r.left;
    y = r.bottom + 6 + h > innerHeight - 8 ? r.top - 6 - h : r.bottom + 6;
    button.setAttribute('aria-expanded', 'true');
  }
  const left = clamp(x + (button || x + w <= innerWidth - 8 ? 0 : -w), 8, Math.max(8, innerWidth - w - 8));
  const top = clamp(y, 8, Math.max(8, innerHeight - h - 8));
  box.style.left = left + 'px';
  box.style.top = top + 'px';
  const from = button ? button.getBoundingClientRect() : { left: x, top: y };
  box.style.transformOrigin = `${clamp(from.left - left, 0, w)}px ${from.top > top ? h : 0}px`;
  box.focus({ preventScroll: true });

  const outside = (e) => {
    if (!box.contains(e.target)) {
      // A second click on the same button only closes the menu.
      if (button?.contains(e.target)) addEventListener('click', (c) => c.stopPropagation(), { capture: true, once: true });
      close(false);
    }
  };
  const key = (e) => {
    const list = [...box.querySelectorAll('button, input')];
    const i = list.indexOf(document.activeElement);
    if (e.key === 'Escape' || e.key === 'Tab') close();
    else if (e.key === 'ArrowDown') list[(i + 1) % list.length]?.focus();
    else if (e.key === 'ArrowUp') list[(i <= 0 ? list.length : i) - 1]?.focus();
    else return;
    e.preventDefault();
    e.stopPropagation();
  };
  const away = () => close(false);
  function close(refocus = true) {
    box.remove();
    closeMenu = null;
    button?.removeAttribute('aria-expanded');
    removeEventListener('pointerdown', outside, true);
    removeEventListener('blur', away);
    removeEventListener('resize', away);
    if (refocus) back?.focus?.({ preventScroll: true });
    onClose?.();
  }
  let onClose = null;
  closeMenu = close;
  addEventListener('pointerdown', outside, true);
  addEventListener('blur', away);
  addEventListener('resize', away);
  box.addEventListener('keydown', key);
  return { box, close, onClose: (fn) => (onClose = fn) };
}

// --- Dialogs ---

let boxes = 0;

/** A dialog with a title. `ok` returns false to keep it open. */
export function dialog({ title, body, okText, ok, cancelText = t('Cancel'), closeText = t('Close'), bad }) {
  const box = el('dialog', 'box');
  const form = el('form');
  form.method = 'dialog';
  const h = el('h3', '', title);
  h.id = `box${++boxes}`;
  box.setAttribute('aria-labelledby', h.id);
  const content = el('div', 'box-body');
  content.append(...[body].flat());
  const end = el('div', 'box-end');
  if (okText) {
    const cancel = el('button', 'link', cancelText);
    cancel.type = 'button';
    cancel.onclick = () => box.close();
    end.append(cancel);
  }
  const main = el('button', bad ? 'link bad' : 'link', okText || closeText);
  end.append(main);
  form.append(h, content, end);
  form.onsubmit = (e) => {
    if (ok && ok() === false) e.preventDefault();
  };
  box.append(form);
  box.addEventListener('close', () => box.remove());
  // A click outside closes the dialog, but not when text was being selected and the mouse was released outside.
  let pressed = null;
  box.addEventListener('pointerdown', (e) => (pressed = e.target));
  box.addEventListener('click', (e) => {
    if (e.target === box && pressed === box) box.close();
  });
  document.body.append(box);
  box.showModal();
  return box;
}

/** A list to pick one from. Returns an element; the choice is in `.value`. */
export function choice(options, value, cls = '', onPick) {
  const box = el('div', cls);
  box.setAttribute('role', 'radiogroup');
  box.value = value;
  const buttons = options.map(([v, text, hint]) => {
    const b = el('button', cls ? '' : 'pick');
    b.type = 'button';
    b.setAttribute('role', 'radio');
    const label = el('span', '', text);
    if (hint) label.append(el('small', '', hint));
    b.append(label);
    b.onclick = () => pick(v, true);
    return b;
  });
  function pick(v, tell) {
    box.value = v;
    buttons.forEach((b, i) => {
      const on = options[i][0] === v;
      b.setAttribute('aria-checked', on);
      b.tabIndex = on ? 0 : -1;
      if (on && tell) b.focus();
    });
    if (tell) onPick?.(v);
  }
  box.addEventListener('keydown', (e) => {
    const step = { ArrowDown: 1, ArrowRight: 1, ArrowUp: -1, ArrowLeft: -1 }[e.key];
    if (!step) return;
    e.preventDefault();
    const i = options.findIndex(([v]) => v === box.value);
    pick(options[(i + step + options.length) % options.length][0], true);
  });
  box.append(...buttons);
  pick(value);
  return box;
}

// --- Notifications ---

export function toast(text, { action, run, expire, ms = 3500 } = {}) {
  const box = el('div', 'toast', text);
  let done = false;
  const finish = (fn) => {
    if (done) return;
    done = true;
    clearTimeout(timer);
    box.classList.add('out');
    setTimeout(() => box.remove(), 160);
    fn?.();
  };
  if (action) {
    const b = el('button', '', action);
    b.onclick = () => finish(run);
    box.append(b);
  }
  const timer = setTimeout(() => finish(expire), ms);
  $('toasts').append(box);
  while ($('toasts').children.length > 3) $('toasts').firstChild.remove();
  return { expire: () => finish(expire) };
}

export const fail = (e) => toast(e.message, { ms: 6000 });
