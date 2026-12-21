// Plays a shared playlist on its /p/ page and in the /embed/p/ player, with
// the app's behaviour: rows play from there, Play all / shuffle, repeat
// (off / all / one), thin bars with a value label, tooltips, the song menu,
// toasts. Song n streams from base + "/listen/" + n (a redirect to a free,
// legal source); songs that fail are skipped.
function glyphPlayer(base, count) {
  const $ = (id) => document.getElementById(id);
  const body = document.body, ds = body.dataset;
  const fmt = (s) => (isFinite(s) ? Math.floor(s / 60) + ":" + String(Math.floor(s % 60)).padStart(2, "0") : "-:--");

  // Toast (toasts.rs): check icon + title, fades in from above.
  function toast(text) {
    const t = $("toast");
    t.querySelector("span").textContent = text;
    t.classList.add("show");
    clearTimeout(t._h);
    t._h = setTimeout(() => t.classList.remove("show"), 2200);
  }
  const copy = (text, msg) => navigator.clipboard.writeText(text).then(() => toast(msg));

  // Tooltips (widgets.rs Tip) for everything with data-tip.
  const tip = $("tip");
  let tipTimer;
  document.addEventListener("pointerover", (e) => {
    const el = e.target.closest("[data-tip]");
    clearTimeout(tipTimer);
    tip.classList.remove("show");
    if (!el || e.pointerType === "touch") return;
    tipTimer = setTimeout(() => {
      tip.textContent = el.dataset.tip;
      const r = el.getBoundingClientRect(), w = tip.offsetWidth, h = tip.offsetHeight;
      let y = r.bottom + 6;
      if (y + h > innerHeight - 4) y = r.top - h - 6;
      tip.style.left = Math.max(4, Math.min(innerWidth - w - 4, r.left + r.width / 2 - w / 2)) + "px";
      tip.style.top = y + "px";
      tip.classList.add("show");
    }, 450);
  });
  document.addEventListener("pointerdown", () => { clearTimeout(tipTimer); tip.classList.remove("show"); });

  const cp = $("cp");
  if (cp) cp.onclick = () => copy(cp.dataset.link, ds.copied);
  if (!count || !$("pp")) return;

  const a = new Audio();
  a.preload = "none";
  const rows = [...document.querySelectorAll(".row[data-n]")];
  const natural = () => rows.map((_, i) => i);
  let order = natural(), at = -1, fails = 0, vol = 1, repeat = 0, shuffled = false;
  const cur = () => (at < 0 ? -1 : order[at]);
  const pop = (el) => { el.classList.remove("pop"); void el.offsetWidth; el.classList.add("pop"); };
  const press = (el) => { el.classList.remove("press"); void el.offsetWidth; el.classList.add("press"); };

  function show(n) {
    const r = rows[n];
    rows.forEach((x) => x.classList.toggle("on", x === r));
    if (!r) return;
    $("nt").textContent = r.dataset.title;
    $("na").textContent = r.dataset.artist;
    $("bar").classList.add("live");
    const img = r.querySelector("img.cv");
    $("ncv").innerHTML = "";
    if (img) {
      const i = new Image();
      i.alt = "";
      i.src = img.src;
      $("ncv").append(i);
    }
    if ("mediaSession" in navigator) {
      navigator.mediaSession.metadata = new MediaMetadata({ title: r.dataset.title, artist: r.dataset.artist, artwork: img ? [{ src: img.src }] : [] });
    }
    const box = r.closest(".elist");
    if (box) {
      const top = r.offsetTop - box.offsetTop;
      if (top < box.scrollTop || top + r.offsetHeight > box.scrollTop + box.clientHeight) box.scrollTo({ top: top - 8, behavior: "smooth" });
    }
  }
  let ticket = 0, player, frame, timer, youtubeReady;
  function clearEmbed() {
    clearInterval(timer);
    player?.destroy();
    frame?.remove();
    player = frame = null;
  }
  async function embed(id, mine) {
    if (!/^[\w-]{11}$/.test(id)) throw new Error("Invalid video");
    youtubeReady ??= new Promise((resolve, reject) => {
      window.onYouTubeIframeAPIReady = resolve;
      const script = document.createElement("script");
      script.src = "https://www.youtube.com/iframe_api";
      script.onerror = reject;
      document.head.append(script);
    });
    await youtubeReady;
    if (mine !== ticket) return;
    frame = document.createElement("iframe");
    frame.title = "YouTube";
    frame.allow = "autoplay; encrypted-media; fullscreen; picture-in-picture";
    frame.referrerPolicy = "strict-origin-when-cross-origin";
    frame.style.cssText = "position:fixed;right:12px;bottom:96px;width:min(356px,calc(100vw - 24px));height:200px;border:0;border-radius:12px;z-index:10";
    frame.src = "https://www.youtube.com/embed/" + id + "?enablejsapi=1&playsinline=1&origin=" + encodeURIComponent(location.origin);
    body.append(frame);
    player = new YT.Player(frame, { events: {
      onReady({ target }) {
        if (mine !== ticket) return;
        target.setVolume(a.muted ? 0 : vol * 100);
        target.playVideo();
        timer = setInterval(() => progress(target.getCurrentTime(), target.getDuration()), 500);
      },
      onStateChange({ data, target }) {
        if (mine !== ticket) return;
        body.classList.toggle("playing", data === 1);
        if (data === 1) fails = 0;
        if (data === 0) repeat === 2 ? target.playVideo() : start(at + 1);
      },
      onError() { if (mine === ticket) a.onerror(); },
    } });
  }
  function start(i) {
    if (i >= order.length && repeat === 1) i = 0;
    if (i < 0 || i >= order.length) return;
    at = i;
    const n = order[i], mine = ++ticket;
    clearEmbed();
    a.pause();
    body.classList.remove("playing");
    show(n);
    $("nb").textContent = "";
    $("npv").classList.remove("on");
    // The source and whether it is a preview, like the app's player bar.
    fetch(base + "/listen/" + n + "?json=1")
      .then((r) => (r.ok ? r.json() : Promise.reject()))
      .then((j) => {
        if (mine !== ticket) return;
        $("nb").textContent = j.badge;
        if (j.embed_id) return embed(j.embed_id, mine);
        $("npv").classList.toggle("on", !!j.preview);
        a.src = j.url;
        a.play().catch(() => {});
      })
      .catch(() => { if (mine === ticket) a.onerror(); });
  }
  const playSong = (n) => start(order.indexOf(n));
  function toggle() {
    if (at < 0) return start(0);
    if (frame) return player?.getPlayerState?.() === 1 ? player.pauseVideo() : player?.playVideo?.();
    a.paused ? a.play().catch(() => {}) : a.pause();
  }
  function setShuffle(on, from) {
    shuffled = on;
    const keep = cur();
    order = natural();
    if (on) {
      for (let i = order.length - 1; i > 0; i--) { const j = Math.floor(Math.random() * (i + 1)); [order[i], order[j]] = [order[j], order[i]]; }
      if (from == null && keep >= 0) { order.splice(order.indexOf(keep), 1); order.unshift(keep); }
    }
    at = keep >= 0 ? order.indexOf(keep) : -1;
    $("bshuf").classList.toggle("on", on);
    pop($("bshuf"));
  }

  rows.forEach((r) => {
    const go = () => (+r.dataset.n === cur() ? toggle() : playSong(+r.dataset.n));
    r.onclick = (e) => { if (!e.target.closest(".more-btn")) go(); };
    r.onkeydown = (e) => { if (e.key === "Enter" || e.key === " ") { e.preventDefault(); go(); } };
    r.oncontextmenu = (e) => { e.preventDefault(); menu(r, e.clientX, e.clientY); };
    r.querySelector(".more-btn").onclick = (e) => { e.stopPropagation(); const b = e.currentTarget.getBoundingClientRect(); menu(r, b.left, b.bottom + 4); };
  });
  const all = $("all"), shuf = $("shuf");
  if (all) all.onclick = () => { if (shuffled) setShuffle(false); start(0); };
  if (shuf) shuf.onclick = () => { setShuffle(true, 0); start(0); };
  $("bshuf").onclick = () => setShuffle(!shuffled);
  $("brep").onclick = () => {
    repeat = (repeat + 1) % 3;
    const b = $("brep");
    b.classList.toggle("on", repeat > 0);
    b.querySelector("svg").outerHTML = repeat === 2
      ? '<svg class="ic" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M3.5 11.5V10a4 4 0 0 1 4-4h9.5"/><path fill="currentColor" d="M20.24 6.87L17.96 8.93Q17 9.8 17 8.5L17 3.5Q17 2.2 17.96 3.07L20.24 5.13Q21.2 6 20.24 6.87Z"/><path d="M20.5 12.5V14a4 4 0 0 1-4 4H7"/><path fill="currentColor" d="M3.76 17.13L6.04 15.07Q7 14.2 7 15.5L7 20.5Q7 21.8 6.04 20.93L3.76 18.87Q2.8 18 3.76 17.13Z"/><path d="M11 10.6l.6-.4a.4.4 0 0 1 .6.4v4.4"/></svg>'
      : '<svg class="ic" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M3.5 11.5V10a4 4 0 0 1 4-4h9.5"/><path fill="currentColor" d="M20.24 6.87L17.96 8.93Q17 9.8 17 8.5L17 3.5Q17 2.2 17.96 3.07L20.24 5.13Q21.2 6 20.24 6.87Z"/><path d="M20.5 12.5V14a4 4 0 0 1-4 4H7"/><path fill="currentColor" d="M3.76 17.13L6.04 15.07Q7 14.2 7 15.5L7 20.5Q7 21.8 6.04 20.93L3.76 18.87Q2.8 18 3.76 17.13Z"/></svg>';
    b.dataset.tip = repeat === 2 ? ds.repeatOne : ds.repeat;
    pop(b);
  };
  $("pp").onclick = () => { press($("pp").firstElementChild); toggle(); };
  $("nx").onclick = () => { press($("nx")); start(at + 1); };
  $("pv").onclick = () => { press($("pv")); const pos = frame ? player?.getCurrentTime?.() : a.currentTime;
    if (pos > 3) seek(0);
    else start(Math.max(0, at - 1)); };

  a.onplay = a.onpause = () => body.classList.toggle("playing", !a.paused);
  a.onplaying = () => { fails = 0; };
  a.onended = () => (repeat === 2 ? (a.currentTime = 0, a.play()) : start(at + 1));
  a.onerror = () => {
    if (at < 0) return;
    if (rows[cur()]) rows[cur()].classList.add("off");
    if (++fails < 5 && (at + 1 < order.length || repeat === 1)) start(at + 1);
    else { body.classList.remove("playing"); toast(ds.unplayable); }
  };

  // Thin bars (widgets.rs thin_bar): click or drag; the value shows above.
  function bar(el, set, live, label) {
    const fill = el.querySelector(".f"), knob = el.querySelector(".k"), lbl = el.querySelector(".lbl");
    const draw = (f) => { fill.style.width = f * 100 + "%"; knob.style.left = f * 100 + "%"; };
    const frac = (e) => { const r = el.getBoundingClientRect(); return Math.min(1, Math.max(0, (e.clientX - r.left) / r.width)); };
    const tag = (f) => { lbl.textContent = label(f); lbl.style.left = f * 100 + "%"; };
    el.addEventListener("pointermove", (e) => { if (!el.classList.contains("drag")) tag(frac(e)); });
    el.onpointerdown = (e) => {
      el.setPointerCapture(e.pointerId);
      el.classList.add("drag");
      const f = frac(e);
      draw(f); tag(f);
      if (live) set(f);
      el.onpointermove = (m) => { const g = frac(m); draw(g); tag(g); if (live) set(g); };
      el.onpointerup = (u) => { el.classList.remove("drag"); el.onpointermove = el.onpointerup = null; set(frac(u)); };
    };
    return draw;
  }
  const duration = () => (frame ? player?.getDuration?.() : a.duration) || 0;
  function seek(f) {
    if (frame) player?.seekTo?.(f * duration(), true);
    else if (a.duration) a.currentTime = f * a.duration;
  }
  const drawSeek = bar($("seek"), seek, false, (f) => fmt(f * duration()));
  const muteIcon = (m) => { $("mute").querySelector("svg").outerHTML = m
    ? '<svg class="ic" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path fill="currentColor" d="M11 5.3v13.4a1 1 0 0 1-1.6.8L6 16.5H4.5a2.5 2.5 0 0 1-2.5-2.5v-4a2.5 2.5 0 0 1 2.5-2.5H6l3.4-3a1 1 0 0 1 1.6.8Z"/><path d="M16 9.5l5 5"/><path d="M21 9.5l-5 5"/></svg>'
    : '<svg class="ic" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path fill="currentColor" d="M11 5.3v13.4a1 1 0 0 1-1.6.8L6 16.5H4.5a2.5 2.5 0 0 1-2.5-2.5v-4a2.5 2.5 0 0 1 2.5-2.5H6l3.4-3a1 1 0 0 1 1.6.8Z"/><path d="M15.5 8.5a5 5 0 0 1 0 7"/><path d="M18.5 5.5a9.5 9.5 0 0 1 0 13"/></svg>';
    $("mute").dataset.tip = m ? ds.unmute : ds.mute; };
  const drawVol = bar($("vol"), (f) => { vol = f; a.volume = f; a.muted = f <= 0.001; muteIcon(a.muted); }, true, (f) => Math.round(f * 100) + "%");
  $("mute").onclick = () => { a.muted = !a.muted; drawVol(a.muted ? 0 : vol); muteIcon(a.muted); };
  a.onvolumechange = () => player?.setVolume?.(a.muted ? 0 : vol * 100);
  a.ontimeupdate = () => { if (!frame) progress(a.currentTime, a.duration); };
  function progress(position, length) {
    const f = length ? position / length : 0;
    if (!$("seek").classList.contains("drag")) drawSeek(f);
    $("mprog").style.width = f * 100 + "%";
    $("t0").textContent = fmt(position);
    $("t1").textContent = fmt(length);
  };

  // Song menu (lists.rs ctx_menu): song name, then Play / Copy title / Copy link.
  let open = null;
  function close() {
    if (!open) return;
    const m = open;
    open = null;
    m.classList.remove("show");
    document.querySelectorAll(".row.menu").forEach((r) => r.classList.remove("menu"));
    setTimeout(() => m.remove(), 120);
  }
  function menu(r, x, y) {
    close();
    const m = document.createElement("div");
    m.className = "ctx";
    const hd = document.createElement("div");
    hd.className = "hd trunc";
    hd.textContent = r.dataset.title;
    const sep = document.createElement("div");
    sep.className = "sep";
    m.append(hd, sep);
    const item = (svg, label, fn) => {
      const b = document.createElement("button");
      b.type = "button";
      b.innerHTML = svg;
      const s = document.createElement("span");
      s.className = "trunc";
      s.textContent = label;
      b.append(s);
      b.onclick = () => { close(); fn(); };
      m.append(b);
    };
    const svg = (p) => `<svg class="ic" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">${p}</svg>`;
    item(svg('<path fill="currentColor" d="M9.14 5.79L17.36 10.71Q19.5 12 17.36 13.29L9.14 18.21Q7 19.5 7 17L7 7Q7 4.5 9.14 5.79Z"/>'), ds.menuPlay, () => playSong(+r.dataset.n));
    item(svg('<rect fill="currentColor" stroke="none" x="8" y="8" width="13.5" height="13.5" rx="3"/><path stroke-width="2.2" d="M5.5 16H4.8a2.6 2.6 0 0 1-2.6-2.6V4.8a2.6 2.6 0 0 1 2.6-2.6h8.6a2.6 2.6 0 0 1 2.6 2.6v.7"/>'), ds.menuCopy, () => copy(r.dataset.title + " - " + r.dataset.artist, ds.copiedSong));
    item(svg('<path d="M9 17H7a5 5 0 0 1 0-10h2"/><path d="M15 7h2a5 5 0 0 1 0 10h-2"/><path d="M8.5 12h7"/>'), ds.menuLink, () => copy(location.origin + base, ds.copied));
    document.body.append(m);
    const w = m.offsetWidth, h = m.offsetHeight;
    m.style.left = Math.max(6, Math.min(innerWidth - w - 6, x)) + "px";
    m.style.top = Math.max(6, Math.min(innerHeight - h - 6, y)) + "px";
    r.classList.add("menu");
    requestAnimationFrame(() => m.classList.add("show"));
    open = m;
  }
  document.addEventListener("pointerdown", (e) => { if (open && !open.contains(e.target) && !e.target.closest(".more-btn")) close(); });
  document.addEventListener("keydown", (e) => {
    if (e.key === "Escape") close();
    if (e.code === "Space" && e.target === document.body) { e.preventDefault(); toggle(); }
  });
  addEventListener("scroll", close, true);

  if ("mediaSession" in navigator) {
    navigator.mediaSession.setActionHandler("play", toggle);
    navigator.mediaSession.setActionHandler("pause", toggle);
    navigator.mediaSession.setActionHandler("nexttrack", () => start(at + 1));
    navigator.mediaSession.setActionHandler("previoustrack", () => start(Math.max(0, at - 1)));
  }
}
