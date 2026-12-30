// neewer-bridge's page. Reads the bridge's live feed and draws it; asks the
// bridge to do things with POSTs. Text from the bridge (light names, which
// anyone nearby can broadcast) only ever goes in as text, never as HTML.
'use strict';

// ---- small helpers ----------------------------------------------------------

/** Make an element: `el('b', {class: 'x', onclick: f}, child, 'text')`. */
function el(tag, props, ...children) {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(props || {})) {
    if (v === undefined || v === null || v === false) continue;
    if (k.startsWith('on')) e.addEventListener(k.slice(2), v);
    else if (k === 'value') e.value = v;
    else e.setAttribute(k, v === true ? '' : v);
  }
  e.append(...children.filter((c) => c !== undefined && c !== null));
  return e;
}

function svg(tag, props, ...children) {
  const e = document.createElementNS('http://www.w3.org/2000/svg', tag);
  for (const [k, v] of Object.entries(props || {})) e.setAttribute(k, v);
  e.append(...children);
  return e;
}

/** Change text only when it differs, so a selection in it survives. */
function put(node, text) {
  text = String(text);
  if (node.textContent !== text) node.textContent = text;
}

function attr(node, name, value) {
  if (value === null || value === undefined || value === false) {
    if (node.hasAttribute(name)) node.removeAttribute(name);
  } else if (node.getAttribute(name) !== String(value)) node.setAttribute(name, value);
}

/** Set an element's classes in one go, if they changed. */
function cls(node, value) {
  if (node.getAttribute('class') !== value) node.setAttribute('class', value);
}

const mono = (text, extra) => el('span', { class: 'mono' + (extra ? ' ' + extra : '') }, text ?? '');
const label = (text) => el('span', { class: 'label' }, text);
const minus = (n) => String(n).replace('-', '\u2212');

// ---- time ------------------------------------------------------------------

/** The bridge's clock minus this one, seconds. */
let clockGap = 0;
const DAY = 86400;
const bridgeNow = () => Date.now() / 1000 + clockGap;
const two = (n) => String(n).padStart(2, '0');
const MONTHS = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];

/** `08:35` for today, `10 Dec` for another day. */
function when(seconds) {
  if (seconds === null || seconds === undefined) return '-';
  const t = new Date(seconds * 1000);
  const now = new Date(bridgeNow() * 1000);
  return t.toDateString() === now.toDateString() ? clock(t) : `${t.getDate()} ${MONTHS[t.getMonth()]}`;
}
const clock = (t) => `${two(t.getHours())}:${two(t.getMinutes())}`;
const full = (seconds) => (seconds ? new Date(seconds * 1000).toLocaleString() : '');

/** `13 d 7 h`, `2 h 46 m`, `5 m`. */
function span(seconds) {
  const m = Math.max(0, Math.floor(seconds / 60));
  const h = Math.floor(m / 60);
  if (h >= 24) return `${Math.floor(h / 24)} d ${h % 24} h`;
  return h ? `${h} h ${m % 60} m` : `${m} m`;
}

// ---- words -----------------------------------------------------------------

const WORDS = {
  connected: ['connected', 'ok'],
  dropping: ['keeps dropping', 'warn'],
  connecting: ['connecting', 'warn'],
  not_heard: ['not heard', ''],
  stuck: ['stuck', 'bad'],
  no_bluetooth: ['no bluetooth', ''],
  updating: ['updating', 'ok'],
};
const BLUETOOTH = {
  working: ['working', 'ok'],
  stalled: ['stalled', 'bad'],
  stuck: ['not searching', 'bad'],
  no_adapter: ['no adapter', 'bad'],
  starting: ['starting', ''],
};
const BRIDGE = {
  starting: ['starting', ''],
  running: ['running', 'ok'],
  restarting: ['restarting', 'warn'],
  failed: ['failed', 'bad'],
  no_adapter: ['waiting', 'warn'],
};

/** A square and a word, in a slot of its own. */
function stateSlot() {
  const node = el('span', { class: 'state' });
  return {
    node,
    set([text, tone]) {
      put(node, text);
      cls(node, 'state' + (tone ? ' ' + tone : ''));
    },
  };
}

// ---- the lights, drawn ------------------------------------------------------
// One flat drawing per kind of light (`Shape` in src/models.rs names them all).
// The lit part takes the color being sent, through --lit.

const BODY = '#55554f', DARK = '#33332f', EDGE = '#7f7e79', LIT = 'var(--lit)';
const box = (x, y, w, h, f) => `<path fill="${f}" d="M${x} ${y}h${w}v${h}h${-w}z"/>`;
const path = (d, f, more) => `<path d="${d}" fill="${f}"${more || ''}/>`;
/** The gaps between a panel's LEDs. */
function leds(x, y, w, h, n, m) {
  let d = '';
  for (let i = 1; i < n; i++) d += `M${x + (w * i) / n} ${y}v${h}`;
  for (let i = 1; i < m; i++) d += `M${x} ${y + (h * i) / m}h${w}`;
  return `<path d="${d}" stroke="#1b1b1a" stroke-opacity=".45" stroke-width="2" fill="none"/>`;
}
function tube(length, thick, grip, foot) {
  const x = (200 - length) / 2, y = 50 - thick / 2, rim = thick > 18 ? 2 : 0;
  return box(x, y, length, thick, BODY) + box(x + 5, y + rim, length - 10 - (grip || 0), thick - 2 * rim, LIT) +
    (foot ? box(x + 14, y + thick, length - 28, 6, DARK) : '');
}
function panel(w, h, n, m) {
  const x = 100 - w / 2, y = 50 - h / 2;
  return box(x - 6, y - 6, w + 12, h + 12, BODY) + box(x, y, w, h, LIT) + (n ? leds(x, y, w, h, n, m) : '');
}
const DRAWINGS = {
  tube: () => tube(188, 13),
  tube_grip: () => tube(188, 13, 44),
  tube_stand: () => box(96, 50, 8, 46, EDGE) + tube(150, 13),
  bar: () => tube(150, 26, 0, true),
  wide_bar: () => tube(184, 46),
  cylinder: () => box(74, 6, 52, 88, DARK) + box(74, 12, 34, 76, LIT) + box(74, 6, 52, 6, EDGE) + box(74, 88, 52, 6, EDGE),
  mat: () => box(64, 3, 72, 94, BODY) + box(69, 8, 62, 84, LIT) + leds(69, 8, 62, 84, 7, 9),
  torch: () => box(22, 34, 140, 32, BODY) + box(162, 30, 14, 40, LIT) + box(70, 42, 44, 16, DARK) + box(30, 40, 6, 20, EDGE),
  ring: () => box(96, 86, 8, 10, EDGE) +
    `<circle cx="100" cy="46" r="36" fill="none" stroke="${BODY}" stroke-width="15"/>` +
    `<circle cx="100" cy="46" r="36" fill="none" stroke="${LIT}" stroke-width="10"/>`,
  round: () => box(96, 84, 8, 14, EDGE) + `<circle cx="100" cy="46" r="42" fill="${BODY}"/><circle cx="100" cy="46" r="37" fill="${LIT}"/>`,
  bulb: () => path('M100 4a30 30 0 0 1 30 32H70A30 30 0 0 1 100 4z', LIT) + path('M70 36h60l-14 36H84z', EDGE) +
    box(86, 72, 28, 18, BODY) + box(92, 90, 16, 6, DARK),
  twin_arm: () => path('M100 82C100 50 84 40 62 40M100 82C100 50 116 40 138 40', 'none', ` stroke="${EDGE}" stroke-width="5"`) +
    box(90, 78, 20, 16, BODY) + [[48, 28], [152, -28]].map(([x, turn]) =>
      `<g transform="translate(${x},28) rotate(${turn})">${box(-34, -9, 68, 18, BODY)}${box(-30, -6, 60, 12, LIT)}</g>`).join(''),
  tent: () => box(56, 4, 88, 92, BODY) + box(62, 10, 76, 80, DARK) + box(66, 10, 68, 10, LIT) +
    path('M66 20h68l-10 62H76z', LIT, ' opacity=".25"'),
  soft_panel: () => panel(128, 76),
  yoke_panel: () => path('M26 31h5v58h138v-58h5v63h-148z', EDGE) + box(96, 91, 8, 8, EDGE) + box(35, 6, 130, 76, BODY) + box(40, 11, 120, 66, LIT),
  pocket_panel: () => panel(116, 66, 8, 5),
  small_panel: () => panel(58, 76, 4, 5),
  door_panel: () => path('M56 22l-22 -8v72l22 -8zM144 22l22 -8v72l-22 -8z', DARK) + path('M56 22l8 -14h72l8 14zM56 78l8 14h72l8 -14z', DARK) +
    box(53, 19, 94, 62, BODY) + box(56, 22, 88, 56, LIT) + leds(56, 22, 88, 56, 8, 5),
  small_head: () => path('M36 14l-20 -10v72l20 -10z', LIT, ' opacity=".4"') + path('M44 14L96 26V56L44 66z', DARK) + box(36, 14, 8, 52, LIT) +
    box(96, 6, 44, 88, BODY) + box(104, 14, 28, 34, DARK) + box(104, 58, 12, 12, EDGE) + box(120, 58, 12, 12, EDGE),
  head: () => path('M178 16l20 -10v88l-20 -10z', LIT, ' opacity=".4"') + box(50, 31, 70, 38, BODY) + box(50, 31, 8, 38, EDGE) +
    path('M120 35L170 16V84L120 65z', DARK) + box(170, 16, 8, 68, LIT) + box(81, 69, 8, 27, EDGE),
  unknown: () => panel(96, 60),
};

function drawing(shape) {
  const node = svg('svg', { viewBox: '0 0 200 100', class: 'art', role: 'img' });
  let drawn = null;
  const set = (shape, name, light, away) => {
    if (shape !== drawn) {
      drawn = shape;
      // Our own constant markup, picked by name.
      node.innerHTML = (DRAWINGS[shape] || DRAWINGS.unknown)();
    }
    attr(node, 'aria-label', name);
    cls(node, 'art' + (away ? ' away' : ''));
    node.style.setProperty('--lit', light || '#2a2a28');
  };
  if (shape) set(shape, '');
  return { node, set };
}

/** How a color looks at its brightness, on a dark page: never quite black. */
function glow(css, level) {
  const k = Math.pow(Math.max(0, Math.min(100, level)) / 100, 0.45);
  const part = (i) => Math.round(parseInt(css.slice(i, i + 2), 16) * k + 26 * (1 - k));
  return `rgb(${part(1)}, ${part(3)}, ${part(5)})`;
}

// ---- the last 24 hours ------------------------------------------------------

/** The strip of one light: connected from the bottom up, the rest dropped. */
function stripView() {
  const node = svg('svg', { viewBox: '0 0 96 10', preserveAspectRatio: 'none', class: 'strip', role: 'img' });
  const title = svg('title');
  let held = '';
  return {
    node,
    set(l) {
      put(title, l.up === null ? `${l.label}: nothing known yet` :
        `${l.label}: connected ${l.up} % of the last 24 hours, ${l.drops} drop${l.drops === 1 ? '' : 's'}`);
      const key = l.strip.join();
      if (key === held && node.firstChild) return;
      held = key;
      const parts = [title];
      for (let i = 0; i < l.strip.length;) {
        const v = l.strip[i];
        let j = i;
        while (j < l.strip.length && l.strip[j] === v) j++;
        const at = { x: i, width: j - i };
        if (v === null) parts.push(svg('rect', { ...at, y: 0, height: 10, class: 'unknown' }));
        else if (v < 0) parts.push(svg('rect', { ...at, y: 0, height: 10, class: 'away' }));
        else {
          if (v < 100) parts.push(svg('rect', { ...at, y: 0, height: 10, class: 'down' }));
          if (v > 0) parts.push(svg('rect', { ...at, y: 10 - v / 10, height: v / 10, class: 'up' }));
        }
        i = j;
      }
      node.replaceChildren(...parts);
    },
  };
}

/** `08:35 14:35 20:35 02:35 now`. */
function axis() {
  const marks = [24, 18, 12, 6].map(() => el('span'));
  const node = el('div', { class: 'axis mono' }, ...marks, el('span', null, 'now'));
  return { node, tick: () => marks.forEach((m, i) => put(m, clock(new Date((bridgeNow() - (24 - 6 * i) * 3600) * 1000)))) };
}

/** Signal strength at each reading, -40 to -110 dBm. */
function plotView() {
  const dots = svg('g');
  const art = svg('svg', { viewBox: '0 0 240 70', preserveAspectRatio: 'none', role: 'img', 'aria-label': 'signal over the last 24 hours' },
    ...[10, 30, 50].map((y) => svg('line', { x1: 0, x2: 240, y1: y, y2: y })), dots);
  const node = el('div', { class: 'plot' }, art,
    ...[[-50, 14.3], [-70, 42.9], [-90, 71.4]].map(([v, top]) => {
      const s = mono(minus(v));
      s.style.top = top + '%';
      return s;
    }));
  let held = '';
  return {
    node,
    set(signals) {
      // Everything moves left as time goes by; once a minute is often enough.
      const now = bridgeNow();
      const key = signals.length + ':' + (signals.length ? signals[signals.length - 1] : '') + ':' + Math.floor(now / 60);
      if (key === held) return;
      held = key;
      dots.replaceChildren(...signals.map(([at, dbm]) => {
        const x = 240 * (1 - (now - at) / DAY);
        if (x < 0) return '';
        const p = svg('path', { d: `M${Math.min(240, x).toFixed(1)} ${Math.max(0, Math.min(70, -dbm - 40))}h0` });
        p.append(svg('title', null, `${minus(dbm)} dBm, ${when(at)}`));
        return p;
      }).filter(Boolean));
    },
  };
}

// ---- asking the bridge to do things -----------------------------------------

/** POST and return the answer, or throw with a message fit to show. */
async function ask(what, body) {
  // Blinking a light that has to be connected to first can take a minute.
  const limit = new AbortController(), timer = setTimeout(() => limit.abort(), 90000);
  let r;
  try {
    r = await fetch('/api/' + what, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'x-neewer-bridge': '1' },
      body: body instanceof Blob ? body : JSON.stringify(body || {}),
      signal: limit.signal,
    });
  } catch {
    throw new Error(limit.signal.aborted ? 'no answer from the bridge' : 'no connection to the bridge');
  } finally {
    clearTimeout(timer);
  }
  const answer = await r.json().catch(() => ({}));
  if (r.ok) return answer;
  if (r.status === 401 && what !== 'login') {
    showLogin();
    throw new Error('log in first');
  }
  throw new Error(answer.error || `the bridge said ${r.status}`);
}

/** The bar at the bottom: a trouble that lasts, or word of what just happened. */
const notice = {
  node: el('div', { class: 'notice', role: 'status', hidden: true }),
  lasting: null,
  passing: null,
  show() {
    const now = this.passing || this.lasting;
    if (now) {
      put(this.node, now[0]);
      cls(this.node, 'notice' + (now[1] ? ' ' + now[1] : ''));
    }
    this.node.hidden = !now;
  },
  say(text, tone) {
    clearTimeout(this.timer);
    this.passing = [text, tone];
    this.timer = setTimeout(() => { this.passing = null; this.show(); }, 5000);
    this.show();
  },
  last(text, tone) {
    this.lasting = text ? [text, tone] : null;
    this.show();
  },
};

/** A button that does `action`, and cannot be pressed again until it is done. */
function button(text, action, kind) {
  const b = el('button', { class: 'button' + (kind ? ' ' + kind : ''), type: 'button' }, text);
  let busy = false, able = true, why = '';
  const show = () => {
    b.disabled = busy || !able;
    attr(b, 'title', able ? null : why);
  };
  const run = async () => {
    if (busy || !able) return;
    busy = true;
    show();
    try {
      await action();
    } catch (e) {
      notice.say(e.message, 'bad');
    }
    busy = false;
    show();
  };
  b.addEventListener('click', run);
  return {
    node: b,
    run,
    can(ok, reason) {
      if (able === !!ok && why === (reason || '')) return;
      able = !!ok;
      why = reason || '';
      show();
    },
  };
}

const HOLD_MS = 1200;

/** One that has to be held down, for what cannot be taken back at once. */
function holdButton(text, action, kind) {
  const b = button(text, action, 'hold' + (kind ? ' ' + kind : ''));
  const node = b.node;
  node.removeEventListener('click', b.run);
  let timer = 0;
  const words = document.createTextNode(text);
  node.replaceChildren(words);
  const start = () => {
    if (node.disabled || timer) return;
    node.classList.add('holding');
    timer = setTimeout(() => { stop(true); b.run(); }, HOLD_MS);
  };
  const stop = (finished) => {
    if (!timer) return;
    clearTimeout(timer);
    timer = 0;
    node.classList.remove('holding');
    if (finished) return;
    // Let go too soon: say what it wants, in the same space.
    node.style.width = node.offsetWidth + 'px';
    words.data = 'hold';
    setTimeout(() => { words.data = text; node.style.width = ''; }, 900);
  };
  const isPress = (e) => e.key === 'Enter' || e.key === ' ';
  node.addEventListener('pointerdown', (e) => { if (e.button === 0) start(); });
  for (const ev of ['pointerup', 'pointerleave', 'pointercancel', 'blur']) node.addEventListener(ev, () => stop(false));
  node.addEventListener('keydown', (e) => { if (isPress(e)) { e.preventDefault(); if (!e.repeat) start(); } });
  node.addEventListener('keyup', (e) => { if (isPress(e)) { e.preventDefault(); stop(false); } });
  node.addEventListener('contextmenu', (e) => e.preventDefault());
  return b;
}

// ---- forms -----------------------------------------------------------------

let profiles = [{ id: 'rgb', channels: 3 }];
const channelsOf = (id) => (profiles.find((p) => p.id === id) || { channels: 1 }).channels;

/** The four things a light has in the config. */
function lightForm(onchange) {
  const input = (props) => el('input', { autocomplete: 'off', spellcheck: 'false', ...props });
  const name = input({ maxlength: 60 });
  const number = (max) => input({ class: 'mono', inputmode: 'numeric', pattern: '[0-9]*', maxlength: String(max).length, required: true });
  const universe = number(32767), address = number(512);
  const profile = el('select', null, ...profiles.map((p) => el('option', { value: p.id }, `${p.id}, ${p.channels} ch`)));
  const field = (text, control, kind) => el('label', { class: 'field' + (kind ? ' ' + kind : '') }, text, control);
  const node = el('form', { class: 'form', onsubmit: (e) => e.preventDefault() },
    field('name', name, 'wide'), field('universe', universe), field('channel', address), field('profile', profile, 'pick'));
  const fields = { name, universe, address, profile }, all = Object.keys(fields);
  let given = null, saved = null;
  const touched = (k) => fields[k].value.trim() !== String(given[k]).trim();
  const read = () => ({ name: name.value.trim(), universe: Number(universe.value), address: Number(address.value), profile: profile.value });
  const whole = (v, low, high) => /^\d+$/.test(v) && Number(v) >= low && Number(v) <= high;
  const f = {
    node,
    read,
    /** Take over the bridge's values, but for what someone is in the middle of changing. */
    give(v) {
      // Just after a save the bridge still tells the old ones for a moment.
      if (saved && Date.now() < saved.until && all.some((k) => v[k] !== saved.values[k])) return;
      saved = null;
      for (const k of all) {
        if ((!given || !touched(k)) && fields[k].value !== String(v[k])) fields[k].value = v[k];
      }
      given = v;
      f.check();
    },
    /** The bridge has taken these. */
    saved(values) {
      given = values;
      saved = { values, until: Date.now() + 15000 };
    },
    changed: () => !!given && all.some(touched),
    /** Only what was changed: someone else may have changed the rest. */
    changes: () => Object.fromEntries(Object.entries(read()).filter(([k]) => touched(k))),
    ok: () => whole(universe.value, 0, 32767) && whole(address.value, 1, 513 - channelsOf(profile.value)),
    check() {
      cls(universe, 'mono' + (whole(universe.value, 0, 32767) ? '' : ' wrong'));
      cls(address, 'mono' + (whole(address.value, 1, 513 - channelsOf(profile.value)) ? '' : ' wrong'));
    },
  };
  node.addEventListener('input', () => { f.check(); onchange(); });
  node.addEventListener('focusin', () => onchange());
  return f;
}

const VERSION = /^\d{1,3}\.\d{1,3}\.\d{1,3}$/;
/** The light that is being sent new firmware: nothing may get in its way. */
const updating = () => status.lights.find((l) => l.update && l.update.stage === 'sending');
const minutes = (seconds) => (seconds < 60 ? `${Math.ceil(seconds / 10) * 10} s` : `${Math.round(seconds / 60)} m`);

/** New firmware for one light: pick a file, see whether it fits, send it, watch. */
function firmwareForm(mac) {
  const state = stateSlot();
  const input = el('input', { type: 'file', accept: '.bin', hidden: true });
  const pick = button('choose file', () => input.click());
  const called = el('span', { class: 'file cut' });
  const version = el('input', { class: 'mono', autocomplete: 'off', spellcheck: 'false', maxlength: 11, inputmode: 'decimal' });
  const done = el('i'), bar = el('div', { class: 'bar', role: 'progressbar', 'aria-label': 'firmware sent' }, done);
  const said = el('p', { class: 'said' });
  // What was picked, and what the bridge made of it: { file, checked, wrong }.
  let light = null, chosen = null;
  const send = (start) => ask('firmware',
    new Blob([JSON.stringify({ mac, file: chosen.file.name, version: version.value.trim(), start }) + '\n', chosen.file]));
  const update = holdButton('update', async () => {
    await send(true);
    chosen = null;
    show();
  });
  input.addEventListener('change', async () => {
    const file = input.files[0];
    // So the same file can be picked again after it was changed.
    input.value = '';
    if (!file) return;
    const mine = chosen = { file };
    version.value = '';
    show();
    try {
      mine.checked = await send(false);
      if (mine === chosen) version.value = mine.checked.version || '';
    } catch (e) {
      mine.wrong = e.message;
    }
    if (mine === chosen) show();
  });
  version.addEventListener('input', () => show());

  /** [state, details, percent] */
  function words() {
    const u = light.update, going = u && (u.stage === 'sending' || u.stage === 'restarting');
    if (going && u.stage === 'sending') {
      return [[`sending ${u.to}`, 'ok'], `${u.percent} %${u.left === null ? '' : `, ${minutes(u.left)} left`}, keep it powered`, u.percent];
    }
    if (going) {
      if (bridgeNow() - u.at < 120) return [[`installing ${u.to}`, 'ok'], 'the light restarts by itself', 100];
      return [['not back yet', 'warn'], 'hold its power button for a second', 100];
    }
    if (chosen) {
      if (chosen.wrong) return [['not usable', 'bad'], chosen.wrong, 0];
      const c = chosen.checked;
      if (!c) return [['checking', ''], '', 0];
      const about = `${Math.ceil(c.size / 1024)} KB, about ${c.minutes} m${light.firmware ? `, runs ${light.firmware} now` : ''}`;
      return [c.sure ? ['fits this light', 'ok'] : ['not marked for a light, make sure', 'warn'], about, 0];
    }
    if (u && u.stage === 'done') {
      // Not every light says what it runs; one that says something else has failed.
      return light.firmware === u.to ? [[`${u.to} installed`, 'ok'], `${when(u.at)}, ${u.file}`, 100]
        : [['restarted', 'ok'], `${when(u.at)}, it has not said yet that it runs ${u.to}`, 100];
    }
    if (u) return [['failed', 'bad'], `${when(u.at)}, ${u.why}, still on ${light.firmware || 'the old one'}`, 0];
    return [['', ''], light.firmware ? `runs ${light.firmware}` : '', 0];
  }
  function show() {
    const other = updating(), busy = !!other;
    const [word, text, percent] = words();
    state.set(word);
    put(said, text);
    attr(said, 'title', text);
    attr(bar, 'aria-valuenow', percent);
    done.style.width = percent + '%';
    put(called, chosen ? chosen.file.name : light.update && light.update.stage === 'sending' ? light.update.file : 'no file');
    attr(called, 'title', called.textContent);
    const ready = !!(chosen && chosen.checked);
    version.disabled = !ready;
    cls(version, 'mono' + (ready && !VERSION.test(version.value.trim()) ? ' wrong' : ''));
    pick.can(!busy, 'an update is going on');
    update.can(!busy && ready && VERSION.test(version.value.trim()) && status.phase === 'running' && light.connected,
      busy ? 'an update is going on' : !ready ? 'choose a file first' : !light.connected ? 'it is not connected' : 'say which version it is');
  }
  return {
    node: el('section', { class: 'sheet' }, el('div', { class: 'head' }, el('h2', null, 'firmware'), state.node),
      el('form', { class: 'form', onsubmit: (e) => e.preventDefault() }, input, pick.node, called,
        el('label', { class: 'field version' }, 'version', version), update.node), bar, said),
    changed: () => !!chosen,
    set(l) {
      light = l;
      show();
    },
  };
}

/** The lights that already use any of these channels. */
const sharing = (v, except) => (status ? status.lights : []).filter((l) => l.mac !== except && l.universe === v.universe &&
  l.address < v.address + channelsOf(v.profile) && v.address < l.address + l.channels);

/** A free start channel that keeps to the spacing the other lights have. */
function freeChannel(universe, count, taken) {
  const used = [...status.lights.filter((l) => l.universe === universe).map((l) => [l.address, l.channels]), ...(taken || [])];
  const gcd = (a, b) => (b ? gcd(b, a % b) : a);
  const step = Math.max(used.reduce((g, [a]) => gcd(g, a - 1), 0) || 0, 0) || count;
  for (const by of [step, 1]) {
    for (let at = 1; at + count <= 513; at += by) {
      if (!used.some(([a, n]) => a < at + count && at < a + n)) return at;
    }
  }
  return 1;
}

// ---- views -----------------------------------------------------------------

let status = null;
let log = [];

const facts = (names) => {
  const slots = names.map(() => el('dd', { class: 'mono' }, '-'));
  const rows = names.map((n, i) => el('div', null, el('dt', null, n), slots[i]));
  return { rows, set: (values) => values.forEach((v, i) => { put(slots[i], v); attr(slots[i], 'title', String(v).length > 16 ? v : null); }) };
};
const pair = (name) => {
  const l = label(name), v = mono('-');
  return { node: el('div', { class: 'pair' }, l, v), set: (value, text) => { if (text) put(l, text); put(v, value); attr(v, 'title', String(value).length > 9 ? value : null); } };
};

/** The color a light is being sent, as a swatch. */
function swatch() {
  const node = el('span', { class: 'swatch' });
  return {
    node,
    set(l) {
      const c = l.color;
      const none = !c || c.untouched || !c.level;
      cls(node, 'swatch' + (none ? ' none' : l.connected ? '' : ' waiting'));
      node.style.setProperty('--c', none ? '' : c.css);
    },
  };
}
const level = (l) => (!l.color || l.color.untouched ? '-' : l.color.level ? `${l.color.level} %` : 'off');

function paint(art, l) {
  const c = l.color;
  const lit = l.connected && c && !c.untouched && c.level > 0;
  art.set(l.shape, l.model || l.label, lit ? glow(c.css, c.level) : null, !l.connected);
}

function homeRow(l) {
  const art = drawing(), name = el('span', { class: 'name cut' }), state = stateSlot(), sw = swatch(), lv = mono(), strip = stripView();
  const node = el('a', { class: 'row', href: '#/light/' + l.mac }, art.node, el('span', { class: 'who' }, name, state.node),
    el('span', { class: 'color' }, sw.node, lv), strip.node);
  return {
    node,
    set(l) {
      paint(art, l);
      put(name, l.label);
      attr(name, 'title', l.label);
      state.set(WORDS[l.word]);
      sw.set(l);
      put(lv, level(l));
      strip.set(l);
    },
  };
}

function homeView() {
  const times = axis();
  const columns = el('div', { class: 'columns' }, el('span'), el('span', null, 'light'), el('span', null, 'color'), times.node);
  const none = el('p', { class: 'empty' }, 'no lights yet, ', el('a', { href: '#/add' }, el('b', null, 'add one')));
  const rows = keyed(el('section', { class: 'sheet' }, columns), homeRow, 1);
  const entries = el('ol', { class: 'log' });
  const quiet = el('p', { class: 'empty' }, 'nothing yet');
  const node = el('div', { class: 'view home' }, rows.node, el('section', { class: 'sheet events' }, el('h2', null, 'event log'), quiet, entries));
  let shown = '';
  return {
    node,
    set() {
      times.tick();
      rows.set(status.lights);
      if (!status.lights.length) rows.node.append(none);
      else none.remove();
      const today = new Date(bridgeNow() * 1000).toDateString();
      const key = today + JSON.stringify(log);
      if (key === shown) return;
      shown = key;
      quiet.hidden = log.length > 0;
      entries.hidden = !log.length;
      entries.replaceChildren(...log.map((e) => {
        const text = el('span', { class: 'cut' + (e.tone === 'plain' ? '' : ' ' + e.tone), title: e.text }, e.text);
        return el('li', null, el('span', { class: 'mono', title: full(e.at) }, when(e.at)), el('span', { class: 'subject cut', title: e.subject }, e.subject),
          text, mono(e.count > 1 ? `\u00d7${e.count}` : ''));
      }));
    },
  };
}

function lightView(first) {
  const mac = first.mac;
  const art = drawing(), name = el('h2', { class: 'cut' }), state = stateSlot();
  const blink = button('blink', () => ask('blink', { mac }));
  const reconnect = button('reconnect', async () => {
    const away = light.word === 'not_heard';
    await ask('reconnect', { mac });
    if (away) notice.say(`looking for ${light.label}`);
  });
  const sw = swatch(), sent = stateSlot(), parts = [pair('hue'), pair('saturation'), pair('brightness'), pair('dmx')];
  const numbers = [pair('since'), pair('heard'), pair('signal, dBm'), pair('drops, 24 h'), pair('up, 24 h')];
  const strip = stripView(), plot = plotView(), times = axis();
  const shares = stateSlot();
  const about = facts(['address', 'firmware', 'power', 'white']);
  let light = first;
  const form = lightForm(() => refresh());
  const save = button('save', async () => {
    const v = form.read();
    await ask('edit', { mac, ...form.changes() });
    form.saved(v);
    notice.say('saved', 'ok');
    refresh();
  }, 'main');
  save.node.type = 'submit'; // so Enter in a field presses it
  form.node.append(save.node);
  const firmware = firmwareForm(mac);
  const remove = holdButton('remove', async () => {
    await ask('remove', { mac });
    notice.say(`${light.label} removed`, 'ok');
    location.hash = '#/';
  }, 'danger');
  const refresh = () => {
    save.can(form.changed() && form.ok() && !updating(),
      !form.ok() ? 'that does not fit in a universe' : updating() ? 'an update is going on' : 'nothing changed');
    const others = form.ok() ? sharing(form.read(), mac) : [];
    shares.set(others.length ? [`shares channels with ${others.map((l) => l.label).join(', ')}`, 'warn'] : ['', '']);
  };
  const node = el('div', { class: 'view' },
    el('section', { class: 'sheet top' }, art.node, el('div', { class: 'who' }, name, state.node), el('div', { class: 'buttons' }, blink.node, reconnect.node)),
    el('section', { class: 'sheet' }, el('div', { class: 'head' }, el('h2', null, 'color'), sent.node), el('div', { class: 'sent' }, sw.node, ...parts.map((p) => p.node))),
    el('section', { class: 'sheet' }, el('h2', null, 'link'), el('div', { class: 'numbers' }, ...numbers.map((n) => n.node)),
      el('div', { class: 'inset' }, strip.node), plot.node, el('div', { class: 'inset' }, times.node)),
    el('section', { class: 'sheet' }, el('div', { class: 'head' }, el('h2', null, 'dmx'), shares.node), form.node),
    firmware.node,
    el('section', { class: 'sheet' }, el('div', { class: 'head' }, el('h2', null, 'light'), remove.node), el('dl', { class: 'facts two' }, ...about.rows)));
  return {
    node,
    changed: () => form.changed() || firmware.changed(),
    set(l) {
      light = l;
      times.tick();
      paint(art, l);
      put(name, l.label);
      attr(name, 'title', l.label);
      state.set(WORDS[l.word]);
      const running = status.phase === 'running', busy = !!updating();
      const its = l.update && l.update.stage === 'sending';
      blink.can(running && l.connected && !its, its ? 'it is being updated' : 'it is not connected');
      reconnect.can(running && !busy, busy ? 'an update is going on' : 'the bridge is not running');
      remove.can(!busy, 'an update is going on');
      firmware.set(l);
      sw.set(l);
      const c = l.color, known = c && !c.untouched;
      sent.set(!known ? ['nothing sent yet', ''] : l.delivered ? ['sent', 'ok'] : l.connected ? ['sending', 'warn'] : ['on reconnect', '']);
      for (let i = 0; i < 3; i++) {
        const p = (c && c.parts[i]) || ['', ''];
        parts[i].set(known ? (p[0] === 'brightness' && !c.level ? 'off' : p[1]) : '-', p[0]);
      }
      parts[3].set(l.dmx.length ? l.dmx.join(' ') : '-');
      numbers[0].set(when(l.since));
      attr(numbers[0].node, 'title', full(l.since));
      numbers[1].set(l.connected ? 'now' : when(l.heard));
      attr(numbers[1].node, 'title', full(l.heard));
      numbers[2].set(l.signal === null ? '-' : minus(l.signal));
      numbers[3].set(l.drops);
      numbers[4].set(l.up === null ? '-' : `${l.up} %`);
      strip.set(l);
      plot.set(l.signals);
      form.give({ name: l.name, universe: l.universe, address: l.address, profile: l.profile });
      refresh();
      const power = l.external_power ? 'mains' : l.battery !== null ? `battery ${l.battery} %` : '-';
      about.set([l.mac, l.firmware || '-', power + (l.temperature !== null ? `, ${minus(l.temperature)} \u00b0C` : ''), `${l.white[0]}-${l.white[1]} K`]);
    },
  };
}

const LOOK_FOR_MS = 10 * 60000;

function addView() {
  const looking = stateSlot();
  const strip = el('div', { class: 'channels' });
  const none = el('p', { class: 'empty' }, 'power it on, keep it near, close the Neewer app');
  let found = [], timer = 0, on = false, current = null;
  const list = keyed(el('div'), (n) => {
    const art = drawing(), name = el('div', { class: 'name cut' }), signal = mono('', 'label');
    const form = lightForm(() => { current = item; channels(); add.can(form.ok(), 'that does not fit in a universe'); });
    const blink = button('blink', () => ask('blink-nearby', { mac: n.mac }));
    const add = button('add', async () => {
      await ask('add', { mac: n.mac, ...form.read() });
      notice.say(`${form.read().name || n.mac} added`, 'ok');
      location.hash = '#/light/' + n.mac;
    }, 'main');
    add.node.type = 'submit'; // so Enter in a field presses it
    form.node.append(el('span', { class: 'buttons' }, blink.node, add.node));
    const item = {
      node: el('div', { class: 'found' }, art.node, el('div', { class: 'who' }, name, signal), form.node),
      form,
      set(n) {
        art.set(n.shape, n.model || n.ble_name, '#efeee9');
        const called = n.model || n.ble_name || n.mac;
        put(name, called);
        attr(name, 'title', `${n.ble_name} ${n.mac}`);
        put(signal, n.signal === null ? '-' : `${minus(n.signal)} dBm`);
      },
    };
    const profile = usualProfile(n);
    form.give({ name: n.model || n.ble_name || '', universe: usualUniverse(), address: freeChannel(usualUniverse(), channelsOf(profile), spoken()), profile });
    return item;
  });
  /** What the other new lights on this page are about to take. */
  const spoken = () => list.items().map((i) => i.form.read()).map((v) => [v.address, channelsOf(v.profile)]);

  /** Which channels are taken, and which the light being added would get. */
  function channels() {
    const item = current && list.items().includes(current) ? current : list.items()[0];
    const want = item && item.form.ok() ? item.form.read() : null;
    const universe = want ? want.universe : usualUniverse();
    const lights = status.lights.filter((l) => l.universe === universe);
    const last = Math.max(30, ...lights.map((l) => l.address + l.channels - 1), want ? want.address + channelsOf(want.profile) - 1 : 0);
    const cells = Math.min(512, Math.ceil(last / 30) * 30);
    put(where, `universe ${universe}`);
    while (strip.childElementCount > cells) strip.lastChild.remove();
    while (strip.childElementCount < cells) strip.append(el('i', null, strip.childElementCount + 1));
    [...strip.children].forEach((cell, i) => {
      const l = lights.find((l) => l.address <= i + 1 && i + 1 < l.address + l.channels);
      const mine = want && want.address <= i + 1 && i + 1 < want.address + channelsOf(want.profile);
      cls(cell, [l ? WORDS[l.word][1] || 'away' : '', mine ? 'new' : ''].filter(Boolean).join(' '));
      attr(cell, 'title', l ? l.label : null);
    });
  }
  const where = label('');
  // Every look has the bridge scan, so nobody looks from a page that is hidden,
  // or that nobody has touched for a while.
  let touchedAt = 0;
  for (const what of ['pointermove', 'pointerdown', 'keydown']) {
    addEventListener(what, () => {
      const idle = Date.now() - touchedAt > LOOK_FOR_MS;
      touchedAt = Date.now();
      if (on && idle) look();
    }, { passive: true });
  }
  document.addEventListener('visibilitychange', () => { if (on) look(); });
  let round = 0;
  async function look() {
    const mine = ++round;
    clearTimeout(timer);
    // Not connected: this page has made way for the login, or a new one.
    if (!on || document.hidden || !node.isConnected) return;
    if (Date.now() - touchedAt > LOOK_FOR_MS) {
      looking.set(['paused', '']);
      return;
    }
    try {
      if (status.phase !== 'running') throw new Error('waiting for the bridge');
      const seen = await ask('nearby');
      if (mine !== round) return;
      found = seen;
      looking.set(['looking', 'ok']);
    } catch (e) {
      if (mine !== round || !node.isConnected) return;
      looking.set([e.message, 'warn']);
    }
    view.set();
    if (on) timer = setTimeout(look, 2000);
  }
  const node = el('div', { class: 'view' }, el('section', { class: 'sheet' },
    el('div', { class: 'head' }, el('h2', null, 'new nearby'), looking.node), el('div', { class: 'head' }, where), strip, list.node));
  const view = {
    node,
    show(shown) {
      if (shown === on) return;
      on = shown;
      touchedAt = Date.now();
      if (on) look();
    },
    set() {
      const mine = new Set(status.lights.map((l) => l.mac));
      list.set(found.filter((n) => !mine.has(n.mac)));
      if (list.items().length) none.remove();
      else list.node.append(none);
      channels();
    },
  };
  looking.set(['looking', 'ok']);
  return view;
}

const most = (values, otherwise) => {
  const counts = new Map();
  for (const v of values) counts.set(v, (counts.get(v) || 0) + 1);
  return [...counts].sort((a, b) => b[1] - a[1]).map(([v]) => v)[0] ?? otherwise;
};
const usualUniverse = () => most(status.lights.map((l) => l.universe), 0);
/** What the other lights use, if this one can do it; else what its model suggests. */
function usualProfile(n) {
  const usual = most(status.lights.map((l) => l.profile));
  const white = ['cct', 'cct_gm'];
  if (usual && (n.color || white.includes(usual))) return usual;
  return n.color ? 'rgb' : n.profile;
}

/** Children of `node` made once per light and kept in order, after the first `skip`. */
function keyed(node, make, skip) {
  const held = new Map();
  skip = skip || 0;
  return {
    node,
    items: () => [...held.values()],
    set(list) {
      for (const [mac, item] of held) {
        if (!list.some((l) => l.mac === mac)) {
          item.node.remove();
          held.delete(mac);
        }
      }
      list.forEach((l, i) => {
        if (!held.has(l.mac)) held.set(l.mac, make(l));
        const item = held.get(l.mac);
        // Only what is out of place is moved, so focus and typing survive.
        if (node.children[skip + i] !== item.node) node.insertBefore(item.node, node.children[skip + i] || null);
        item.set(l);
      });
    },
  };
}

// ---- the page --------------------------------------------------------------

const wordmark = () => el('h1', null, 'neewer', el('i', null, '-'), 'bridge');
let page = null;

function buildPage() {
  const home = homeView(), add = addView();
  const views = keyed(el('main', null, home.node, add.node), lightView, 2);
  const link = (href, dot, text) => {
    const d = el('i', { class: 'dot ' + dot }), name = el('span', { class: 'name cut' }, text), right = mono();
    return { node: el('a', { href }, d, name, right), dot: d, name, right };
  };
  const homeLink = link('#/', 'house', 'home'), addLink = link('#/add', 'plus', 'add light');
  const links = keyed(el('nav', null, homeLink.node, addLink.node), (l) => {
    const a = link('#/light/' + l.mac, '', '');
    return {
      node: a.node,
      set(l) {
        const [word, tone] = WORDS[l.word];
        cls(a.dot, 'dot ' + tone);
        put(a.name, l.label);
        attr(a.node, 'title', `${l.label}: ${word}`);
        put(a.right, l.channels > 1 ? `${l.address}-${l.address + l.channels - 1}` : l.address);
      },
    };
  }, 1);
  const bridge = stateSlot(), bluetooth = stateSlot(), artnet = stateSlot();
  const about = facts(['adapter', 'art-net from', 'resets, 24 h', 'up', 'version']);
  const restart = holdButton('restart bridge', async () => {
    await ask('restart');
    notice.say('restarting', '');
  });
  const reset = holdButton('reset bluetooth', async () => {
    notice.say('resetting bluetooth, every light drops for a moment', '');
    await ask('reset-bluetooth');
    notice.say('bluetooth reset', 'ok');
  }, 'danger');
  const buttons = el('div', { class: 'buttons' }, restart.node, reset.node);
  if (meta.password) {
    buttons.append(button('log out', async () => {
      await ask('logout');
      showLogin();
    }).node);
  }
  const node = el('div', { class: 'app' },
    el('header', { class: 'sheet nav' }, wordmark(), links.node), views.node,
    el('aside', { class: 'sheet side' },
      el('div', { class: 'words' }, label('bridge'), bridge.node, label('bluetooth'), bluetooth.node, label('art-net'), artnet.node),
      el('dl', { class: 'facts' }, ...about.rows), buttons));

  /** Show what the address says; a light that is not there is home. */
  function route() {
    const mac = (location.hash.match(/^#\/light\/(.+)$/) || [])[1];
    const at = mac && status.lights.some((l) => l.mac === mac) ? mac : location.hash === '#/add' ? 'add' : 'home';
    const mark = (n, on) => attr(n, 'aria-current', on ? 'page' : null);
    home.node.classList.toggle('on', at === 'home');
    add.node.classList.toggle('on', at === 'add');
    mark(homeLink.node, at === 'home');
    mark(addLink.node, at === 'add');
    status.lights.forEach((l, i) => {
      views.items().find((v) => v.node === views.node.children[2 + i])?.node.classList.toggle('on', l.mac === at);
      mark(links.node.children[1 + i], l.mac === at);
    });
    add.show(at === 'add');
  }

  return {
    node,
    route,
    changed: () => views.items().some((v) => v.changed()),
    set() {
      const up = status.lights.filter((l) => l.connected).length;
      put(homeLink.right, status.lights.length ? `${up}/${status.lights.length}` : '');
      document.title = status.lights.length ? `${up}/${status.lights.length} neewer-bridge` : 'neewer-bridge';
      links.set(status.lights);
      views.set(status.lights);
      home.set();
      add.set();
      bridge.set(BRIDGE[status.phase]);
      bluetooth.set(BLUETOOTH[status.bluetooth]);
      artnet.set(status.artnet.receiving ? ['receiving', 'ok'] : status.artnet.last ? ['stopped', 'warn'] : ['nothing yet', '']);
      attr(artnet.node, 'title', status.artnet.last ? 'last ' + full(status.artnet.last) : null);
      about.set([status.adapter ? status.adapter.name || status.adapter.id : '-', status.artnet.from.join(', ') || '-', status.resets.length,
        span(bridgeNow() - status.started), status.version]);
      const busy = !!updating();
      restart.can(!busy && ['running', 'failed', 'no_adapter'].includes(status.phase), busy ? 'an update is going on' : 'it is already restarting');
      reset.can(!busy && meta.reset && status.phase === 'running',
        busy ? 'an update is going on' : meta.reset ? 'there is no adapter to reset' : 'only on Linux');
      route();
    },
  };
}

// ---- log in ----------------------------------------------------------------

function showLogin() {
  welcome = false;
  stopFeed();
  page = null;
  status = null;
  notice.last(null);
  const password = el('input', { type: 'password', autocomplete: 'current-password', required: true });
  const go = button('log in', async () => {
    await ask('login', { password: password.value });
    start();
  }, 'main');
  document.title = 'neewer-bridge';
  document.body.classList.remove('lost');
  document.body.replaceChildren(el('div', { class: 'login' }, el('form', { class: 'sheet', onsubmit: (e) => { e.preventDefault(); go.run(); } },
    wordmark(), el('label', { class: 'field' }, 'password', password), go.node)), notice.node);
  password.focus();
}

// ---- the live feed ----------------------------------------------------------

let meta = {};
let source = null;
let heardAt = 0;
let retry = 0;
let openedAt = 0;
/** Whether we are let in, so a feed can be had whenever the page is looked at. */
let welcome = false;

function stopFeed() {
  if (source) source.close();
  source = null;
  clearTimeout(retry);
}

function startFeed() {
  stopFeed();
  openedAt = Date.now();
  heardAt = heardAt || openedAt;
  source = new EventSource('/api/events');
  const on = (name, take) => source.addEventListener(name, (e) => { heardAt = Date.now(); take(JSON.parse(e.data)); });
  on('beat', (now) => {
    clockGap = now - Date.now() / 1000;
    troubles();
  });
  on('log', (l) => { log = l; draw(); });
  on('status', (s) => {
    // The bridge was upgraded under this page: get the page that goes with it.
    if (status && status.version !== s.version && !(page && page.changed())) return location.reload();
    status = s;
    draw();
  });
  source.onerror = () => {
    troubles();
    // Refused rather than cut off: find out why.
    if (source && source.readyState === EventSource.CLOSED) {
      stopFeed();
      retry = setTimeout(start, 2000);
    }
  };
}

function draw() {
  if (!status) return;
  if (!page) {
    page = buildPage();
    document.body.replaceChildren(page.node, notice.node);
  }
  page.set();
  troubles();
}

/** What is wrong with the whole thing, if anything. */
function troubles() {
  if (!page || !status) return;
  const lost = !document.hidden && Date.now() - heardAt > 10000;
  document.body.classList.toggle('lost', lost);
  if (lost) notice.last(`no connection to the bridge since ${clock(new Date(heardAt))}`, 'bad');
  else if (status.phase === 'no_adapter') notice.last('no Bluetooth adapter, waiting for one', 'bad');
  else if (status.phase === 'failed') notice.last(`the bridge failed and is trying again: ${status.problem}`, 'bad');
  else notice.last(null);
}

setInterval(() => {
  if (!page) return;
  troubles();
  // A feed can die without a word (a laptop that slept): start another.
  if (source && Date.now() - Math.max(heardAt, openedAt) > 10000) startFeed();
}, 1000);
// A page nobody is looking at lets go of its feed: a browser opens only six
// connections to one place, and a seventh tab would wait for ever.
document.addEventListener('visibilitychange', () => {
  if (!welcome) return;
  if (document.hidden) {
    stopFeed();
    document.title = 'neewer-bridge';
  } else {
    heardAt = Date.now();
    startFeed();
  }
});
addEventListener('hashchange', () => { if (page) { page.route(); scrollTo(0, 0); } });
// Ages and the time axis move on by themselves.
setInterval(() => { if (page) page.set(); }, 30000);

/** Find out whether we may come in, then follow the feed. */
async function start() {
  try {
    const r = await fetch('/api/meta');
    if (r.status === 401) return showLogin();
    const answer = await r.json();
    if (!r.ok) throw new Error(answer.error);
    meta = answer;
    profiles = meta.profiles;
    if (!page) document.body.replaceChildren(notice.node);
    notice.last(null);
    welcome = true;
    if (!document.hidden) startFeed();
  } catch (e) {
    if (!page) {
      document.body.replaceChildren(notice.node);
      notice.last(e instanceof TypeError ? 'no connection to the bridge' : e.message, 'bad');
    }
    clearTimeout(retry);
    retry = setTimeout(start, 3000);
  }
}
start();
