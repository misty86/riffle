// In-app updates, seamless: a quiet check a few seconds after launch (and
// every 6 hours) downloads a new version in the background. It installs by
// itself when Riffle is closed, or right away with "Перезапустить", which
// comes back to the same track and position. "Что нового" shows the release
// notes before, and once after, an update.
(() => {
  const { invoke } = window.__TAURI__.core;
  const { listen } = window.__TAURI__.event;
  const RESUME = 'riffle.resume';
  const SEEN = 'riffle.version';

  // ---------- markdown, the little the notes use ----------
  const esc = (s) => s.replace(/[&<>"]/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;' })[c]);
  const inline = (s) => esc(s).replace(/\*\*(.+?)\*\*/g, '<b>$1</b>').replace(/`([^`]+)`/g, '<kbd>$1</kbd>');
  function markdown(text) {
    let html = '';
    let list = false;
    for (const raw of text.split('\n')) {
      const line = raw.trim();
      if (/^[-*] /.test(line)) {
        if (!list) { html += '<ul>'; list = true; }
        html += `<li>${inline(line.slice(2))}</li>`;
        continue;
      }
      if (list) { html += '</ul>'; list = false; }
      if (!line || line.startsWith('<!--')) continue;
      html += line.startsWith('#') ? `<h3>${inline(line.replace(/^#+\s*/, ''))}</h3>` : `<p>${inline(line)}</p>`;
    }
    return list ? html + '</ul>' : html;
  }
  /// The release notes without the install instructions.
  const changesOnly = (notes) => (notes || '').split(/^##\s+Установка/m)[0].trim();
  /// One version's part of CHANGELOG.md.
  function section(changelog, version) {
    const out = [];
    let inside = false;
    for (const line of changelog.split('\n')) {
      if (/^## /.test(line)) {
        if (inside) break;
        inside = line.slice(3).trim().split(/\s/)[0] === version;
        continue;
      }
      if (inside) out.push(line);
    }
    return out.join('\n').trim();
  }

  // ---------- "Что нового" window ----------
  const notes = document.createElement('div');
  notes.className = 'modal hidden';
  notes.innerHTML =
    '<div class="modal-box notes-box"><h2></h2><div class="notes-body"></div><div class="modal-actions"></div></div>';
  document.body.append(notes);
  const notesTitle = notes.querySelector('h2');
  const notesBody = notes.querySelector('.notes-body');
  const notesActions = notes.querySelector('.modal-actions');

  function showNotes(title, md, buttons) {
    notesTitle.textContent = title;
    notesBody.innerHTML = markdown(md || 'Описание изменений не нашлось.');
    notesActions.replaceChildren(
      ...buttons.map(([text, cls, action]) => {
        const b = document.createElement('button');
        b.textContent = text;
        b.className = cls;
        b.addEventListener('click', () => { closeNotes(); action && action(); });
        return b;
      }),
    );
    notes.classList.remove('hidden');
  }
  const closeNotes = () => notes.classList.add('hidden');
  let downOnOverlay = false;
  notes.addEventListener('mousedown', (e) => { downOnOverlay = e.target === notes; });
  notes.addEventListener('click', (e) => {
    if (downOnOverlay && e.target === notes) closeNotes();
    downOnOverlay = false;
  });
  // While it is open, keys belong to it (no sorting behind it by accident).
  window.addEventListener('keydown', (e) => {
    if (notes.classList.contains('hidden')) return;
    e.stopImmediatePropagation();
    if (e.key === 'Escape' || e.key === 'Enter') { e.preventDefault(); closeNotes(); }
  }, true);

  // ---------- bar and settings row ----------
  const bar = document.createElement('div');
  bar.className = 'update-bar hidden';
  bar.innerHTML =
    '<span class="ub-text"></span>' +
    '<button class="ub-notes">Что нового</button>' +
    '<button class="ub-go">Перезапустить</button>' +
    '<button class="ub-close" title="Скрыть: обновление установится, когда закроешь Riffle">✕</button>';
  document.querySelector('.top-actions').prepend(bar);
  const barText = bar.querySelector('.ub-text');

  const row = document.createElement('div');
  row.className = 'update-row';
  row.innerHTML =
    '<div><b>Обновления</b><br /><small class="ur-text"></small></div>' +
    '<button class="ur-notes hidden">Что нового</button>' +
    '<button class="ur-btn">Проверить</button>';
  document.querySelector('#settings .modal-actions').before(row);
  const rowText = row.querySelector('.ur-text');
  const rowNotes = row.querySelector('.ur-notes');
  const rowBtn = row.querySelector('.ur-btn');

  let current = '';
  let found = null; // { version, notes }
  let downloading = false;
  let ready = false;

  function offerNotes() {
    showNotes(`Что нового в ${found.version}`, changesOnly(found.notes), [
      ['Позже, при выходе', 'ghost'],
      ['Перезапустить сейчас', 'primary', restartNow],
    ]);
  }

  function showReady() {
    barText.textContent = `Обновление ${found.version} готово`;
    bar.title = 'Установится само, когда закроешь Riffle. «Перезапустить» — сразу, с тем же треком.';
    bar.classList.remove('hidden');
    rowText.textContent = `Версия ${current} · ${found.version} скачана, установится при выходе`;
    rowNotes.classList.remove('hidden');
    rowBtn.textContent = 'Перезапустить';
    rowBtn.disabled = false;
  }

  async function download() {
    if (downloading || ready || !found) return;
    downloading = true;
    rowText.textContent = `Версия ${current} · скачивается ${found.version}…`;
    rowBtn.disabled = true;
    try {
      await invoke('download_update');
      ready = true;
      showReady();
    } catch (e) {
      rowText.textContent = `Не удалось скачать ${found.version}: ${e}`;
      rowBtn.textContent = 'Повторить';
      rowBtn.disabled = false;
    } finally {
      downloading = false;
    }
  }

  async function check() {
    const u = await invoke('check_update');
    if (u) {
      found = u;
      download();
    }
    return u;
  }

  async function restartNow() {
    // Back to the same place after the restart.
    const st = S.status || {};
    localStorage.setItem(RESUME, JSON.stringify({
      at: Date.now(), tab: S.tab, cur: S.cur, key: st.key || null, position: st.position || 0, playing: !!st.playing,
    }));
    barText.textContent = 'Перезапуск…';
    rowText.textContent = 'Перезапуск…';
    bar.querySelectorAll('button').forEach((b) => { b.hidden = true; });
    try {
      await invoke('restart_to_update');
    } catch (e) {
      localStorage.removeItem(RESUME);
      ready = false;
      bar.querySelectorAll('button').forEach((b) => { b.hidden = false; });
      barText.textContent = `Не удалось обновить: ${e}`;
      rowText.textContent = `Не удалось обновить: ${e}`;
      download();
    }
  }

  listen('update-progress', ({ payload }) => {
    if (downloading && found) {
      rowText.textContent = `Версия ${current} · скачивается ${found.version}…${payload == null ? '' : ` ${payload}%`}`;
    }
  });

  bar.querySelector('.ub-notes').addEventListener('click', (e) => { e.currentTarget.blur(); offerNotes(); });
  bar.querySelector('.ub-go').addEventListener('click', (e) => { e.currentTarget.blur(); restartNow(); });
  bar.querySelector('.ub-close').addEventListener('click', () => bar.classList.add('hidden'));
  rowNotes.addEventListener('click', () => { rowNotes.blur(); offerNotes(); });
  rowBtn.addEventListener('click', async () => {
    rowBtn.blur();
    if (ready) return restartNow();
    if (found) return download();
    rowBtn.disabled = true;
    rowText.textContent = 'Проверяю…';
    try {
      if (!(await check())) rowText.textContent = `Версия ${current} · последняя`;
    } catch (e) {
      rowText.textContent = `Не удалось проверить: ${e}`;
    }
    if (!downloading) rowBtn.disabled = false;
  });

  const quiet = () => { if (!found) check().catch(() => {}); };
  setTimeout(quiet, 4000);
  setInterval(quiet, 6 * 3600 * 1000);

  // ---------- after an update: what's new, and back to the same track ----------
  const cfgReady = () => new Promise((r) => {
    const t = setInterval(() => { if (S.cfg && S.lists) { clearInterval(t); r(); } }, 100);
  });

  window.__TAURI__.app.getVersion().then(async (v) => {
    current = v;
    if (!found) rowText.textContent = `Версия ${v}`;
    const seen = localStorage.getItem(SEEN);
    if (seen === v) return;
    await cfgReady();
    localStorage.setItem(SEEN, v);
    // No record yet: updated from a version without this window, unless this
    // is a fresh install (nothing set up).
    if (seen || S.cfg.inbox) {
      const text = section(await invoke('changelog'), v);
      if (text) showNotes(`Riffle обновлён до ${v}`, text, [['Понятно', 'primary']]);
    }
  });

  /// Called by app.js once the library is loaded.
  window.resumeAfterUpdate = async () => {
    let r = null;
    try { r = JSON.parse(localStorage.getItem(RESUME) || 'null'); } catch (_) { /* ignore */ }
    localStorage.removeItem(RESUME);
    if (!r || Date.now() - r.at > 10 * 60 * 1000) return;
    if (r.tab && r.tab !== S.tab && S.lists[r.tab]) switchTab(r.tab);
    if (r.cur && S.lists[S.tab].some((e) => e.rel === r.cur)) select(r.cur);
    if (r.key && r.playing) {
      const [kind, rel] = splitKey(r.key);
      if ((S.lists[kind] || []).some((e) => e.rel === rel)) {
        await invoke('play', { kind, rel, start: Math.max(0, r.position - 1) }).catch(() => {});
      }
    }
  };
})();
