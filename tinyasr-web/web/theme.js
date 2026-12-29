// Runs before the first paint, so that the window does not flash with a wrong theme or language.
(() => {
  const get = (key, fallback) => {
    try {
      return JSON.parse(localStorage.getItem('tinyasr.' + key)) ?? fallback;
    } catch {
      return fallback;
    }
  };
  const root = document.documentElement;
  // The server puts the language of Windows here, the settings win over it.
  root.lang = get('ui', root.lang);
  const system = matchMedia('(prefers-color-scheme: dark)');
  window.applyLook = () => {
    const theme = get('theme', 'system');
    const dark = theme === 'dark' || (theme === 'system' && system.matches);
    root.dataset.theme = dark ? 'dark' : 'light';
    root.style.setProperty('--fs', get('fontSize', 15) + 'px');
    root.style.setProperty('--side', get('sideWidth', 340) + 'px');
    window.ipc?.postMessage(JSON.stringify({
      type: 'theme', dark, caption: dark ? '#17212b' : '#ffffff', text: dark ? '#f1f5f8' : '#17212b',
    }));
  };
  system.addEventListener('change', window.applyLook);
  window.applyLook();
})();
