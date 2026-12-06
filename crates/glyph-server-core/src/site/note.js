// The Glyph note in ASCII, as in the app's splash (src/ui/splash.rs in
// glyphmusic/apps): characters stream in from the edges in curved
// currents and assemble the note; then a few characters keep flickering.
const NOTE_ART = [
  "                         ..+.. ",
  "                       ----#+ .",
  "                  ...-++-++++. ",
  "              ..-----+####+0.  ",
  "           .--.-++++##++++++.  ",
  "         +++++++++++---.. ++.  ",
  "        .+++++++.+....   .#+.  ",
  "        +0...+.++.        ++.  ",
  "        +++...            .+.  ",
  "        .+.               ++.  ",
  "        .+.               .0.  ",
  "        .+.               .+.  ",
  "        .+.               .+.  ",
  "        .+.               .+.  ",
  "        .+.               .+.  ",
  "        .+.               ++.  ",
  "        .+.           ... .+.  ",
  "        .+.         ..++++.+.  ",
  "        .+.        .+.++++0..  ",
  "        .+.       ...-+#+++0+  ",
  "  -++++ .+.       +.+####++++  ",
  " .+.+++#.+.       ..++.0++++.  ",
  ".+++###+0+.        +..+.+++.   ",
  ".+.+###++0+         ....+..    ",
  "..+###+++++           ...      ",
  "..+..0++++.                    ",
  " ....++++.                     ",
  "  ....+..                      ",
  "    ...                        ",
];
// p = pink, w = white.
const NOTE_TINT = [
  "                         wwwww ",
  "                       wwwwpp w",
  "                  wwwwwwwpwwww ",
  "              wwwwwwwpppppwww  ",
  "           wwwwwwwpppppwwwwww  ",
  "         wwwpwppppppwwwww www  ",
  "        wwwpppwwwwwwww   wwww  ",
  "        wwwwwwwwww        wpw  ",
  "        wwwwww            www  ",
  "        www               www  ",
  "        www               www  ",
  "        www               www  ",
  "        wpw               wpw  ",
  "        www               www  ",
  "        www               www  ",
  "        wpw               wpw  ",
  "        www           www www  ",
  "        www         wwwwwwwww  ",
  "        wpw        wwwpppwwww  ",
  "        wpw       wwwwpppwwww  ",
  "  wwwww www       wwwwpppppww  ",
  " wwwwppwwww       wwwwwwwppww  ",
  "wwwwpppwwww        wwwwwwpww   ",
  "wwwppppwwww         wwwwwww    ",
  "wwwwpppppww           www      ",
  "wwwwwwppwww                    ",
  " wwwwwwwww                     ",
  "  wwwwwww                      ",
  "    www                        ",
];

// The brand mark (docs/BRAND.md, docs/brand/grid.txt): the note in big
// characters on a square grid, white like the app icon; the "0"s are pink glints.
const MARK_ART = [
  "      :+#0#",
  "   :+##0###",
  "   #0##+:##",
  "   ##+:  ##",
  "   ##    ##",
  "   #0    #0",
  "   ##   :##",
  "   ##  +#0#",
  " :+## :####",
  "+#0##  ##0+",
  "###0+  +#+ ",
  "+##+       ",
];
const MARK_TINT = MARK_ART.map(l => l.replace(/0/g, "p").replace(/[^ p]/g, "w"));

// canvas: fills its CSS box; the note is drawn centred, rowH px per row.
// `opts.mark`: draw the brand mark (square cells, bigger characters)
// instead of the app splash's fine note. Returns `{ setScroll(f), replay() }`
// so the page can softly disperse the note as the hero scrolls away.
function glyphNote(canvas, rowH, opts = {}) {
  const ART = opts.mark ? MARK_ART : NOTE_ART, TINT = opts.mark ? MARK_TINT : NOTE_TINT;
  const CELL_ASPECT = opts.mark ? 1 : 25.2 / 19.85, FONT = opts.mark ? 1.5 : 0.95, STREAMS = 6;
  const rnd = (i, salt) => {
    let h = (Math.imul(i, 0x9e3779b9) ^ Math.imul(salt, 0x85ebca6b)) >>> 0;
    h = (h ^ (h >>> 15)) >>> 0;
    h = Math.imul(h, 0x2c1b3c6d) >>> 0;
    h = (h ^ (h >>> 12)) >>> 0;
    return (h & 0xffff) / 65535;
  };
  const easeInOut = t => t < 0.5 ? 4 * t * t * t : 1 - Math.pow(-2 * t + 2, 3) / 2;
  const ps = [];
  let i = 0;
  ART.forEach((line, row) => [...line].forEach((ch, col) => {
    if (ch === " ") return;
    const stream = Math.floor(rnd(i, 1) * STREAMS) % STREAMS;
    const base = stream / STREAMS * Math.PI * 2 + 0.4;
    ps.push({
      ch, pink: TINT[row][col] === "p", col, row,
      angle: base + (rnd(i, 2) - 0.5) * 0.35,
      lane: rnd(i, 3) - 0.5,
      swirl: (stream % 2 === 0 ? 0.9 : -0.9) * (0.75 + 0.5 * rnd(stream, 7)),
      delay: stream * 0.06 + rnd(i, 4) * 0.5,
      dur: 0.8 + rnd(i, 5) * 0.3,
      scatterAng: rnd(i, 11) * Math.PI * 2,
      scatterMag: 0.4 + rnd(i, 13) * 0.85,
      glitch: 0, alt: ch, ox: 0, oy: 0, vx: 0, vy: 0,
    });
    i++;
  }));
  const settled = Math.max(...ps.map(p => p.delay + p.dur));
  const still = matchMedia("(prefers-reduced-motion: reduce)").matches;
  const ctx = canvas.getContext("2d");
  let start = performance.now();
  let scrollFactor = 0;
  let accent = "#ff5fd2";
  const FLICKER = ".-+#0";
  // Cursor in canvas px; characters near it are pushed out of a bubble.
  let mouse = null;
  const track = e => { const r = canvas.getBoundingClientRect(); mouse = [e.clientX - r.left, e.clientY - r.top]; };
  canvas.addEventListener("pointermove", track);
  canvas.addEventListener("pointerdown", track);
  canvas.addEventListener("pointerleave", () => { mouse = null; });

  function frame(now) {
    const dpr = window.devicePixelRatio || 1;
    const w = canvas.clientWidth, h = canvas.clientHeight;
    if (w > 0 && h > 0 && !document.hidden) {
      if (canvas.width !== Math.round(w * dpr) || canvas.height !== Math.round(h * dpr)) {
        canvas.width = Math.round(w * dpr); canvas.height = Math.round(h * dpr);
      }
      ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
      ctx.clearRect(0, 0, w, h);
      const t = still ? settled : (now - start) / 1000;
      const cellH = rowH, cellW = rowH / CELL_ASPECT;
      const cols = Math.max(...ART.map(l => l.length)), rows = ART.length;
      const cx = w / 2, cy = h / 2;
      const left = cx - cols * cellW / 2, top = cy - rows * cellH / 2;
      const reach = Math.max(w, h) * 0.54;
      ctx.font = `700 ${rowH * FONT}px "JetBrains Mono", Consolas, Menlo, monospace`;
      ctx.textAlign = "center";
      ctx.textBaseline = "middle";
      const at = (p, e) => {
        const a = p.angle;
        const sx = cx + reach * Math.cos(a) + Math.cos(a + Math.PI / 2) * p.lane * 90;
        const sy = cy + reach * Math.sin(a) + Math.sin(a + Math.PI / 2) * p.lane * 90;
        const ca = a + p.swirl;
        const kx = cx + reach * 0.48 * Math.cos(ca), ky = cy + reach * 0.48 * Math.sin(ca);
        const tx = left + (p.col + 0.5) * cellW, ty = top + (p.row + 0.5) * cellH, u = 1 - e;
        return [u * u * sx + 2 * u * e * kx + e * e * tx, u * u * sy + 2 * u * e * ky + e * e * ty];
      };
      // After assembly a few characters flicker, like the app's decode reveal.
      if (!still && t > settled && Math.random() < 0.16) {
        const p = ps[Math.floor(Math.random() * ps.length)];
        p.alt = FLICKER[Math.floor(Math.random() * FLICKER.length)];
        p.glitch = t + 0.12 + Math.random() * 0.2;
      }
      const sAmp = still ? 0 : scrollFactor * 42;
      // Physics on the offsets from each char's home: a spring pulls it home,
      // the cursor clears a bubble, and chars push each other apart so the
      // displaced ones spread out instead of clumping on the bubble's rim.
      if (!still) {
        const R = rowH * 4.5, gap = cellW * 0.95, g = new Map();
        for (const p of ps) {
          const e = easeInOut(Math.min(1, Math.max(0, (t - p.delay) / p.dur)));
          const [hx, hy] = at(p, e);
          const sdx = Math.cos(p.scatterAng) * sAmp * p.scatterMag;
          const sdy = Math.sin(p.scatterAng) * sAmp * p.scatterMag;
          p.x = hx + p.ox + sdx; p.y = hy + p.oy + sdy;
          p.vx -= p.ox * 0.06; p.vy -= p.oy * 0.06;
          if (mouse) {
            const dx = p.x - mouse[0], dy = p.y - mouse[1], d = Math.hypot(dx, dy) || 0.01;
            if (d < R) { const f = (R - d) / R * 2.2; p.vx += dx / d * f; p.vy += dy / d * f; }
          }
          const k = Math.floor(p.x / gap) + "," + Math.floor(p.y / gap);
          (g.get(k) || g.set(k, []).get(k)).push(p);
        }
        for (const p of ps) {
          const gx = Math.floor(p.x / gap), gy = Math.floor(p.y / gap);
          for (let ix = -1; ix <= 1; ix++) for (let iy = -1; iy <= 1; iy++) {
            for (const q of g.get((gx + ix) + "," + (gy + iy)) || []) {
              if (q === p || t < settled) continue;
              const dx = p.x - q.x, dy = p.y - q.y, d = Math.hypot(dx, dy);
              if (d < gap && d > 0.001) { const f = (gap - d) / gap * 0.5; p.vx += dx / d * f; p.vy += dy / d * f; }
            }
          }
        }
        for (const p of ps) {
          p.vx *= 0.78; p.vy *= 0.78;
          p.ox += p.vx; p.oy += p.vy;
        }
      }
      const fade = still ? 1 : Math.max(0.16, 1 - scrollFactor * 0.55);
      for (const p of ps) {
        const raw = Math.min(1, Math.max(0, (t - p.delay) / p.dur));
        if (raw <= 0) continue;
        const e = easeInOut(raw);
        const trail = raw < 1 ? [[0.07, 0.18], [0.035, 0.4], [0, 1]] : [[0, 1]];
        const glitching = p.glitch > t;
        const sdx = Math.cos(p.scatterAng) * sAmp * p.scatterMag;
        const sdy = Math.sin(p.scatterAng) * sAmp * p.scatterMag;
        for (const [back, alpha] of trail) {
          const [x0, y0] = at(p, Math.max(0, e - back));
          const x = x0 + p.ox + sdx, y = y0 + p.oy + sdy;
          ctx.globalAlpha = alpha * fade;
          ctx.fillStyle = p.pink || glitching ? accent : "#f2f2f2";
          ctx.fillText(glitching ? p.alt : p.ch, x, y);
        }
      }
      ctx.globalAlpha = 1;
    }
    if (!still && visible) requestAnimationFrame(frame);
    else running = false;
  }
  // Only draw while the canvas is on screen; scrolling back wakes it up.
  let visible = true, running = true;
  if ("IntersectionObserver" in window) {
    new IntersectionObserver(es => {
      visible = es[es.length - 1].isIntersecting;
      if (visible && !running && !still) { running = true; requestAnimationFrame(frame); }
    }).observe(canvas);
  }
  requestAnimationFrame(frame);
  if (still) addEventListener("resize", () => requestAnimationFrame(frame));
  return {
    setScroll(f) { scrollFactor = Math.max(0, Math.min(1, f)); },
    setAccent(c) { if (c) { accent = c; if (still) requestAnimationFrame(frame); } },
    replay() { start = performance.now(); for (const p of ps) { p.ox = p.oy = p.vx = p.vy = 0; } },
  };
}
