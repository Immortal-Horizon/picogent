// Follow the system until a reader makes a choice. Set the token scope before paint.
(() => {
  const root = document.documentElement;
  const media = matchMedia('(prefers-color-scheme: dark)');
  let choice;
  try { choice = localStorage.getItem('zij.theme'); } catch {}
  function apply() {
    const dark = choice === 'dark' || (choice !== 'light' && media.matches);
    root.dataset.partowMode = dark ? 'dark' : 'light';
    const toggle = document.querySelector('.theme');
    if (toggle) {
      toggle.title = `Switch to ${dark ? 'light' : 'dark'} mode`;
      toggle.setAttribute('aria-label', toggle.title);
    }
  }
  apply();
  media.addEventListener('change', apply);
  document.addEventListener('DOMContentLoaded', () => {
    apply();
    document.querySelector('.theme').addEventListener('click', () => {
      choice = root.dataset.partowMode === 'dark' ? 'light' : 'dark';
      try { localStorage.setItem('zij.theme', choice); } catch {}
      apply();
    });
  });
})();
