// Runs in every document of a test's browser, after rrweb's recorder, in a
// world of its own: the page's scripts see none of it, and its clock is not
// the one a test may have replaced in the page.
(() => {
  if (globalThis.__encoreRecording) return;
  globalThis.__encoreRecording = true;

  const text = (s, max) => {
    s = String(s ?? '').replace(/\s+/g, ' ').trim();
    return s.length > max ? s.slice(0, max - 1) + '…' : s;
  };

  // What the element is, for a person to read: its role or tag, and the
  // name a user would know it by.
  const describe = el => {
    if (!el || el.nodeType !== 1) return null;
    const tag = el.tagName.toLowerCase();
    const type = (el.getAttribute('type') || '').toLowerCase();
    const role =
      el.getAttribute('role') ||
      (tag === 'a' && el.hasAttribute('href')
        ? 'link'
        : tag === 'button' || (tag === 'input' && ['button', 'submit', 'reset'].includes(type))
          ? 'button'
          : tag === 'input' && type === 'checkbox'
            ? 'checkbox'
            : tag === 'input' && type === 'radio'
              ? 'radio'
              : tag === 'select'
                ? 'combobox'
                : tag === 'textarea' || tag === 'input'
                  ? 'textbox'
                  : '');
    let name = el.getAttribute('aria-label') || '';
    if (!name && el.labels && el.labels.length) name = el.labels[0].textContent;
    if (!name && (tag === 'input' || tag === 'textarea'))
      name = el.getAttribute('placeholder') || el.getAttribute('name') || '';
    if (!name && tag === 'input' && ['button', 'submit', 'reset'].includes(type)) name = el.value;
    if (!name && tag === 'img') name = el.getAttribute('alt') || '';
    if (!name) name = el.getAttribute('title') || '';
    if (!name && tag !== 'html' && tag !== 'body') name = el.textContent;
    let node = -1;
    try {
      node = globalThis.rrwebRecord.record.mirror.getId(el);
    } catch {}
    return {
      tag,
      role,
      name: text(name, 60),
      id: el.id || '',
      testid: el.getAttribute('data-testid') || el.getAttribute('data-test') || '',
      secret: tag === 'input' && type === 'password',
      node,
    };
  };

  // The nearest thing a user would say they clicked: the button, not the
  // icon inside it.
  const actionable = el => {
    for (let at = el, depth = 0; at && depth < 6; at = at.parentElement, depth++) {
      const tag = at.tagName.toLowerCase();
      if (['a', 'button', 'input', 'select', 'textarea', 'label', 'summary'].includes(tag)) return at;
      if (at.hasAttribute('role') || at.hasAttribute('onclick')) return at;
    }
    return el;
  };

  globalThis.__encoreAt = (x, y) => {
    try {
      const el = document.elementFromPoint(x, y);
      return JSON.stringify(describe(el && actionable(el)));
    } catch {
      return 'null';
    }
  };
  globalThis.__encoreFocused = () => {
    try {
      let el = document.activeElement;
      while (el && el.shadowRoot && el.shadowRoot.activeElement) el = el.shadowRoot.activeElement;
      return JSON.stringify(describe(el));
    } catch {
      return 'null';
    }
  };

  // The top document records the page, and the frames of its own origin in
  // it. A frame of another origin is a document this cannot read from the
  // page it is in: it is left blank in the recording.
  let top = false;
  try {
    top = globalThis === globalThis.top;
  } catch {}
  if (!top || typeof globalThis.__encoreEmit !== 'function' || !globalThis.rrwebRecord) return;

  try {
    globalThis.rrwebRecord.record({
      emit: event => {
        try {
          globalThis.__encoreEmit(JSON.stringify(event));
        } catch {}
      },
      // Pictures and fonts are served by the app under test, which is gone
      // by the time a recording is watched: taken into the recording.
      inlineImages: true,
      collectFonts: true,
      inlineStylesheet: true,
      maskInputOptions: {password: true},
      sampling: {mousemove: 50, scroll: 100, input: 'last'},
    });
  } catch (err) {
    try {
      globalThis.__encoreEmit(JSON.stringify({encoreError: String(err)}));
    } catch {}
  }
})();
