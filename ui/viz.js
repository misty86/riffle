// Light show: a quiet background that moves with the playing track.
// The backend analyses exactly what goes to the speakers (see audio/viz.rs);
// here we smooth it, find beats and paint one of four effects in the colours
// of the playing track's cover. Runs only while music plays, fades out on pause.
const Viz = (() => {
  const MODES = ['off', 'breath', 'aurora', 'spectrum', 'snow'];
  const NAMES = { off: 'выкл', breath: 'Дыхание', aurora: 'Сияние', spectrum: 'Спектр', snow: 'Снег' };
  const FALLBACK = [[61, 220, 151], [124, 108, 255], [80, 170, 255]];

  const canvas = document.createElement('canvas');
  canvas.id = 'viz';
  document.getElementById('backdrop').after(canvas);
  const ctx = canvas.getContext('2d');

  let mode = 'off';
  let intensity = 0.6;
  let raf = 0;
  let last = 0;
  let fade = 0; // 0..1, eases toward "is playing"
  let data = null; // latest frame from the backend
  let fetching = false;
  let palette = FALLBACK;
  let paletteSrc = '';

  // Smoothed features.
  const bands = new Float32Array(32);
  const prev = new Float32Array(32);
  const env = { bass: 0, mid: 0, high: 0, level: 0 };
  // Slow versions for the glows: they breathe with the music instead of twitching.
  const soft = { bass: 0, mid: 0, high: 0, level: 0 };
  let swell = 0, swellTarget = 0;
  const spec = new Float32Array(32);
  const peaks = new Float32Array(32);
  let fluxMean = 0, fluxVar = 0, lastBeat = 0;
  let beats = 0; // for diagnostics
  const phase = [0, 2.1, 4.2];

  const dark = () => document.documentElement.dataset.theme !== 'light';
  const rgba = (c, a) => `rgba(${c[0]},${c[1]},${c[2]},${Math.max(0, Math.min(1, a)).toFixed(3)})`;

  // ---------- colours from the cover ----------
  function rgbToHsl(r, g, b) {
    r /= 255; g /= 255; b /= 255;
    const mx = Math.max(r, g, b), mn = Math.min(r, g, b), l = (mx + mn) / 2;
    if (mx === mn) return [0, 0, l];
    const d = mx - mn, s = l > 0.5 ? d / (2 - mx - mn) : d / (mx + mn);
    const h = mx === r ? (g - b) / d + (g < b ? 6 : 0) : mx === g ? (b - r) / d + 2 : (r - g) / d + 4;
    return [h / 6, s, l];
  }
  function hslToRgb(h, s, l) {
    const f = (n) => {
      const k = (n + h * 12) % 12, a = s * Math.min(l, 1 - l);
      return Math.round(255 * (l - a * Math.max(-1, Math.min(k - 3, 9 - k, 1))));
    };
    return [f(0), f(8), f(4)];
  }
  function updatePalette() {
    const img = document.getElementById('now-cover');
    const src = img && !img.classList.contains('hidden') ? img.currentSrc || img.src : '';
    if (src === paletteSrc) return;
    paletteSrc = src;
    if (!src || !img.complete || !img.naturalWidth) { palette = FALLBACK; if (src) paletteSrc = ''; return; }
    const c = document.createElement('canvas');
    c.width = c.height = 24;
    const g = c.getContext('2d', { willReadFrequently: true });
    g.drawImage(img, 0, 0, 24, 24);
    const px = g.getImageData(0, 0, 24, 24).data;
    // Hue histogram weighted by saturation: the cover's most telling colours.
    const bins = Array.from({ length: 12 }, () => ({ w: 0, s: 0, l: 0, h: 0 }));
    for (let i = 0; i < px.length; i += 4) {
      const [h, s, l] = rgbToHsl(px[i], px[i + 1], px[i + 2]);
      if (l < 0.08 || l > 0.95) continue;
      const w = s * s + 0.02, bin = bins[Math.floor(h * 12) % 12];
      bin.w += w; bin.s += s * w; bin.l += l * w; bin.h += h * w;
    }
    const top = bins.filter((b) => b.w > 0).sort((a, b) => b.w - a.w).slice(0, 3);
    if (!top.length) { palette = FALLBACK; return; }
    palette = top.map((b) => {
      const s = Math.min(0.85, Math.max(0.45, b.s / b.w));
      return hslToRgb(b.h / b.w, s, 0.58);
    });
    while (palette.length < 3) palette.push(palette[palette.length - 1]);
  }

  // ---------- canvas ----------
  let scale = 1;
  function resize() {
    // Soft glows look the same at half resolution and cost a quarter.
    scale = mode === 'spectrum' || mode === 'snow' ? Math.min(window.devicePixelRatio || 1, 2) : 0.5;
    const w = Math.round(innerWidth * scale), h = Math.round(innerHeight * scale);
    if (canvas.width !== w || canvas.height !== h) { canvas.width = w; canvas.height = h; }
  }
  addEventListener('resize', () => { if (raf) resize(); });

  function cardBox() {
    const card = document.getElementById('card');
    const r = card && !card.classList.contains('hidden') ? card.getBoundingClientRect() : null;
    const st = document.querySelector('.stage').getBoundingClientRect();
    return r && r.width
      ? { x: (r.left + r.width / 2) * scale, y: (r.top + r.height / 2) * scale, w: r.width * scale, h: r.height * scale, st }
      : { x: (st.left + st.width / 2) * scale, y: (st.top + st.height / 2) * scale, w: 360 * scale, h: 480 * scale, st };
  }

  // ---------- analysis ----------
  function fetchFrame() {
    if (fetching) return;
    fetching = true;
    invoke('viz_frame').then((f) => { data = f; }).catch(() => {}).finally(() => { fetching = false; });
  }

  function analyse(dt, now) {
    const live = data && data.fresh ? data : null;
    const k = (up, down, cur, target) => cur + (target - cur) * (1 - Math.exp(-dt * (target > cur ? up : down)));
    let flux = 0;
    for (let i = 0; i < 32; i++) {
      const v = live ? live.bands[i] : 0;
      if (i < 8) flux += Math.max(0, v - prev[i]);
      prev[i] = v;
      bands[i] = k(30, 6, bands[i], v);
    }
    const avg = (a, b) => { let s = 0; for (let i = a; i < b; i++) s += bands[i]; return s / (b - a); };
    env.bass = k(25, 5, env.bass, avg(0, 7));
    env.mid = k(18, 4, env.mid, avg(7, 20));
    env.high = k(18, 4, env.high, avg(20, 32));
    env.level = k(12, 3, env.level, live ? live.level : 0);

    // Beat = a jump of low-end energy well above its recent average.
    const a = 1 - Math.exp(-dt * 2.5);
    fluxMean += (flux - fluxMean) * a;
    fluxVar += ((flux - fluxMean) ** 2 - fluxVar) * a;
    const sd = Math.sqrt(fluxVar);
    let beat = 0;
    if (live && flux > fluxMean + 1.6 * sd && flux > 0.04 && now - lastBeat > 280) {
      beat = Math.min(1, (flux - fluxMean) / (sd * 4 + 0.02));
      lastBeat = now;
      beats++;
    }

    // The glows follow these: same music, no twitching. Beats only raise a
    // gentle swell that takes ~0.3 s to rise and about a second to settle.
    for (const key of ['bass', 'mid', 'high', 'level']) soft[key] = k(2.2, 1.1, soft[key], env[key]);
    swellTarget = Math.max(swellTarget * Math.exp(-dt * 1.4), beat);
    swell += (swellTarget - swell) * (1 - Math.exp(-dt * 4));
    for (let i = 0; i < 32; i++) {
      spec[i] = k(14, 3.5, spec[i], bands[i]);
      peaks[i] = Math.max(spec[i], peaks[i] - dt * 0.22);
    }
    return beat;
  }

  // ---------- effects ----------
  function glow(x, y, r, c, a) {
    const g = ctx.createRadialGradient(x, y, 0, x, y, r);
    g.addColorStop(0, rgba(c, a));
    g.addColorStop(0.45, rgba(c, a * 0.45));
    g.addColorStop(1, rgba(c, 0));
    ctx.fillStyle = g;
    ctx.fillRect(x - r, y - r, r * 2, r * 2);
  }

  // A halo in the card's own shape: it grows and brightens with the bass and
  // the overall level, so it reads as breathing rather than a vague cloud.
  function drawBreath(t, I, F) {
    const b = cardBox();
    const e = soft.bass * 0.65 + soft.level * 0.35;
    const k = I * F * (dark() ? 1 : 0.85);
    const layers = [
      { c: palette[0], spread: 2 + 10 * e, blur: 18 + 26 * e, a: (0.2 + 0.45 * e + 0.08 * swell) * k },
      { c: palette[1], spread: 10 + 26 * e, blur: 60 + 50 * e, a: (0.15 + 0.35 * e + 0.06 * swell) * k },
    ];
    // The card is translucent: keep the light outside it.
    ctx.save();
    ctx.beginPath();
    ctx.rect(0, 0, canvas.width, canvas.height);
    ctx.roundRect(b.x - b.w / 2, b.y - b.h / 2, b.w, b.h, 22 * scale);
    ctx.clip('evenodd');
    const OFF = 100000; // draw the shape far off-canvas and keep only its shadow
    for (const L of layers) {
      const s = L.spread * scale;
      ctx.save();
      ctx.shadowColor = rgba(L.c, L.a);
      ctx.shadowBlur = L.blur * scale;
      ctx.shadowOffsetX = OFF;
      ctx.fillStyle = '#000';
      ctx.beginPath();
      ctx.roundRect(b.x - b.w / 2 - s - OFF, b.y - b.h / 2 - s, b.w + 2 * s, b.h + 2 * s, (22 + L.spread) * scale);
      ctx.fill();
      ctx.restore();
    }
    ctx.restore();
  }

  function drawAurora(t, dt, I, F) {
    const st = document.querySelector('.stage').getBoundingClientRect();
    const X = st.left * scale, Y = st.top * scale, W = st.width * scale, H = st.height * scale;
    const energy = [soft.bass, soft.mid, soft.high];
    for (let i = 0; i < 3; i++) {
      phase[i] += dt * (0.04 + 0.2 * soft.level * I) * (1 + i * 0.3);
      const x = X + W * (0.5 + 0.34 * Math.sin(phase[i] * 0.9 + i * 2));
      const y = Y + H * (0.5 + 0.3 * Math.cos(phase[i] * 0.7 + i));
      const r = Math.min(W, H) * (0.45 + 0.22 * energy[i] * I + 0.04 * swell);
      const a = (0.16 + 0.42 * energy[i] + 0.06 * swell) * I * F * (dark() ? 1 : 0.85);
      glow(x, y, r, palette[i], a);
    }
  }

  const lerpColor = (a, b, t) => [0, 1, 2].map((j) => a[j] + (b[j] - a[j]) * t);
  function paletteAt(t) {
    return t < 0.5 ? lerpColor(palette[0], palette[1], t * 2) : lerpColor(palette[1], palette[2], t * 2 - 1);
  }

  // Thin glowing bars on both sides of the card, bass next to it and the
  // highs towards the edges, coloured from the cover. Slow-falling peak caps.
  function drawSpectrum(I, F) {
    const st = document.querySelector('.stage').getBoundingClientRect();
    const b = cardBox();
    const base = st.bottom * scale;
    const pad = 18 * scale;
    let inner = b.w / 2 + pad;
    let outer = (st.width * scale) / 2 - pad;
    if (outer - inner < 90 * scale) inner = pad; // narrow window: fan out from the centre
    const span = outer - inner;
    const n = 32, pitch = span / n, bw = Math.max(1.5 * scale, pitch * 0.45);
    const maxH = st.height * scale * 0.42 * (0.5 + 0.5 * I);
    const A = (dark() ? 0.55 : 0.4) * F * (0.45 + 0.55 * I);
    for (let i = 0; i < n; i++) {
      const v = Math.pow(spec[i], 1.5);
      const h = Math.max(2 * scale, v * maxH);
      const c = paletteAt(i / (n - 1));
      const edge = 1 - Math.pow(i / n, 3) * 0.7; // fade towards the window edges
      const g = ctx.createLinearGradient(0, base - h, 0, base);
      g.addColorStop(0, rgba(c, 0));
      g.addColorStop(0.6, rgba(c, A * 0.5 * edge));
      g.addColorStop(1, rgba(c, A * edge));
      ctx.fillStyle = g;
      const ph = base - Math.pow(peaks[i], 1.5) * maxH - 4 * scale;
      for (const side of [-1, 1]) {
        const x = b.x + side * (inner + pitch * (i + 0.5)) - bw / 2;
        ctx.fillRect(x, base - h, bw, h);
        ctx.fillStyle = rgba(c, A * 0.8 * edge);
        ctx.fillRect(x, ph, bw, 1.5 * scale);
        ctx.fillStyle = g;
      }
    }
  }

  // ---------- snow ----------
  // Slow snowfall in three depths. The music sets the mood rather than the
  // rhythm: louder passages make it fall a little faster, beats raise a soft
  // gust of wind, and bells and other highs make the big flakes glint.
  const flakes = [];
  let wind = 0, sprites = null, spritesKey = '';

  function snowSprites() {
    const key = dark() ? 'dark' : 'light';
    if (key === spritesKey) return sprites;
    spritesKey = key;
    const col = dark() ? '255,255,255' : '105,130,175';
    const dot = document.createElement('canvas');
    dot.width = dot.height = 32;
    let g = dot.getContext('2d');
    const rg = g.createRadialGradient(16, 16, 0, 16, 16, 16);
    rg.addColorStop(0, `rgba(${col},1)`);
    rg.addColorStop(0.35, `rgba(${col},0.7)`);
    rg.addColorStop(1, `rgba(${col},0)`);
    g.fillStyle = rg;
    g.fillRect(0, 0, 32, 32);
    // A six-armed crystal with two pairs of side branches on every arm.
    const star = document.createElement('canvas');
    star.width = star.height = 64;
    g = star.getContext('2d');
    g.translate(32, 32);
    g.strokeStyle = `rgba(${col},1)`;
    g.lineWidth = 2.4;
    g.lineCap = 'round';
    g.shadowColor = `rgba(${col},0.8)`;
    g.shadowBlur = 4;
    for (let i = 0; i < 6; i++) {
      g.save();
      g.rotate((i * Math.PI) / 3);
      g.beginPath();
      g.moveTo(0, 0);
      g.lineTo(0, -26);
      for (const [d, l] of [[11, 8], [18, 6]]) {
        g.moveTo(0, -d); g.lineTo(-l * 0.8, -d - l * 0.6);
        g.moveTo(0, -d); g.lineTo(l * 0.8, -d - l * 0.6);
      }
      g.stroke();
      g.restore();
    }
    sprites = { dot, star };
    return sprites;
  }

  function newFlake(w, h, anywhere) {
    // Depth: most flakes are far, tiny and slow; some of the near ones are crystals.
    const z = Math.pow(Math.random(), 2);
    const crystal = z > 0.45 && Math.random() < 0.5;
    return {
      z, crystal,
      x: Math.random() * w,
      y: anywhere ? Math.random() * h : -20 - Math.random() * 40,
      size: crystal ? 12 + 16 * z : 2.8 + 8 * z,
      speed: 9 + 45 * z, // px/s: slow, and slower further away (parallax)
      sway: 4 + 26 * z, freq: 0.15 + Math.random() * 0.35, ph: Math.random() * 6.28,
      rot: Math.random() * 6.28, spin: (Math.random() - 0.5) * 0.6,
      tw: Math.random() * 6.28,
    };
  }

  function drawSnow(t, dt, I, F) {
    const st = document.querySelector('.stage').getBoundingClientRect();
    const w = st.width, h = st.height;
    const want = Math.round(((w * h) / 2000) * (0.4 + 0.6 * I));
    while (flakes.length < want) flakes.push(newFlake(w, h, true));
    if (flakes.length > want) flakes.length = want;

    const flow = 0.7 + 0.6 * soft.level;
    const drift = Math.sin(t * 0.05); // the wind turns around about once a minute
    const target = 10 * drift + 24 * swell * I * (drift < 0 ? -1 : 1);
    wind += (target - wind) * (1 - Math.exp(-dt * 0.8));

    // Keep the flakes off the translucent card.
    const b = cardBox();
    ctx.beginPath();
    ctx.rect(0, 0, canvas.width, canvas.height);
    ctx.roundRect(b.x - b.w / 2, b.y - b.h / 2, b.w, b.h, 22 * scale);
    ctx.clip('evenodd');

    const sp = snowSprites();
    const X0 = st.left * scale, Y0 = st.top * scale;
    const A = (dark() ? 0.85 : 0.75) * F * (0.6 + 0.4 * I);
    for (const f of flakes) {
      f.y += f.speed * flow * dt;
      f.x += wind * (0.4 + 0.8 * f.z) * dt;
      f.rot += f.spin * dt;
      if (f.y > h + 30) Object.assign(f, newFlake(w, h, false));
      if (f.x < -40) f.x += w + 80;
      else if (f.x > w + 40) f.x -= w + 80;
      const x = f.x + Math.sin(t * f.freq * 6.28 + f.ph) * f.sway;
      const glint = f.z > 0.5 ? env.high * (0.5 + 0.5 * Math.sin(t * 2.2 + f.tw)) : 0;
      ctx.globalAlpha = Math.min(1, A * (0.5 + 0.5 * f.z + 0.6 * glint));
      const s = f.size * scale, px = X0 + x * scale, py = Y0 + f.y * scale;
      if (f.crystal) {
        ctx.save();
        ctx.translate(px, py);
        ctx.rotate(f.rot);
        ctx.drawImage(sp.star, -s / 2, -s / 2, s, s);
        ctx.restore();
      } else {
        ctx.drawImage(sp.dot, px - s / 2, py - s / 2, s, s);
      }
    }
    ctx.globalAlpha = 1;
  }

  // ---------- loop ----------
  function frame(now) {
    raf = requestAnimationFrame(frame);
    const dt = Math.min(0.1, (now - (last || now)) / 1000);
    last = now;
    const playing = !!(S.status && S.status.playing);
    if (playing) fetchFrame();
    const target = playing && data && data.fresh ? 1 : 0;
    fade += (target - fade) * (1 - Math.exp(-dt * (target ? 2.5 : 3.5)));
    const beat = analyse(dt, now);

    ctx.clearRect(0, 0, canvas.width, canvas.height);
    if (fade < 0.004 && !target) { stop(); return; }
    updatePalette();
    // Only the stage: the list and the bars stay calm and readable.
    const st = document.querySelector('.stage').getBoundingClientRect();
    ctx.save();
    ctx.beginPath();
    ctx.rect(st.left * scale, st.top * scale, st.width * scale, st.height * scale);
    ctx.clip();
    ctx.globalCompositeOperation = dark() ? 'lighter' : 'source-over';
    const t = now / 1000;
    if (mode === 'breath') drawBreath(t, intensity, fade);
    else if (mode === 'aurora') drawAurora(t, dt, intensity, fade);
    else if (mode === 'spectrum') drawSpectrum(intensity, fade);
    else if (mode === 'snow') drawSnow(t, dt, intensity, fade);
    ctx.restore();
    ctx.globalCompositeOperation = 'source-over';
  }

  function start() {
    if (raf || mode === 'off') return;
    resize();
    last = 0;
    raf = requestAnimationFrame(frame);
  }
  function stop() {
    if (raf) cancelAnimationFrame(raf);
    raf = 0;
    ctx.clearRect(0, 0, canvas.width, canvas.height);
  }

  // The status poll (4 times a second) wakes the loop when playback starts.
  setInterval(() => { if (!raf && mode !== 'off' && S.status && S.status.playing) start(); }, 250);

  function apply(m, i) {
    if (MODES.includes(m)) mode = m;
    if (typeof i === 'number') intensity = Math.max(0.1, Math.min(1, i));
    invoke('viz_enable', { on: mode !== 'off' }).catch(() => {});
    if (mode === 'off') { stop(); fade = 0; } else { if (raf) resize(); start(); }
    document.querySelectorAll('#viz-seg button').forEach((b) => b.classList.toggle('on', b.dataset.viz === mode));
    const s = document.getElementById('viz-intensity');
    if (s) { s.value = Math.round(intensity * 100); s.disabled = mode === 'off'; if (typeof setFill === 'function') setFill(s); }
  }

  return {
    MODES, NAMES,
    apply,
    get mode() { return mode; },
    get intensity() { return intensity; },
    get stats() { return { beats, fade, running: !!raf, env: { ...env }, palette }; },
    next() { return MODES[(MODES.indexOf(mode) + 1) % MODES.length]; },
  };
})();
