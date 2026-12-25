'use strict';

// Local search index. Add a row for each new destination, relative to docs/.
const pages = [
  ['Getting started', 'Documentation', 'guide/index.html', 'quick start download setup'],
  ['Install from source', 'Getting started', 'guide/index.html#install', 'git clone cargo rust binary install'],
  ['Connect a provider', 'Getting started', 'guide/index.html#provider', 'api keys anthropic openai gemini'],
  ['Start a session', 'Getting started', 'guide/index.html#start', 'launch workspace terminal tui'],
  ['Run headless', 'Getting started', 'guide/index.html#headless', 'scripts ci run command line automation'],
  ['Keyboard shortcuts', 'Terminal interface', 'guide/terminal.html#keys', 'tui keys tab enter escape palette ctrl'],
  ['Add file context', 'Terminal interface', 'guide/terminal.html#context', 'tui workspace prompt attach path range'],
  ['Review permissions', 'Terminal interface', 'guide/terminal.html#approvals', 'tui ask approve allow deny'],
  ['Resume a session', 'Terminal interface', 'guide/terminal.html#sessions', 'tui history continue conversation'],
  ['Slash command reference', 'Terminal interface', 'guide/terminal.html#commands', 'palette check checkpoint policy egress mcp lsp'],
  ['Configuration files', 'Configuration', 'guide/configuration.html', 'zij.toml settings global project paths'],
  ['Models and providers', 'Configuration', 'guide/configuration.html#providers', 'zij.toml default_agent /model'],
  ['Inspect your settings', 'Configuration', 'guide/configuration.html#settings', 'zij config'],
  ['Session history and replay', 'Sessions', 'guide/sessions.html#durability', 'durable events reconnect replay transcript'],
  ['Headless run options', 'Sessions', 'guide/sessions.html#run-options', 'run session continue model agent json silent auto yolo'],
  ['Session commands', 'Sessions', 'guide/sessions.html#commands', 'search fork revert export share stats'],
  ['Scheduled task configuration', 'Scheduled tasks', 'guide/tasks.html#config', 'tasks.toml cron enabled policy'],
  ['Task grants and sandbox caps', 'Scheduled tasks', 'guide/tasks.html#policy', 'allowlist resources memory process egress'],
  ['Misfires and recovery', 'Scheduled tasks', 'guide/tasks.html#misfires', 'overdue grace overlap lease OutcomeUnknown'],
  ['Built-in tools', 'Tools', 'guide/tools.html#catalog', 'read write edit patch shell webfetch websearch lsp MCP'],
  ['Workspace file behavior', 'Tools', 'guide/tools.html#filesystem', 'symlink ACL owner permissions hard links secret files'],
  ['Language servers', 'Tools', 'guide/tools.html#lsp', 'LSP diagnostics rename references code action checkpoint'],
  ['Project instructions', 'Project context', 'guide/context.html#init', 'AGENTS.md import graph manifest ignores'],
  ['Prompt layers', 'Project context', 'guide/context.html#prompts', 'system tool prompt editor diff administrator host'],
  ['Extension bundles', 'Project context', 'guide/context.html#extensions', 'install bundle git commit skills agents commands hooks'],
  ['MCP servers', 'Integrations', 'guide/integrations.html#mcp', 'stdio remote OAuth resources prompts egress'],
  ['Voice input and voice mode', 'Integrations', 'guide/integrations.html#voice', 'dictation STT TTS VAD local model setup'],
  ['Permission and sandbox modes', 'Security', 'guide/security.html#sandbox', 'secure minimal capability per session task egress'],
  ['Linux system service', 'Security', 'guide/security.html#linux', 'multi-user helper systemd cgroup ACL'],
  ['Linux service installation', 'Linux system service', 'guide/linux-service.html#install', 'systemd group helper cgroup scheduled'],
  ['FreeBSD service and ACLs', 'FreeBSD system service', 'guide/freebsd-service.html#install', 'rc.d Capsicum workspace getfacl setfacl'],
  ['Daemon and crate architecture', 'Architecture', 'guide/architecture.html#shape', 'supervisor user host workspace host run service'],
  ['Build and test', 'Architecture', 'guide/architecture.html#build', 'cargo test fmt clippy Rust'],
  ['Troubleshoot daemon and sandbox', 'Troubleshooting', 'guide/troubleshooting.html#daemon', 'endpoint helper unavailable authorization worker'],
  ['User & workspace', 'JSON schemas', 'schema/index.html', 'toml versions configuration fields permissions $schema'],
  ['System policy', 'JSON schemas', 'schema/system.html', 'toml administrator security sandbox network $schema'],
  ['zij overview', 'Home', 'index.html', 'demo preview interactive github terminal']
];
const root = document.documentElement.dataset.root;
const finder = document.querySelector('.finder');
const query = finder.querySelector('input');
const matches = finder.querySelector('.matches');
function results() {
  const terms = query.value.toLowerCase().trim().split(/\s+/);
  matches.replaceChildren();
  for (const row of pages) {
    const text = row.join(' ').toLowerCase();
    if (!terms.every(word => text.includes(word))) continue;
    const link = document.createElement('a');
    link.href = root + row[2];
    link.textContent = row[0];
    const label = document.createElement('span');
    label.textContent = row[1];
    link.append(label);
    matches.append(link);
  }
  const count = matches.childElementCount;
  finder.querySelector('small').textContent = count ? `${count} ${count === 1 ? 'result' : 'results'} · Enter to open · Esc to close` : 'No matches. Try “model”, “session”, or “schema”.';
  matches.scrollTop = 0;
}
function search() {
  query.value = '';
  results();
  finder.showModal();
  query.focus();
}
document.querySelector('.search-open').addEventListener('click', search);
finder.querySelector('[data-close]').addEventListener('click', () => finder.close());
query.addEventListener('input', results);
matches.addEventListener('click', event => {
  if (event.target.closest('a')) finder.close();
});
document.addEventListener('keydown', event => {
  if (event.metaKey || event.ctrlKey || event.altKey || event.key !== '/') return;
  if (event.target.closest('input,textarea,[contenteditable],dialog') || document.querySelector('dialog[open]')) return;
  event.preventDefault();
  search();
});
finder.addEventListener('keydown', event => {
  if (event.key === 'Enter' && event.target === query) matches.firstElementChild?.click();
  if (!['ArrowDown', 'ArrowUp'].includes(event.key) || !matches.childElementCount) return;
  event.preventDefault();
  const items = [query, ...matches.children];
  const index = Math.max(0, items.indexOf(event.target));
  items[(index + (event.key === 'ArrowDown' ? 1 : -1) + items.length) % items.length].focus();
});
for (const dialog of document.querySelectorAll('dialog')) {
  dialog.addEventListener('click', event => {
    if (event.target !== dialog) return;
    const box = dialog.getBoundingClientRect();
    if (event.clientX < box.left || event.clientX > box.right || event.clientY < box.top || event.clientY > box.bottom) dialog.close();
  });
}

// The preview switches between fixed transcripts. It never evaluates input.
const viewer = document.querySelector('.viewer');
if (viewer) {
  const choices = document.querySelectorAll('.example');
  const sessions = document.querySelectorAll('.session');
  choices.forEach((button, index) => button.addEventListener('click', () => {
    choices.forEach((choice, i) => {
      choice.setAttribute('aria-pressed', String(index === i));
      sessions[i].hidden = index !== i;
    });
  }));
  const slot = document.querySelector('.terminal-slot');
  const terminal = slot.querySelector('.console');
  const expand = slot.querySelector('.enlarge');
  expand.addEventListener('click', () => {
    if (viewer.open) return viewer.close();
    slot.style.height = `${slot.offsetHeight}px`;
    viewer.append(terminal);
    expand.setAttribute('aria-label', 'Close terminal preview');
    viewer.showModal();
    expand.focus();
  });
  viewer.addEventListener('close', () => {
    slot.append(terminal);
    slot.style.height = '';
    expand.setAttribute('aria-label', 'Expand terminal preview');
    expand.focus({preventScroll: true});
  });
}

const navigation = document.querySelector('.side details');
if (navigation) {
  const narrow = matchMedia('(max-width: 780px)');
  const arrange = () => { navigation.open = !narrow.matches; };
  arrange();
  narrow.addEventListener('change', arrange);
}

// Offer the actual text when the browser blocks clipboard access.
for (const button of document.querySelectorAll('button.copy')) {
  const label = button.querySelector('span');
  const oldLabel = label.textContent;
  const original = button.getAttribute('aria-label');
  let timer;
  button.addEventListener('click', async () => {
    const text = button.dataset.url ? new URL(button.dataset.url, location.href).href : button.closest('.snippet').querySelector('code').textContent;
    try {
      await navigator.clipboard.writeText(text);
      label.textContent = 'Copied';
      button.setAttribute('aria-label', 'Copied');
      button.classList.add('copied');
      clearTimeout(timer);
      timer = setTimeout(() => {
        label.textContent = oldLabel;
        button.setAttribute('aria-label', original);
        button.classList.remove('copied');
      }, 1800);
    } catch {
      window.prompt('Copy this text:', text);
    }
  });
}
