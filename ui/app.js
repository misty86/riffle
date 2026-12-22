'use strict';

const { invoke } = window.__TAURI__.core;

const KINDS = ['inbox', 'fav', 'trash'];
const LABEL = { inbox: 'Входящие', fav: 'Избранное', trash: 'Мусор' };
const SWIPE_THRESHOLD = 110;
const MAX_ROWS = 3000;

const S = {
  cfg: null,
  lists: { inbox: [], fav: [], trash: [] },
  tab: 'inbox',
  cur: null,          // rel of the selected track in the current tab
  filter: '',
  history: [],        // undo stack: { from, to, rel (new path in `to`) }
  status: {},
  busy: false,
  seeking: false,
  endedKey: null,
  noticeKey: null,
  infoToken: 0,
};

const $ = (id) => document.getElementById(id);
// Play/pause as SVG: font glyphs (▶ ❚❚) sit off-center differently in every font.
// The triangle sits a bit right of the box center (optical centering).
const ICON = {
  play: '<svg viewBox="0 0 24 24" aria-hidden="true"><path d="M7.1 5.5v13L18.1 12z" stroke="currentColor" stroke-width="1.6" stroke-linejoin="round"/></svg>',
  pause: '<svg viewBox="0 0 24 24" aria-hidden="true"><rect x="6" y="5" width="4.2" height="14" rx="1.2"/><rect x="13.8" y="5" width="4.2" height="14" rx="1.2"/></svg>',
  prev: '<svg viewBox="0 0 24 24" aria-hidden="true"><rect x="5" y="5.5" width="2.4" height="13" rx="1"/><path d="M19 5.8v12.4a.8.8 0 0 1-1.2.7L9 12.7a.8.8 0 0 1 0-1.4l8.8-6.2a.8.8 0 0 1 1.2.7z"/></svg>',
  next: '<svg viewBox="0 0 24 24" aria-hidden="true"><rect x="16.6" y="5.5" width="2.4" height="13" rx="1"/><path d="M5 5.8v12.4a.8.8 0 0 0 1.2.7l8.8-6.2a.8.8 0 0 0 0-1.4L6.2 5.1A.8.8 0 0 0 5 5.8z"/></svg>',
  shuffle: '<svg viewBox="0 0 24 24" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M16 4h4v4M4 20 20 4M20 16v4h-4M14.5 14.5 20 20M4 4l5 5"/></svg>',
  repeat: '<svg viewBox="0 0 24 24" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="m17 2 3 3-3 3"/><path d="M4 11V9a4 4 0 0 1 4-4h12"/><path d="m7 22-3-3 3-3"/><path d="M20 13v2a4 4 0 0 1-4 4H4"/></svg>',
};
function setPlayIcon(btn, playing) {
  const want = playing ? 'pause' : 'play';
  if (btn.dataset.icon !== want) {
    btn.dataset.icon = want;
    btn.innerHTML = ICON[want];
  }
}

const el = {
  list: $('list'), search: $('search'), card: $('card'), empty: $('empty'), emptyText: $('empty-text'),
  cover: $('cover'), coverWrap: document.querySelector('.cover-wrap'), backdrop: $('backdrop'),
  title: $('title'), artist: $('artist'), album: $('album'), fmt: $('fmt'), where: $('where'),
  seek: $('seek'), pos: $('pos'), dur: $('dur'), volume: $('volume'), out: $('out-badge'),
  toast: $('toast'), toastText: $('toast-text'), toastUndo: $('toast-undo'),
  settings: $('settings'),
  stamps: {
    fav: document.querySelector('.stamp-fav'),
    trash: document.querySelector('.stamp-trash'),
    inbox: document.querySelector('.stamp-inbox'),
  },
};

// ---------- helpers ----------

const cmpRel = (a, b) => a.toLowerCase().localeCompare(b.toLowerCase());
const key = (kind, rel) => `${kind}:${rel}`;

function guess(rel) {
  const parts = rel.split('/');
  const file = parts[parts.length - 1];
  const dot = file.lastIndexOf('.');
  const ext = dot > 0 ? file.slice(dot + 1).toUpperCase() : '';
  const base = dot > 0 ? file.slice(0, dot) : file;
  const title = base.replace(/^\d{1,3}[\s.\-_]+/, '').trim() || base;
  return {
    title,
    artist: parts.length >= 2 ? parts[0] : '',
    album: parts.length >= 3 ? parts[parts.length - 2] : '',
    ext,
    folder: parts.slice(0, -1).join(' / '),
  };
}

function fmtTime(s) {
  if (!isFinite(s) || s < 0) s = 0;
  const m = Math.floor(s / 60);
  const sec = Math.floor(s % 60);
  return `${m}:${String(sec).padStart(2, '0')}`;
}

function setFill(range) {
  const pct = ((range.value - range.min) / (range.max - range.min)) * 100;
  range.style.setProperty('--fill', `${pct}%`);
}

function view() {
  const list = S.lists[S.tab];
  if (!S.filter) return list;
  const q = S.filter;
  return list.filter((e) => e.rel.toLowerCase().includes(q));
}

let toastTimer = null;
function toast(text, { undo = false, error = false, ms = 3500 } = {}) {
  el.toastText.textContent = text;
  el.toastUndo.classList.toggle('hidden', !undo);
  el.toast.classList.toggle('error', error);
  el.toast.classList.remove('hidden');
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => el.toast.classList.add('hidden'), ms);
}

const errText = (e) => (typeof e === 'string' ? e : (e && e.message) || String(e));

// ---------- rendering ----------

function renderCounts() {
  for (const k of KINDS) $(`count-${k}`).textContent = S.lists[k].length;
}

function renderTabs() {
  document.querySelectorAll('.tab').forEach((t) => t.classList.toggle('active', t.dataset.tab === S.tab));
  document.documentElement.style.setProperty('--accent', `var(--${S.tab})`);
}

function renderList() {
  const items = view();
  const frag = document.createDocumentFragment();
  const n = Math.min(items.length, MAX_ROWS);
  for (let i = 0; i < n; i++) {
    const { rel, cue_tracks } = items[i];
    const g = guess(rel);
    const row = document.createElement('div');
    row.className = 'row' + (rel === S.cur ? ' current' : '');
    row.dataset.rel = rel;
    row.innerHTML = '<div class="r-title"></div><div class="r-ext"></div><div class="r-sub"></div>';
    row.children[0].textContent = g.title;
    row.children[1].textContent = cue_tracks ? `${g.ext} · ✂${cue_tracks}` : g.ext;
    row.children[2].textContent = [g.artist, g.album].filter(Boolean).join(' — ');
    frag.appendChild(row);
  }
  if (items.length > MAX_ROWS) {
    const more = document.createElement('div');
    more.className = 'list-more';
    more.textContent = `…и ещё ${items.length - MAX_ROWS}. Уточни поиск.`;
    frag.appendChild(more);
  }
  el.list.replaceChildren(frag);
  markPlayingRow();
  scrollToCurrent();
}

function markCurrentRow() {
  el.list.querySelectorAll('.row.current').forEach((r) => r.classList.remove('current'));
  const row = el.list.querySelector(`.row[data-rel="${CSS.escape(S.cur || '')}"]`);
  if (row) row.classList.add('current');
  scrollToCurrent();
}

function scrollToCurrent() {
  const row = el.list.querySelector('.row.current');
  if (row) row.scrollIntoView({ block: 'nearest' });
}

function showCover(src) {
  if (src) {
    el.cover.src = src;
    el.coverWrap.classList.add('has-cover');
    el.backdrop.style.backgroundImage = `url("${src}")`;
    el.backdrop.classList.add('on');
  } else {
    el.cover.removeAttribute('src');
    el.coverWrap.classList.remove('has-cover');
    el.backdrop.classList.remove('on');
  }
}

async function showCard({ play = false, animate = true } = {}) {
  // The card stays on its track while it exists in this tab, even if the
  // search filter hides it from the list.
  if (!S.cur || !S.lists[S.tab].some((e) => e.rel === S.cur)) {
    const items = view();
    S.cur = items.length ? items[0].rel : null;
  }
  markCurrentRow();

  if (!S.cur) {
    el.card.classList.add('hidden');
    el.empty.classList.remove('hidden');
    el.emptyText.textContent = !S.cfg.inbox
      ? 'Выбери папки в настройках ⚙'
      : S.filter ? 'Ничего не найдено' : S.tab === 'inbox' ? 'Всё рассортировано 🎉' : `В папке «${LABEL[S.tab]}» пусто`;
    showCover(null);
    return;
  }

  el.empty.classList.add('hidden');
  el.card.classList.remove('hidden');
  if (animate) {
    el.card.classList.remove('enter');
    void el.card.offsetWidth;
    el.card.classList.add('enter');
  }

  const kind = S.tab;
  const rel = S.cur;
  const g = guess(rel);
  el.title.textContent = g.title;
  el.artist.textContent = g.artist;
  el.album.textContent = g.album;
  el.fmt.textContent = g.ext;
  el.fmt.className = 'badge';
  el.where.textContent = el.where.title = g.folder || LABEL[kind];
  renderSplitButton();
  showCover(null);

  if (play) playCurrent();

  const token = ++S.infoToken;
  try {
    const info = await invoke('track_info', { kind, rel });
    cacheInfo(key(kind, rel), info);
    if (S.nowKey === key(kind, rel)) renderNowPlaying(S.nowKey);
    if (token !== S.infoToken) return;
    if (info.title) el.title.textContent = info.title;
    if (info.artist) el.artist.textContent = info.artist;
    if (info.album) el.album.textContent = info.album + (info.year ? ` · ${info.year}` : '');
    let fmt = info.codec;
    if (info.bits && info.sample_rate) fmt += ` · ${info.bits}/${+(info.sample_rate / 1000).toFixed(1)}`;
    else if (info.sample_rate) fmt += ` · ${+(info.sample_rate / 1000).toFixed(1)} kHz`;
    if (!info.playable) {
      fmt += needsFfmpeg(rel) ? ' · нужен ffmpeg' : ' · только сортировка';
      el.fmt.className = 'badge warn';
    }
    el.fmt.textContent = fmt;
    showCover(info.cover);
  } catch (_) { /* tags are optional */ }
}

// ---------- splitting album images ----------

const splitBtn = $('split-btn');

function currentEntry() {
  return S.lists[S.tab].find((e) => e.rel === S.cur);
}

function plural(n, one, few, many) {
  const m10 = n % 10, m100 = n % 100;
  if (m10 === 1 && m100 !== 11) return one;
  if (m10 >= 2 && m10 <= 4 && (m100 < 12 || m100 > 14)) return few;
  return many;
}

function renderSplitButton() {
  const e = currentEntry();
  const show = !!(e && e.cue_tracks && S.tab !== 'trash');
  splitBtn.classList.toggle('hidden', !show);
  if (!show || S.splitting) return;
  const n = e.cue_tracks;
  splitBtn.disabled = !e.cue_ok;
  splitBtn.textContent = e.cue_ok
    ? `✂ Разрезать на ${n} ${plural(n, 'трек', 'трека', 'треков')}`
    : `✂ ${n} ${plural(n, 'трек', 'трека', 'треков')} · ${needsFfmpeg(e.rel) ? 'нужен ffmpeg' : guess(e.rel).ext + ' не режется'}`;
}

window.__TAURI__.event.listen('split-progress', ({ payload: p }) => {
  const album = p.albums > 1 ? ` (альбом ${p.album}/${p.albums})` : '';
  const text = `✂ ${p.name}: ${p.done}/${p.total}${album}`;
  if (S.splitting === 'one') splitBtn.textContent = `Режу… ${p.done}/${p.total}`;
  if (S.splitting === 'all') $('split-all-btn').textContent = `Режу ${p.album}/${p.albums}…`;
  toast(text, { ms: 60000 });
});

/// After splitting, show the first new track from the image's folder.
function selectFirstIn(folderPrefix) {
  const first = S.lists[S.tab].find((e) => e.rel.startsWith(folderPrefix));
  if (first) S.cur = first.rel;
}

async function splitCurrent() {
  const e = currentEntry();
  if (!e || !e.cue_tracks || !e.cue_ok || S.tab === 'trash' || S.splitting) return;
  S.splitting = 'one';
  splitBtn.disabled = true;
  splitBtn.textContent = 'Режу…';
  const wasPlaying = S.status.key === key(S.tab, e.rel) && S.status.playing;
  const folder = e.rel.includes('/') ? e.rel.slice(0, e.rel.lastIndexOf('/') + 1) : '';
  try {
    const n = await invoke('split_image', { kind: S.tab, rel: e.rel });
    S.splitting = null;
    S.history = S.history.filter((h) => h.rel !== e.rel);
    await rescan();
    if (folder) selectFirstIn(folder);
    showCard({ play: wasPlaying });
    toast(`✂ Разрезано на ${n} ${plural(n, 'трек', 'трека', 'треков')}, оригинал в «Мусоре»`, { ms: 5000 });
  } catch (err) {
    S.splitting = null;
    renderSplitButton();
    toast(errText(err), { error: true, ms: 8000 });
  }
}

function splittableCounts() {
  let ok = 0, other = 0;
  for (const k of ['inbox', 'fav']) for (const e of S.lists[k]) if (e.cue_tracks) e.cue_ok ? ok++ : other++;
  return { ok, other };
}

function needsFfmpeg(rel) {
  return /\.(ape|wv)$/i.test(rel);
}

/// ffmpeg status line in settings (APE/WavPack need it).
async function renderFfmpeg() {
  const [path, hint] = await invoke('ffmpeg_status');
  const box = $('ffmpeg-hint');
  box.classList.toggle('missing', !path);
  box.textContent = path ? 'ffmpeg найден: APE и WavPack играют и режутся.' : hint;
}

function renderSplitAll() {
  const { ok, other } = splittableCounts();
  const btn = $('split-all-btn');
  btn.disabled = !ok || !!S.splitting;
  if (!S.splitting) btn.textContent = ok ? `✂ Разрезать все (${ok})` : '✂ Разрезать все';
  $('split-all-hint').textContent =
    (ok ? `Найдено ${ok} с .cue во Входящих и Избранном. ` : 'Образов с .cue не найдено. ') +
    (other ? `Ещё ${other} не режутся (APE/WavPack без ffmpeg). ` : '') +
    'Треки появятся рядом, оригиналы уйдут в «Мусор».';
}

$('split-all-btn').addEventListener('click', async () => {
  if (S.splitting) return;
  S.splitting = 'all';
  renderSplitAll();
  try {
    const r = await invoke('split_all');
    S.splitting = null;
    S.history = [];
    await rescan();
    renderSplitAll();
    let msg = `✂ Разрезано альбомов: ${r.albums}, треков: ${r.tracks}`;
    if (r.errors.length) msg += `. Ошибки: ${r.errors.join('; ')}`;
    toast(msg, { error: r.errors.length > 0, ms: r.errors.length ? 15000 : 6000 });
  } catch (err) {
    S.splitting = null;
    renderSplitAll();
    toast(errText(err), { error: true, ms: 8000 });
  }
});

splitBtn.addEventListener('click', splitCurrent);

// ---------- playback ----------

async function playCurrent(start = 0) {
  if (!S.cur) return;
  const k = key(S.tab, S.cur);
  // Already loaded in the player: don't restart it (unless it has finished).
  if (S.status.key === k && !S.status.ended && start === 0) return k;
  S.endedKey = null;
  try {
    await invoke('play', { kind: S.tab, rel: S.cur, start });
  } catch (e) {
    toast(errText(e), { error: true, ms: 5000 });
  }
  return k;
}

function isPlayingCurrent() {
  return S.status.key === key(S.tab, S.cur);
}

/// Space / bottom ▶: pause or resume whatever is loaded; nothing loaded -> play the card.
async function togglePlay() {
  if (S.status.key) return invoke('toggle');
  return playCurrent();
}

/// The card's own ▶: play the shown track, or pause/resume it if it's the loaded one.
function cardIsLoaded() {
  return !!S.cur && S.status.key === key(S.tab, S.cur) && !S.status.ended;
}

$('card-play').addEventListener('click', () => (cardIsLoaded() ? invoke('toggle') : playCurrent()));

function renderCardPlay() {
  const on = cardIsLoaded() && S.status.playing;
  const btn = $('card-play');
  setPlayIcon(btn, on);
  btn.classList.toggle('on', on);
}

async function seekBy(delta) {
  if (!S.status.key) return;
  await invoke('seek', { secs: Math.max(0, (S.status.position || 0) + delta) });
}

/// Moving on from the card `k` (skip, sort) starts the next one only when `k`
/// is the loaded track: a listening session continues, browsing never starts
/// or interrupts playback.
function continuesPlayback(k) {
  return S.status.key === k && (S.cfg.autoplay || !!S.status.playing);
}

/// Show a card; play it only when asked (double-click, Enter, skip from the playing card).
function select(rel, { play = false } = {}) {
  if (rel === S.cur) {
    if (play) playCurrent();
    return;
  }
  S.cur = rel;
  showCard({ play });
}

// ---------- order: shuffle and repeat ----------

// Per tab, in shuffle: the tracks already played this round, and the way back.
const shuffled = { played: {}, back: {} };
const playedIn = (kind) => (shuffled.played[kind] ||= new Set());
const backIn = (kind) => (shuffled.back[kind] ||= []);
function resetShuffle() {
  shuffled.played = {};
  shuffled.back = {};
}

function randomOther(items, rel) {
  const pool = items.filter((e) => e.rel !== rel);
  return pool.length ? pool[Math.floor(Math.random() * pool.length)].rel : null;
}

/// The track after `rel` (dir 1) or before it (dir -1) in `items`, with shuffle
/// and repeat-the-list applied. Shuffle plays every track once per round and
/// "back" retraces what was actually played. null: nothing there.
function neighbour(kind, rel, dir, items) {
  if (!items.length) return null;
  if (S.cfg.shuffle) {
    if (dir < 0) {
      const back = backIn(kind);
      while (back.length) {
        const r = back.pop();
        if (r !== rel && items.some((e) => e.rel === r)) return r;
      }
      return null;
    }
    const played = playedIn(kind);
    played.add(rel);
    let pool = items.filter((e) => !played.has(e.rel));
    if (!pool.length) {
      if (S.cfg.repeat !== 'all') return null;
      played.clear();
      played.add(rel);
      pool = items.filter((e) => e.rel !== rel);
      if (!pool.length) return null;
    }
    const next = pool[Math.floor(Math.random() * pool.length)].rel;
    backIn(kind).push(rel);
    played.add(next);
    return next;
  }
  const i = items.findIndex((e) => e.rel === rel);
  let j = i < 0 ? (dir > 0 ? 0 : items.length - 1) : i + dir;
  if (j < 0 || j >= items.length) {
    if (S.cfg.repeat !== 'all') return null;
    j = (j + items.length) % items.length;
  }
  return items[j].rel === rel ? null : items[j].rel;
}

function shake() {
  el.card.classList.remove('shake');
  void el.card.offsetWidth;
  el.card.classList.add('shake');
}

/// ↓/↑ and the card's ⏮ ⏭. The keys browse (playback carries on only from the
/// playing card); the buttons always play.
function step(dir, { play } = {}) {
  const items = view();
  if (!items.length) return;
  const next = neighbour(S.tab, S.cur, dir, items);
  if (!next) return shake();
  select(next, { play: play ?? continuesPlayback(key(S.tab, S.cur)) });
}

/// Media keys and the OS panel: next/previous from the playing track.
async function skip(dir) {
  await focusPlaying();
  step(dir, { play: true });
}

function splitKey(k) {
  const i = k.indexOf(':');
  return [k.slice(0, i), k.slice(i + 1)];
}

/// When a track ends, the next one in its own folder list plays (or the same
/// one again, on repeat-one). The card follows only if it was showing the
/// finished track.
function advanceAfterEnd(endedKey) {
  const [kind, rel] = splitKey(endedKey);
  const showing = kind === S.tab && S.cur === rel;
  const next = S.cfg.repeat === 'one' ? rel : neighbour(kind, rel, 1, S.lists[kind] || []);
  if (!next) return;
  if (showing) {
    select(next, { play: true });
  } else {
    S.endedKey = null;
    invoke('play', { kind, rel: next, start: 0 }).catch((e) => toast(errText(e), { error: true }));
  }
}

const REPEAT_NAMES = { off: 'выкл', all: 'весь список', one: 'один трек' };

function renderOrder() {
  const sh = $('ctl-shuffle'), rp = $('ctl-repeat');
  sh.classList.toggle('on', !!S.cfg.shuffle);
  sh.title = `Перемешать: ${S.cfg.shuffle ? 'вкл' : 'выкл'} (H)`;
  rp.classList.toggle('on', S.cfg.repeat !== 'off');
  rp.classList.toggle('one', S.cfg.repeat === 'one');
  rp.title = `По кругу: ${REPEAT_NAMES[S.cfg.repeat] || 'выкл'} (L)`;
}

async function saveOrder(patch, note) {
  const cfg = { ...S.cfg, ...patch };
  S.cfg = cfg;
  renderOrder();
  toast(note, { ms: 1600 });
  try {
    reportHotkeyErrors(await invoke('save_config', { cfg }));
  } catch (e) {
    toast(errText(e), { error: true });
  }
}

function toggleShuffle() {
  resetShuffle();
  saveOrder({ shuffle: !S.cfg.shuffle }, `Перемешать: ${S.cfg.shuffle ? 'выкл' : 'вкл'}`);
}

function cycleRepeat() {
  const next = { off: 'all', all: 'one', one: 'off' }[S.cfg.repeat] || 'all';
  saveOrder({ repeat: next }, `По кругу: ${REPEAT_NAMES[next]}`);
}

// ---------- focus mode ----------

function toggleFocus() {
  document.body.classList.toggle('focus');
}

// ---------- "now playing" in the player bar ----------

const infoCache = new Map(); // key -> { title, artist, cover }, small LRU

function cacheInfo(k, info) {
  infoCache.delete(k);
  infoCache.set(k, { title: info.title, artist: info.artist, album: info.album, cover: info.cover, duration: info.duration });
  if (infoCache.size > 40) infoCache.delete(infoCache.keys().next().value);
}

async function renderNowPlaying(k) {
  const box = $('now');
  box.classList.toggle('hidden', !k);
  markPlayingRow();
  if (!k) return;
  const [kind, rel] = splitKey(k);
  let info = infoCache.get(k);
  if (!info) {
    info = { title: guess(rel).title, artist: guess(rel).artist, cover: null };
    try {
      const full = await invoke('track_info', { kind, rel });
      cacheInfo(k, full);
      info = infoCache.get(k);
    } catch (_) { /* keep the guess */ }
    if (S.nowKey !== k) return; // changed while loading
  }
  $('now-title').textContent = info.title || guess(rel).title;
  $('now-sub').textContent = [info.artist || guess(rel).artist, LABEL[kind]].filter(Boolean).join(' · ');
  const img = $('now-cover');
  if (info.cover) img.src = info.cover; else img.removeAttribute('src');
  img.classList.toggle('hidden', !info.cover);
}

function markPlayingRow() {
  el.list.querySelectorAll('.row.playing').forEach((r) => r.classList.remove('playing'));
  if (!S.nowKey) return;
  const [kind, rel] = splitKey(S.nowKey);
  if (kind !== S.tab) return;
  const row = el.list.querySelector(`.row[data-rel="${CSS.escape(rel)}"]`);
  if (row) row.classList.add('playing');
}

async function pollStatus() {
  try {
    const st = await invoke('status');
    S.status = st;
    const dur = st.duration || 0;
    el.dur.textContent = fmtTime(dur);
    if (!S.seeking) {
      el.pos.textContent = fmtTime(st.position);
      el.seek.value = dur > 0 ? Math.round((st.position / dur) * 1000) : 0;
      setFill(el.seek);
    }
    renderOutBadge();
    renderCardPlay();

    if (st.notice && st.key && S.noticeKey !== st.key) {
      S.noticeKey = st.key;
      toast(st.notice, { error: true, ms: 6000 });
    }
    if (st.error && S.noticeKey !== 'err:' + st.key) {
      S.noticeKey = 'err:' + st.key;
      toast(st.error, { error: true, ms: 6000 });
    }
    if ((st.key || null) !== (S.nowKey || null)) {
      S.nowKey = st.key || null;
      renderNowPlaying(S.nowKey);
    }
    // Track finished: on to the next one (no sorting).
    if (st.ended && st.key && st.key !== S.endedKey) {
      S.endedKey = st.key;
      advanceAfterEnd(st.key);
    }
    reportMedia(st);
  } catch (_) { /* ignore */ }
}

function renderOutBadge() {
  const st = S.status;
  if (st.key && st.output) {
    el.out.textContent = st.bit_perfect ? `● Bit-perfect · ${st.source}` : st.output;
    el.out.title = `${st.output}\nИсточник: ${st.source}` +
      (S.cfg.exclusive && !st.bit_perfect && S.cfg.volume < 1 ? '\nДля bit-perfect громкость должна быть 100%' : '') +
      '\n\nНажми, чтобы переключить режим (E)';
  } else {
    el.out.textContent = S.cfg.exclusive ? 'Bit-perfect: вкл' : 'Общий режим';
  }
  el.out.classList.toggle('bp', !!st.bit_perfect || (!st.key && S.cfg.exclusive));
}

async function toggleExclusive() {
  S.cfg.exclusive = !S.cfg.exclusive;
  await invoke('set_exclusive', { on: S.cfg.exclusive });
  toast(S.cfg.exclusive ? 'Bit-perfect режим включён' : 'Общий режим вывода');
  renderOutBadge();
}

// ---------- sorting ----------

function insertSorted(list, entry) {
  let lo = 0, hi = list.length;
  while (lo < hi) {
    const mid = (lo + hi) >> 1;
    if (cmpRel(list[mid].rel, entry.rel) < 0) lo = mid + 1; else hi = mid;
  }
  list.splice(lo, 0, entry);
}

function flyOut(dest) {
  const w = el.card.offsetWidth;
  const tr = {
    fav: `translate(${w * 1.6}px, 40px) rotate(18deg)`,
    trash: `translate(${-w * 1.6}px, 40px) rotate(-18deg)`,
    inbox: `translate(0, ${-w * 1.4}px)`,
  }[dest];
  el.stamps[dest].style.opacity = 1;
  el.card.classList.add('anim');
  el.card.style.transform = tr;
  el.card.style.opacity = '0';
  return new Promise((r) => setTimeout(r, 230));
}

function resetCard() {
  el.card.classList.remove('anim', 'dragging');
  el.card.style.transform = '';
  el.card.style.opacity = '';
  for (const s of Object.values(el.stamps)) s.style.opacity = 0;
}

async function sortTo(dest) {
  if (!S.cur || S.busy || S.splitting === 'one') return;
  if (dest === S.tab) {
    resetCard();
    el.card.classList.remove('shake');
    void el.card.offsetWidth;
    el.card.classList.add('shake');
    return;
  }
  S.busy = true;
  const from = S.tab;
  const rel = S.cur;
  const g = guess(rel);
  const title = el.title.textContent || g.title;

  // Pick the card that comes next before the list changes.
  const items = view();
  const i = items.findIndex((e) => e.rel === rel);
  let next;
  if (S.cfg.shuffle) {
    next = randomOther(items.filter((e) => !playedIn(from).has(e.rel)), rel) ?? randomOther(items, rel);
    if (next) playedIn(from).add(next);
  } else {
    const wrap = S.cfg.repeat === 'all' && items[0] && items[0].rel !== rel ? items[0] : null;
    next = (items[i + 1] || wrap || items[i - 1] || null)?.rel ?? null;
  }
  const wasPlaying = S.status.key === key(from, rel);
  const playNext = continuesPlayback(key(from, rel));

  try {
    const [newRel] = await Promise.all([invoke('move_track', { from, rel, to: dest }), flyOut(dest)]);
    if (S.status.key === key(from, rel)) S.status = {}; // the backend stopped it
    const idx = S.lists[from].findIndex((e) => e.rel === rel);
    const [entry] = S.lists[from].splice(idx, 1);
    insertSorted(S.lists[dest], { ...entry, rel: newRel });
    S.history.push({ from, to: dest, rel: newRel, wasPlaying });
    S.cur = next;
    resetCard();
    renderCounts();
    renderList();
    showCard({ play: playNext });
    toast(`${dest === 'fav' ? '♥' : dest === 'trash' ? '🗑' : '↩'} ${title} → ${LABEL[dest]}`, { undo: true });
  } catch (e) {
    resetCard();
    toast(errText(e), { error: true, ms: 5000 });
  } finally {
    S.busy = false;
  }
}

async function undo() {
  const h = S.history.pop();
  if (!h || S.busy) return;
  S.busy = true;
  try {
    const back = await invoke('move_track', { from: h.to, rel: h.rel, to: h.from });
    if (S.status.key === key(h.to, h.rel)) S.status = {};
    const idx = S.lists[h.to].findIndex((e) => e.rel === h.rel);
    const [entry] = idx >= 0 ? S.lists[h.to].splice(idx, 1) : [{ size: 0 }];
    insertSorted(S.lists[h.from], { ...entry, rel: back });
    S.tab = h.from;
    S.filter = '';
    el.search.value = '';
    S.cur = back;
    renderTabs();
    renderCounts();
    renderList();
    // Resume it only if it was the one playing when it got moved.
    showCard({ play: !!h.wasPlaying });
    toast(`Отменено: возвращено в «${LABEL[h.from]}»`);
  } catch (e) {
    toast(`Не удалось отменить: ${errText(e)}`, { error: true });
  } finally {
    S.busy = false;
  }
}

// ---------- swipe with mouse / touch ----------

(function setupDrag() {
  let start = null;
  el.card.addEventListener('pointerdown', (e) => {
    if (S.busy || e.button !== 0 || e.target.closest('button')) return;
    start = { x: e.clientX, y: e.clientY };
    try { el.card.setPointerCapture(e.pointerId); } catch (_) { /* synthetic events */ }
    el.card.classList.add('dragging');
    el.card.classList.remove('anim', 'enter', 'shake');
  });
  el.card.addEventListener('pointermove', (e) => {
    if (!start) return;
    const dx = e.clientX - start.x;
    const dy = e.clientY - start.y;
    el.card.style.transform = `translate(${dx}px, ${dy}px) rotate(${dx / 18}deg)`;
    const up = S.tab !== 'inbox' && -dy > Math.abs(dx) ? Math.min(1, -dy / SWIPE_THRESHOLD) : 0;
    el.stamps.fav.style.opacity = S.tab !== 'fav' && !up ? Math.max(0, Math.min(1, dx / SWIPE_THRESHOLD)) : 0;
    el.stamps.trash.style.opacity = S.tab !== 'trash' && !up ? Math.max(0, Math.min(1, -dx / SWIPE_THRESHOLD)) : 0;
    el.stamps.inbox.style.opacity = up;
  });
  const end = (e) => {
    if (!start) return;
    const dx = e.clientX - start.x;
    const dy = e.clientY - start.y;
    start = null;
    el.card.classList.remove('dragging');
    if (S.tab !== 'inbox' && -dy > SWIPE_THRESHOLD && -dy > Math.abs(dx)) return sortTo('inbox');
    if (dx > SWIPE_THRESHOLD && S.tab !== 'fav') return sortTo('fav');
    if (dx < -SWIPE_THRESHOLD && S.tab !== 'trash') return sortTo('trash');
    // Not far enough: spring back.
    for (const s of Object.values(el.stamps)) s.style.opacity = 0;
    el.card.classList.add('anim');
    el.card.style.transform = '';
    setTimeout(() => el.card.classList.remove('anim'), 300);
  };
  el.card.addEventListener('pointerup', end);
  el.card.addEventListener('pointercancel', end);
})();

// ---------- settings ----------

function fillSettings() {
  $('cfg-inbox').value = S.cfg.inbox;
  $('cfg-fav').value = S.cfg.fav;
  $('cfg-trash').value = S.cfg.trash;
  $('cfg-exclusive').checked = S.cfg.exclusive;
  $('cfg-autoplay').checked = S.cfg.autoplay;
  applyTheme(S.cfg.theme);
  fillHotkeys();
  renderSplitAll();
  renderFfmpeg();
  $('exclusive-hint').textContent = IS_MAC
    ? 'CoreAudio переключает частоту устройства под файл (44.1 / 96 / 192 кГц…), без ресэмплинга. Громкость должна быть 100%.'
    : 'WASAPI Exclusive: звук идёт на ЦАП как есть, без микшера Windows. Пока играет плеер, другие звуки молчат. Громкость должна быть 100%.';
}

// ---------- global hotkeys ----------

const IS_MAC = navigator.userAgent.includes('Mac');
const HK_ACTIONS = [
  ['fav', 'В избранное'],
  ['trash', 'В мусор'],
  ['next', 'Следующий'],
  ['toggle', 'Пауза'],
  ['undo', 'Отменить'],
];
const MOD_CODES = /^(Control|Alt|Shift|Meta|OS)(Left|Right)?$/;

function prettyAccel(accel) {
  if (!accel) return '—';
  const names = IS_MAC
    ? { Ctrl: '⌃', Alt: '⌥', Shift: '⇧', Super: '⌘' }
    : { Ctrl: 'Ctrl', Alt: 'Alt', Shift: 'Shift', Super: 'Win' };
  const keys = { ArrowRight: '→', ArrowLeft: '←', ArrowUp: '↑', ArrowDown: '↓' };
  return accel
    .split('+')
    .map((p) => names[p] || keys[p] || p.replace(/^(Key|Digit)/, ''))
    .join(IS_MAC ? '' : '+');
}

function fillHotkeys() {
  $('cfg-hk-enabled').checked = S.cfg.hotkeys_enabled;
  const list = $('hk-list');
  list.classList.toggle('off', !S.cfg.hotkeys_enabled);
  list.replaceChildren(
    ...HK_ACTIONS.map(([action, label]) => {
      const row = document.createElement('div');
      row.className = 'hk-row';
      row.innerHTML = '<span></span><input class="hk-input" readonly />';
      row.children[0].textContent = label;
      const input = row.children[1];
      input.dataset.action = action;
      input.dataset.accel = S.cfg.hotkeys[action] || '';
      input.value = prettyAccel(input.dataset.accel);
      input.addEventListener('focus', () => {
        input.classList.add('rec');
        input.value = 'Нажми…';
      });
      input.addEventListener('blur', () => {
        input.classList.remove('rec');
        input.value = prettyAccel(input.dataset.accel);
      });
      input.addEventListener('keydown', (e) => {
        e.preventDefault();
        e.stopPropagation(); // keep Escape etc. away from the global key handler
        if (MOD_CODES.test(e.code)) return;
        const mods = [e.ctrlKey && 'Ctrl', e.altKey && 'Alt', e.shiftKey && 'Shift', e.metaKey && 'Super'].filter(Boolean);
        if (!mods.length) {
          if (e.code === 'Escape') return input.blur();
          if (e.code === 'Backspace' || e.code === 'Delete') {
            input.dataset.accel = '';
            return input.blur();
          }
          // Without a modifier only F-keys and media keys: plain letters would break typing everywhere.
          if (!/^(F\d{1,2}|Media\w+)$/.test(e.code)) {
            input.value = 'Нужен Ctrl/Alt/Shift';
            return;
          }
        }
        input.dataset.accel = [...mods, e.code].join('+');
        input.blur();
      });
      return row;
    })
  );
}

$('cfg-hk-enabled').addEventListener('change', (e) => {
  $('hk-list').classList.toggle('off', !e.target.checked);
});

/// Make the card show the track that's playing, so a background action hits it.
async function focusPlaying() {
  const k = S.status.key;
  if (!k) return;
  const i = k.indexOf(':');
  const kind = k.slice(0, i);
  const rel = k.slice(i + 1);
  if (!S.lists[kind] || !S.lists[kind].some((e) => e.rel === rel)) return;
  const inView = kind === S.tab && view().some((e) => e.rel === rel);
  if (!inView) {
    if (kind !== S.tab) lastCur[S.tab] = S.cur;
    S.tab = kind;
    S.filter = '';
    el.search.value = '';
    renderTabs();
    renderList();
  }
  if (S.cur !== rel) {
    S.cur = rel;
    await showCard({ play: false, animate: false });
  }
}

async function onGlobalAction(action) {
  switch (action) {
    case 'fav':
    case 'trash':
      await focusPlaying();
      return sortTo(action);
    case 'next':
      await focusPlaying();
      return step(1);
    case 'toggle':
      return S.status.key ? invoke('toggle') : playCurrent();
    case 'undo':
      return undo();
  }
}

window.__TAURI__.event.listen('global-action', (e) => onGlobalAction(e.payload));

// ---------- media keys and the OS "now playing" panel ----------

window.__TAURI__.event.listen('media-key', ({ payload }) => {
  switch (payload) {
    case 'toggle': return S.status.key ? invoke('toggle') : playCurrent();
    case 'play': return S.status.key ? (S.status.playing || invoke('toggle')) : playCurrent();
    case 'pause': return S.status.playing && invoke('toggle');
    case 'next': return skip(1);
    case 'prev': return skip(-1);
  }
});
window.__TAURI__.event.listen('media-seek', ({ payload }) => {
  if (S.status.key) invoke('seek', { secs: payload });
});

/// Tell the OS what plays: on a new track (once its tags are in), on play /
/// pause, and after a seek. Plain playback the OS counts on by itself.
const media = { key: undefined, state: '', pos: 0, at: 0 };
function reportMedia(st) {
  const state = st.key && !st.ended ? (st.playing ? 'playing' : 'paused') : 'stopped';
  const info = st.key ? infoCache.get(st.key) : null;
  if (st.key && !info) return; // tags still loading
  const now = performance.now();
  const pos = st.position || 0;
  const expected = media.pos + (media.state === 'playing' ? (now - media.at) / 1000 : 0);
  const newTrack = (st.key || null) !== media.key;
  if (!newTrack && state === media.state && Math.abs(pos - expected) < 2) return;
  let track = null;
  if (newTrack && st.key) {
    const g = guess(splitKey(st.key)[1]);
    track = {
      title: info.title || g.title,
      artist: info.artist || g.artist || null,
      album: info.album || null,
      cover: info.cover || null,
      duration: st.duration || info.duration || null,
    };
  }
  Object.assign(media, { key: st.key || null, state, pos, at: now });
  invoke('media_update', { state, position: st.key ? pos : null, track }).catch(() => {});
}

function reportHotkeyErrors(errors) {
  if (errors && errors.length) toast(`Хоткеи: ${errors.join('; ')}`, { error: true, ms: 7000 });
}

function openSettings() {
  fillSettings();
  el.settings.classList.remove('hidden');
}

function closeSettings() {
  el.settings.classList.add('hidden');
  applyTheme(S.cfg.theme); // drop an unsaved theme preview
}

// A click on the dimmed area around the box closes settings, like Esc. Both ends of
// the click must land outside, so dragging a slider out of the box does not count.
let downOnOverlay = false;
el.settings.addEventListener('mousedown', (e) => { downOnOverlay = e.target === el.settings; });
el.settings.addEventListener('click', (e) => {
  if (downOnOverlay && e.target === el.settings) closeSettings();
  downOnOverlay = false;
});

function sibling(path, name) {
  const sep = path.includes('\\') ? '\\' : '/';
  const trimmed = path.replace(/[\\/]+$/, '');
  const parent = trimmed.slice(0, trimmed.lastIndexOf(sep));
  return parent ? parent + sep + name : '';
}

document.querySelectorAll('[data-pick]').forEach((btn) => {
  btn.addEventListener('click', async (e) => {
    e.preventDefault();
    const which = btn.dataset.pick;
    const p = await invoke('pick_folder');
    if (!p) return;
    $(`cfg-${which}`).value = p;
    if (which === 'inbox') {
      if (!$('cfg-fav').value) $('cfg-fav').value = sibling(p, 'Избранное');
      if (!$('cfg-trash').value) $('cfg-trash').value = sibling(p, 'Мусор');
    }
  });
});

$('cfg-cancel').addEventListener('click', closeSettings);
$('cfg-save').addEventListener('click', async () => {
  const cfg = {
    ...S.cfg,
    inbox: $('cfg-inbox').value,
    fav: $('cfg-fav').value,
    trash: $('cfg-trash').value,
    exclusive: $('cfg-exclusive').checked,
    autoplay: $('cfg-autoplay').checked,
    theme: S.themePreview || S.cfg.theme,
    hotkeys_enabled: $('cfg-hk-enabled').checked,
    hotkeys: Object.fromEntries(
      [...document.querySelectorAll('.hk-input')].map((i) => [i.dataset.action, i.dataset.accel])
    ),
  };
  const accels = Object.values(cfg.hotkeys).filter(Boolean);
  if (new Set(accels).size !== accels.length) {
    toast('Одно сочетание назначено на два действия', { error: true });
    return;
  }
  const paths = [cfg.inbox, cfg.fav, cfg.trash].filter(Boolean);
  if (new Set(paths).size !== paths.length) {
    toast('Три папки должны быть разными', { error: true });
    return;
  }
  try {
    const hkErrors = await invoke('save_config', { cfg });
    S.cfg = cfg;
    reportHotkeyErrors(hkErrors);
    S.history = [];
    closeSettings();
    await rescan();
  } catch (e) {
    toast(errText(e), { error: true });
  }
});

// ---------- wiring ----------

async function rescan() {
  try {
    S.lists = await invoke('scan_all');
  } catch (e) {
    toast(errText(e), { error: true });
  }
  renderCounts();
  renderTabs();
  renderList();
  showCard({ play: false });
}

const lastCur = {}; // tab -> card shown when we left it

function switchTab(tab) {
  if (tab === S.tab) return;
  lastCur[S.tab] = S.cur;
  S.tab = tab;
  // Back in the tab of the playing track: show that track; else where we left off.
  const [pk, prel] = S.nowKey ? splitKey(S.nowKey) : [];
  S.cur = pk === tab ? prel : lastCur[tab] || null;
  renderTabs();
  renderList();
  showCard({ play: false });
}

document.querySelectorAll('.tab').forEach((t) => t.addEventListener('click', () => switchTab(t.dataset.tab)));
// Click shows a track, double-click plays it.
el.list.addEventListener('click', (e) => {
  const row = e.target.closest('.row');
  if (row) select(row.dataset.rel);
});
el.list.addEventListener('dblclick', (e) => {
  const row = e.target.closest('.row');
  if (row) select(row.dataset.rel, { play: true });
});
$('now').addEventListener('click', () => focusPlaying());
el.search.addEventListener('input', () => {
  S.filter = el.search.value.trim().toLowerCase();
  renderList();
  if (!S.cur) showCard({ play: false, animate: false });
});

$('ctl-next').addEventListener('click', () => step(1, { play: true }));
$('ctl-prev').addEventListener('click', () => step(-1, { play: true }));
$('ctl-shuffle').addEventListener('click', toggleShuffle);
$('ctl-repeat').addEventListener('click', cycleRepeat);
// The card's buttons must not start a drag or a swipe of the card.
for (const b of document.querySelectorAll('.controls button')) b.addEventListener('pointerdown', (e) => e.stopPropagation());
$('btn-settings').addEventListener('click', openSettings);
$('btn-rescan').addEventListener('click', rescan);
el.out.addEventListener('click', toggleExclusive);
el.toastUndo.addEventListener('click', undo);

el.seek.addEventListener('input', () => {
  S.seeking = true;
  setFill(el.seek);
  el.pos.textContent = fmtTime((el.seek.value / 1000) * (S.status.duration || 0));
});
el.seek.addEventListener('change', async () => {
  const secs = (el.seek.value / 1000) * (S.status.duration || 0);
  await invoke('seek', { secs });
  setTimeout(() => (S.seeking = false), 300);
});

el.volume.addEventListener('input', () => {
  setFill(el.volume);
  S.cfg.volume = el.volume.value / 100;
  invoke('set_volume', { volume: S.cfg.volume });
});

document.addEventListener('keydown', (e) => {
  if (!el.settings.classList.contains('hidden')) {
    if (e.key === 'Escape') closeSettings();
    return;
  }
  if (e.target === el.search) {
    if (e.key === 'Escape' || e.key === 'Enter') el.search.blur();
    return;
  }
  if (e.ctrlKey || e.metaKey) {
    if (e.code === 'KeyZ') { e.preventDefault(); undo(); }
    return;
  }
  switch (e.code) {
    case 'ArrowRight': e.preventDefault(); e.shiftKey ? seekBy(10) : sortTo('fav'); break;
    case 'ArrowLeft': e.preventDefault(); e.shiftKey ? seekBy(-10) : sortTo('trash'); break;
    case 'KeyD': sortTo('fav'); break;
    case 'KeyA': sortTo('trash'); break;
    case 'Backspace': case 'KeyU': e.preventDefault(); sortTo('inbox'); break;
    case 'ArrowDown': case 'KeyS': e.preventDefault(); step(1); break;
    case 'ArrowUp': case 'KeyW': e.preventDefault(); step(-1); break;
    case 'Space': e.preventDefault(); togglePlay(); break;
    case 'KeyZ': undo(); break;
    case 'KeyE': toggleExclusive(); break;
    case 'KeyX': splitCurrent(); break;
    case 'Enter': case 'NumpadEnter': playCurrent(); break;
    case 'KeyP': focusPlaying(); break;
    case 'KeyT': toggleTheme(); break;
    case 'KeyV': cycleViz(); break;
    case 'KeyH': toggleShuffle(); break;
    case 'KeyL': cycleRepeat(); break;
    case 'KeyF': toggleFocus(); break;
    case 'Escape': if (document.body.classList.contains('focus')) toggleFocus(); break;
    case 'KeyR': rescan(); break;
    case 'Digit1': switchTab('inbox'); break;
    case 'Digit2': switchTab('fav'); break;
    case 'Digit3': switchTab('trash'); break;
    case 'Slash': e.preventDefault(); el.search.focus(); break;
  }
});


// ---------- theme ----------

const darkMQ = matchMedia('(prefers-color-scheme: dark)');

/// pref: "system" | "dark" | "light". Also sets the native title bar.
function applyTheme(pref) {
  pref = pref === 'dark' || pref === 'light' ? pref : 'system';
  const t = pref === 'system' ? (darkMQ.matches ? 'dark' : 'light') : pref;
  document.documentElement.dataset.theme = t;
  $('btn-theme').textContent = t === 'light' ? '☾' : '☀';
  document.querySelectorAll('#theme-seg button').forEach((b) => b.classList.toggle('on', b.dataset.theme === pref));
  try { localStorage.setItem('theme', t); } catch (_) { /* ignore */ }
  window.__TAURI__.window.getCurrentWindow().setTheme(pref === 'system' ? null : pref).catch(() => {});
  S.themePreview = pref;
}

// Paint with the last theme right away, before the config arrives.
try { document.documentElement.dataset.theme = localStorage.getItem('theme') || 'dark'; } catch (_) { /* ignore */ }
darkMQ.addEventListener('change', () => applyTheme(S.themePreview || S.cfg.theme));

async function saveTheme(pref) {
  applyTheme(pref);
  const cfg = { ...S.cfg, theme: pref };
  try {
    reportHotkeyErrors(await invoke('save_config', { cfg }));
    S.cfg = cfg;
  } catch (e) {
    toast(errText(e), { error: true });
  }
}

// Quick toggle: flips what's on screen and pins it.
async function saveViz(mode, intensity = Viz.intensity) {
  Viz.apply(mode, intensity);
  const cfg = { ...S.cfg, viz: Viz.mode, viz_intensity: Viz.intensity };
  try {
    reportHotkeyErrors(await invoke('save_config', { cfg }));
    S.cfg = cfg;
  } catch (e) {
    toast(errText(e), { error: true });
  }
}

function cycleViz() {
  const m = Viz.next();
  saveViz(m);
  toast(`Светомузыка: ${Viz.NAMES[m]}`, { ms: 1800 });
}
document.querySelectorAll('#viz-seg button').forEach((b) =>
  b.addEventListener('click', () => saveViz(b.dataset.viz))
);
$('viz-intensity').addEventListener('input', (e) => Viz.apply(undefined, e.target.value / 100));
$('viz-intensity').addEventListener('change', (e) => saveViz(Viz.mode, e.target.value / 100));

function toggleTheme() {
  saveTheme(document.documentElement.dataset.theme === 'light' ? 'dark' : 'light');
}
$('btn-theme').addEventListener('click', toggleTheme);
// In settings: preview now, persist on "Save", revert on "Cancel".
document.querySelectorAll('#theme-seg button').forEach((b) =>
  b.addEventListener('click', () => applyTheme(b.dataset.theme))
);

(async function init() {
  // viz.js and update.js come after this file: without the wait, a fast
  // get_config could resume init before Viz exists and stop it halfway.
  if (document.readyState === 'loading') await new Promise((r) => addEventListener('DOMContentLoaded', r, { once: true }));
  S.cfg = await invoke('get_config');
  applyTheme(S.cfg.theme);
  Viz.apply(S.cfg.viz, S.cfg.viz_intensity);
  setPlayIcon($('card-play'), false);
  $('ctl-prev').innerHTML = ICON.prev;
  $('ctl-next').innerHTML = ICON.next;
  $('ctl-shuffle').innerHTML = ICON.shuffle;
  $('ctl-repeat').innerHTML = ICON.repeat;
  renderOrder();
  el.volume.value = Math.round(S.cfg.volume * 100);
  setFill(el.volume);
  setFill(el.seek);
  await rescan();
  reportHotkeyErrors(await invoke('apply_hotkeys'));
  if (window.resumeAfterUpdate) await window.resumeAfterUpdate();
  if (!S.cfg.inbox) openSettings();
  setInterval(pollStatus, 250);
})();
