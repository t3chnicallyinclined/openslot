// openslot booking page. No framework, no build step, no external requests.
(() => {
  'use strict';

  const root = document.getElementById('app');
  const state = {
    cfg: null,
    starts: [],        // every open slot, RFC 3339 UTC
    zone: '',          // the zone times are shown in
    visitorZone: '',   // the visitor's own zone (sent with the booking)
    hostZone: '',
    month: '',         // YYYY-MM
    day: '',           // YYYY-MM-DD in the shown zone
    picked: '',        // chosen slot start
    ref: '',           // the address's ?ref=, when it is plausible; passed on with the booking, never shown
    host: null,        // the card of the address's ?host=, when the server knows that host
  };

  // ---- small helpers -------------------------------------------------------------------------
  function h(tag, attrs, ...kids) {
    const el = document.createElement(tag);
    for (const [k, v] of Object.entries(attrs || {})) {
      if (v === false || v == null) continue;
      if (k === 'class') el.className = v;
      else if (k.startsWith('on')) el.addEventListener(k.slice(2), v);
      else if (v === true) el.setAttribute(k, '');
      else el.setAttribute(k, v);
    }
    for (const kid of kids.flat()) {
      if (kid == null || kid === false) continue;
      el.append(kid.nodeType ? kid : document.createTextNode(String(kid)));
    }
    return el;
  }

  function show(...nodes) {
    root.replaceChildren(...nodes);
    const t = root.querySelector('[data-focus]');
    if (t) t.focus({ preventScroll: false });
  }

  function validZone(z) {
    try { new Intl.DateTimeFormat('en', { timeZone: z }); return true; } catch { return false; }
  }

  const fmt = (opts, zone) => new Intl.DateTimeFormat(undefined, { timeZone: zone, ...opts });
  const timeOf = (iso) => fmt({ hour: 'numeric', minute: '2-digit' }, state.zone).format(new Date(iso));
  const longOf = (iso) => fmt({ weekday: 'long', month: 'long', day: 'numeric', hour: 'numeric', minute: '2-digit' }, state.zone).format(new Date(iso));
  const dayKey = (iso) => {
    const p = Object.fromEntries(fmt({ year: 'numeric', month: '2-digit', day: '2-digit' }, state.zone).formatToParts(new Date(iso)).map((x) => [x.type, x.value]));
    return `${p.year}-${p.month}-${p.day}`;
  };

  async function api(path, options) {
    try {
      const res = await fetch(path, options);
      let data = {};
      try { data = await res.json(); } catch { /* not JSON */ }
      return { status: res.status, data };
    } catch {
      return { status: 0, data: { message: 'The server could not be reached. Please try again.' } };
    }
  }

  const post = (path, body) => api(path, { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(body) });

  // ---- icons (drawn with DOM calls: the page allows no inline markup from strings) -------------
  const ICONS = {
    clock: ['M12 7v5l3 2', 'M12 21a9 9 0 1 0 0-18 9 9 0 0 0 0 18z'],
    user: ['M12 12a4 4 0 1 0 0-8 4 4 0 0 0 0 8z', 'M4 20c1.2-3.4 4.3-5 8-5s6.800 1.600 8 5'],
    video: ['M3.500 7.500h10a1.500 1.500 0 0 1 1.500 1.500v6a1.500 1.500 0 0 1-1.500 1.500h-10A1.500 1.500 0 0 1 2 15V9a1.500 1.500 0 0 1 1.500-1.500z', 'M15 11l6-3.500v9L15 13'],
    phone: ['M6.500 3.500h3l1.500 4-2 1.500a11 11 0 0 0 5 5l1.500-2 4 1.500v3a2 2 0 0 1-2.200 2A16 16 0 0 1 4.500 5.700a2 2 0 0 1 2-2.200z'],
    globe: ['M12 21a9 9 0 1 0 0-18 9 9 0 0 0 0 18z', 'M3 12h18', 'M12 3c2.500 2.600 3.800 5.600 3.800 9s-1.300 6.400-3.800 9c-2.500-2.600-3.800-5.600-3.800-9S9.500 5.600 12 3z'],
    left: ['M14.500 6l-6 6 6 6'],
    right: ['M9.500 6l6 6-6 6'],
  };

  function icon(name, size) {
    const ns = 'http://www.w3.org/2000/svg';
    const svg = document.createElementNS(ns, 'svg');
    svg.setAttribute('viewBox', '0 0 24 24');
    svg.setAttribute('width', String(size || 18));
    svg.setAttribute('height', String(size || 18));
    svg.setAttribute('aria-hidden', 'true');
    svg.setAttribute('class', 'ico');
    for (const d of ICONS[name]) {
      const p = document.createElementNS(ns, 'path');
      p.setAttribute('d', d);
      p.setAttribute('fill', 'none');
      p.setAttribute('stroke', 'currentColor');
      p.setAttribute('stroke-width', '1.7');
      p.setAttribute('stroke-linecap', 'round');
      p.setAttribute('stroke-linejoin', 'round');
      svg.append(p);
    }
    return svg;
  }

  const zoneName = (z) => z.replace(/_/g, ' ');

  // ---- shared pieces -------------------------------------------------------------------------
  // The host's picture, round: their photo, or their initials when they have none.
  function avatar(host) {
    if (host.photo_url) {
      // the file is always served from this site, whatever address the server calls itself
      let src = '';
      try { src = new URL(host.photo_url, location.origin).pathname; } catch { /* no picture */ }
      if (src.startsWith('/photos/')) return h('img', { class: 'avatar', src, alt: '', width: '96', height: '96' });
    }
    const initials = host.name.split(/\s+/).filter(Boolean).slice(0, 2).map((w) => Array.from(w)[0].toUpperCase()).join('');
    return h('div', { class: 'avatar initials', 'aria-hidden': 'true' }, initials);
  }

  // The left panel: who the call is with and what it is.
  function about() {
    const c = state.cfg;
    const host = state.host;
    const modes = c.modes.length > 1 ? 'Video or phone call' : (c.modes[0] === 'video' ? 'Video call' : 'Phone call');
    const row = (name, text) => h('li', {}, icon(name), h('span', {}, text));
    const facts = h('ul', { class: 'facts' },
      row('clock', `${c.minutes} minutes`),
      !host && c.host && c.host !== c.business ? row('user', `With ${c.host}`) : null,
      row(c.modes[0] === 'phone' ? 'phone' : 'video', modes),
      state.picked ? null : row('globe', zoneName(state.zone)));
    const logo = c.logo ? h('img', { class: 'logo', src: c.logo, alt: '' }) : null;
    if (host) {
      return h('aside', { class: 'about has-host' },
        logo,
        h('div', { class: 'who' },
          avatar(host),
          h('div', { class: 'who-text' },
            h('p', { class: 'biz' }, c.business),
            h('h1', {}, `Book a call with ${host.name}`),
            host.title ? h('p', { class: 'role' }, host.title) : null)),
        host.intro ? h('p', { class: 'intro' }, host.intro) : null,
        facts);
    }
    return h('aside', { class: 'about' },
      logo,
      h('p', { class: 'biz' }, c.business),
      h('h1', {}, c.event),
      facts);
  }

  function card(_sub, ...body) {
    const c = state.cfg;
    const credit = c.credit === false ? null : h('p', { class: 'credit' },
      h('a', { href: 'https://github.com/t3chnicallyinclined/openslot', target: '_blank', rel: 'noopener noreferrer' }, 'Runs on openslot'));
    return h('div', {},
      h('section', { class: 'card', 'aria-label': c.business }, about(), h('div', { class: 'body' }, ...body)),
      credit);
  }

  function setupNotice() {
    const local = ['localhost', '127.0.0.1', '[::1]'].includes(location.hostname);
    if (state.cfg.email || !local) return null;
    return h('p', { class: 'notice' }, 'Setup: email is not configured. Bookings are saved, but nobody is emailed. See the README, "Turn on email".');
  }

  // ---- booking: pick a day and time ----------------------------------------------------------
  function groupByDay() {
    const days = new Map();
    for (const s of state.starts) {
      const k = dayKey(s);
      if (!days.has(k)) days.set(k, []);
      days.get(k).push(s);
    }
    return days;
  }

  function monthLabel(ym) {
    const [y, m] = ym.split('-').map(Number);
    return new Intl.DateTimeFormat(undefined, { month: 'long', year: 'numeric', timeZone: 'UTC' }).format(new Date(Date.UTC(y, m - 1, 1)));
  }

  function shiftMonth(ym, by) {
    const [y, m] = ym.split('-').map(Number);
    const d = new Date(Date.UTC(y, m - 1 + by, 1));
    return `${d.getUTCFullYear()}-${String(d.getUTCMonth() + 1).padStart(2, '0')}`;
  }

  function pickerView(message) {
    const days = groupByDay();
    const keys = [...days.keys()].sort();
    if (!keys.length) {
      show(card(null, setupNotice(), message ? h('p', { class: 'error', role: 'alert' }, message) : null,
        h('p', { class: 'empty' }, 'There are no open times right now. Please check back later.')));
      return;
    }
    if (!state.month || state.month < keys[0].slice(0, 7) || state.month > keys[keys.length - 1].slice(0, 7)) state.month = keys[0].slice(0, 7);
    const first = keys[0].slice(0, 7), last = keys[keys.length - 1].slice(0, 7);

    const [y, m] = state.month.split('-').map(Number);
    if (!days.has(state.day) || !state.day.startsWith(state.month)) state.day = keys.find((k) => k.startsWith(state.month)) || '';
    const lead = (new Date(Date.UTC(y, m - 1, 1)).getUTCDay() + 6) % 7; // Monday first
    const count = new Date(Date.UTC(y, m, 0)).getUTCDate();
    const dow = [...Array(7).keys()].map((i) => new Intl.DateTimeFormat(undefined, { weekday: 'short', timeZone: 'UTC' }).format(new Date(Date.UTC(2024, 0, 1 + i))));
    const cells = [...dow.map((d) => h('div', { class: 'dow', 'aria-hidden': 'true' }, d))];
    for (let i = 0; i < lead; i++) cells.push(h('div', { class: 'day blank' }));
    for (let d = 1; d <= count; d++) {
      const key = `${state.month}-${String(d).padStart(2, '0')}`;
      const open = days.has(key);
      const label = new Intl.DateTimeFormat(undefined, { weekday: 'long', month: 'long', day: 'numeric', timeZone: 'UTC' }).format(new Date(Date.UTC(y, m - 1, d)));
      cells.push(open
        ? h('button', { type: 'button', class: 'day open' + (key === state.day ? ' picked' : ''), 'aria-pressed': String(key === state.day), 'aria-label': `${label}, ${days.get(key).length} times`, onclick: () => { state.day = key; pickerView(); document.getElementById('times').focus(); } }, String(d))
        : h('div', { class: 'day', 'aria-hidden': 'true' }, String(d)));
    }

    const monthbar = h('div', { class: 'monthbar' },
      h('button', { type: 'button', class: 'icon', 'aria-label': 'Previous month', disabled: state.month <= first, onclick: () => { state.month = shiftMonth(state.month, -1); pickerView(); } }, icon('left')),
      h('strong', { 'aria-live': 'polite' }, monthLabel(state.month)),
      h('button', { type: 'button', class: 'icon', 'aria-label': 'Next month', disabled: state.month >= last, onclick: () => { state.month = shiftMonth(state.month, 1); pickerView(); } }, icon('right')));

    const times = h('div', { class: 'times', id: 'times', tabindex: '-1', role: 'group', 'aria-label': 'Available times' });
    if (state.day) {
      const when = new Intl.DateTimeFormat(undefined, { weekday: 'long', month: 'long', day: 'numeric', timeZone: 'UTC' }).format(new Date(state.day + 'T00:00:00Z'));
      times.append(h('h3', {}, when));
      const list = h('div', { class: 'time-list' });
      for (const s of days.get(state.day)) {
        list.append(h('button', { type: 'button', class: 'time', onclick: () => { state.picked = s; formView(); } }, timeOf(s)));
      }
      times.append(list);
    } else {
      times.append(h('p', { class: 'empty' }, 'Pick a highlighted day to see the times.'));
    }

    const other = state.zone === state.hostZone ? state.visitorZone : state.hostZone;
    const tz = h('p', { class: 'tzline' },
      `Times shown in ${zoneName(state.zone)}. `,
      other && other !== state.zone ? h('button', { type: 'button', class: 'link', onclick: () => { state.zone = other; state.day = ''; state.month = ''; pickerView(); } },
        other === state.hostZone ? `Show ${state.host ? state.host.name : state.cfg.host}'s time (${zoneName(state.hostZone)})` : 'Show my time zone') : null);

    show(card(null,
      setupNotice(),
      message ? h('p', { class: 'error', role: 'alert' }, message) : null,
      h('div', { class: 'picker' }, h('div', {}, h('h2', {}, 'Pick a day'), monthbar, h('div', { class: 'grid', role: 'group', 'aria-label': 'Days' }, cells)), h('div', {}, h('h2', {}, 'Pick a time'), times)),
      tz));
  }

  // ---- booking: the short form ---------------------------------------------------------------
  function formView(error, values) {
    const c = state.cfg;
    const v = values || {};
    const modes = c.modes;
    let mode = v.mode || modes[0];
    const phoneWrap = h('div', { class: 'field', hidden: mode !== 'phone' },
      h('label', { for: 'phone' }, 'Phone number'),
      h('input', { type: 'tel', id: 'phone', name: 'phone', autocomplete: 'tel', value: v.phone || '', maxlength: '40' }));
    const setMode = (m) => { mode = m; phoneWrap.hidden = m !== 'phone'; const p = phoneWrap.querySelector('input'); p.required = m === 'phone'; };
    const choice = (m, text) => h('label', { class: 'choice' },
      h('input', { type: 'radio', name: 'mode', value: m, checked: mode === m, required: modes.length > 1 ? true : false, onchange: () => setMode(m) }),
      h('span', {}, text));

    const err = h('p', { class: 'error', role: 'alert', hidden: !error }, error || '');
    err.setAttribute('tabindex', '-1');
    const submit = h('button', { type: 'submit', class: 'btn' }, 'Confirm booking');

    const form = h('form', { novalidate: false, onsubmit: async (e) => {
      e.preventDefault();
      err.hidden = true;
      const fd = new FormData(form);
      submit.disabled = true; submit.textContent = 'Booking';
      const body = {
        start: state.picked,
        name: fd.get('name') || '',
        email: fd.get('email') || '',
        mode: modes.length === 1 ? modes[0] : (fd.get('mode') || ''),
        phone: fd.get('phone') || '',
        note: fd.get('note') || '',
        zone: state.visitorZone,
        website: fd.get('website') || '',
      };
      if (state.ref) body.ref = state.ref;
      if (state.host) body.host = state.host.key;
      const { status, data } = await post('/api/book', body);
      if (status === 200 && data.ok) { doneView(data); return; }
      submit.disabled = false; submit.textContent = 'Confirm booking';
      if (status === 409) {
        await loadSlots();
        state.picked = '';
        pickerView((data.message || 'That time is no longer available.') + ' Here are the times that are open now.');
        return;
      }
      err.textContent = data.message || 'Something went wrong. Please try again.';
      err.hidden = false;
      err.focus();
    } },
      h('div', { class: 'field' }, h('label', { for: 'name' }, 'Your name'),
        h('input', { type: 'text', id: 'name', name: 'name', autocomplete: 'name', required: true, maxlength: '120', value: v.name || '', 'data-focus': true })),
      h('div', { class: 'field' }, h('label', { for: 'email' }, 'Email'),
        h('input', { type: 'email', id: 'email', name: 'email', autocomplete: 'email', required: true, maxlength: '200', value: v.email || '' })),
      modes.length > 1 ? h('fieldset', {}, h('legend', {}, 'How would you like to meet?'),
        h('div', { class: 'choices' }, modes.includes('video') ? choice('video', 'Video call') : null, modes.includes('phone') ? choice('phone', 'Phone call') : null)) : null,
      phoneWrap,
      h('div', { class: 'field' }, h('label', { for: 'note' }, 'Anything to share? ', h('span', { class: 'hint' }, '(optional)')),
        h('textarea', { id: 'note', name: 'note', maxlength: '1000' }, v.note || '')),
      h('div', { class: 'trap', 'aria-hidden': 'true' }, h('label', { for: 'website' }, 'Leave this empty'),
        h('input', { type: 'text', id: 'website', name: 'website', tabindex: '-1', autocomplete: 'off' })),
      h('div', { class: 'actions' }, submit));
    setMode(mode);

    show(card(null,
      h('div', { class: 'summary' }, h('div', {}, h('b', {}, longOf(state.picked)), h('span', {}, `${c.minutes} minutes, ${zoneName(state.zone)}`)),
        h('button', { type: 'button', class: 'link', onclick: () => { state.picked = ''; pickerView(); } }, 'Change time')),
      err, form));
  }

  // ---- booking: done -------------------------------------------------------------------------
  function tickIcon() {
    const ns = 'http://www.w3.org/2000/svg';
    const svg = document.createElementNS(ns, 'svg');
    svg.setAttribute('viewBox', '0 0 24 24'); svg.setAttribute('width', '28'); svg.setAttribute('height', '28'); svg.setAttribute('aria-hidden', 'true');
    const p = document.createElementNS(ns, 'path');
    p.setAttribute('d', 'M5 12.5l4.5 4.5L19 7.5'); p.setAttribute('fill', 'none'); p.setAttribute('stroke', 'currentColor'); p.setAttribute('stroke-width', '2.4'); p.setAttribute('stroke-linecap', 'round'); p.setAttribute('stroke-linejoin', 'round');
    svg.append(p);
    return svg;
  }

  function doneView(data) {
    show(card('You are booked',
      h('div', { class: 'done' },
        h('div', { class: 'tick' }, tickIcon()),
        h('h2', { tabindex: '-1', 'data-focus': true }, 'You are booked'),
        h('p', { class: 'when' }, data.when),
        h('p', {}, data.how),
        data.email
          ? h('p', { class: 'hint' }, 'A confirmation with a calendar invite is on its way to your email. It has a link to cancel or pick another time.')
          : h('p', { class: 'hint' }, 'This site is not set up to send email, so no confirmation was sent. Keep this page or write the time down.'))));
  }

  // ---- cancel --------------------------------------------------------------------------------
  async function cancelView(token) {
    const c = state.cfg;
    const { status, data } = await post('/api/cancel', { token });
    if (status !== 200) {
      show(card('Cancel a call', h('div', { class: 'done' },
        h('h2', { tabindex: '-1', 'data-focus': true }, 'Nothing to cancel'),
        h('p', {}, data.message || 'This link does not match an upcoming call.'),
        h('p', {}, h('button', { type: 'button', class: 'btn', onclick: () => { location.href = location.pathname; } }, 'Pick a time')))));
      return;
    }
    const err = h('p', { class: 'error', role: 'alert', hidden: true });
    const go = h('button', { type: 'button', class: 'btn danger' }, 'Cancel this call');
    go.addEventListener('click', async () => {
      go.disabled = true; err.hidden = true;
      const r = await post('/api/cancel', { token, confirm: true });
      if (r.status === 200 && r.data.ok) {
        show(card('Cancelled', h('div', { class: 'done' },
          h('h2', { tabindex: '-1', 'data-focus': true }, 'Your call is cancelled'),
          h('p', {}, r.data.when),
          h('p', { class: 'hint' }, c.email ? 'The slot is open again, and you will get an email to confirm.' : 'The slot is open again.'),
          h('p', {}, h('button', { type: 'button', class: 'btn', onclick: () => { location.href = location.pathname; } }, 'Pick another time')))));
      } else {
        go.disabled = false;
        err.textContent = r.data.message || 'Could not cancel. Please try again.';
        err.hidden = false;
      }
    });
    show(card('Cancel a call', h('div', { class: 'done' },
      h('h2', { tabindex: '-1', 'data-focus': true }, 'Cancel this call?'),
      h('p', {}, `Your ${c.event} with ${c.host}`),
      h('p', { class: 'when' }, data.when),
      err,
      h('div', { class: 'actions' }, go, h('a', { class: 'btn quiet', href: location.pathname }, 'Keep it')))));
  }

  // ---- start ---------------------------------------------------------------------------------
  async function loadSlots() {
    const { status, data } = await api('/api/slots', { cache: 'no-store' });
    if (status === 200) state.starts = (data.days || []).flatMap((d) => d.slots.map((s) => s.start));
    return status;
  }

  async function start() {
    const cfg = await api('/api/config', { cache: 'no-store' });
    if (cfg.status !== 200) {
      show(h('p', { class: 'loading' }, 'The booking page could not load. Please try again in a moment.'));
      return;
    }
    state.cfg = cfg.data;
    state.hostZone = cfg.data.tz;
    let browser = '';
    try { browser = Intl.DateTimeFormat().resolvedOptions().timeZone || ''; } catch { /* keep empty */ }
    state.visitorZone = validZone(browser) ? browser : cfg.data.tz;
    state.zone = state.visitorZone;
    document.title = `${cfg.data.event} with ${cfg.data.host}`;

    // 1 to 200 of letters, digits and . _ : ~ - ; anything else is ignored (the server checks again)
    const ref = new URLSearchParams(location.search).get('ref');
    if (ref && /^[A-Za-z0-9._:~-]{1,200}$/.test(ref)) state.ref = ref;

    // a person's own link: their card, if the server has them; otherwise the ordinary page
    const hostKey = new URLSearchParams(location.search).get('host');
    if (hostKey && /^[a-z0-9-]{1,40}$/.test(hostKey)) {
      const found = await api(`/api/hosts/${hostKey}`, { cache: 'no-store' });
      if (found.status === 200 && found.data && found.data.key === hostKey && found.data.name) {
        state.host = found.data;
        document.title = `Book a call with ${found.data.name}`;
      }
    }

    const token = new URLSearchParams(location.search).get('cancel');
    if (token) {
      // the secret does not stay in the address bar, history or a shared screenshot
      try { history.replaceState(null, '', location.pathname); } catch { /* keep the page working */ }
      await cancelView(token);
      return;
    }
    const status = await loadSlots();
    if (status === 429) { show(card(null, h('p', { class: 'error', role: 'alert' }, 'Too many requests. Please wait a moment and reload.'))); return; }
    pickerView(status === 200 ? '' : 'Times could not be loaded. Please reload.');
  }

  start();
})();
