// Runs in the page, after the program has started: does each step to the
// page, and after each writes down what is on it — every element with its
// attributes, what it shows as a form control, and where it is. The result
// goes into a `pre` with the id `results` as JSON, which `run.py` reads from the dumped
// DOM and compares between the JavaScript and the wasm-gc page.
(function () {
  'use strict';
  const HTML = 'http://www.w3.org/1999/xhtml';
  const wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

  function describe(node, depth, out) {
    const pad = '  '.repeat(depth);
    if (node.nodeType === 3) { out.push(pad + JSON.stringify(node.textContent)); return; }
    if (node.nodeType !== 1 || node.tagName === 'SCRIPT' || node.id === 'results') return;
    let line = pad + '<' + node.localName + (node.namespaceURI === HTML ? '' : ' ns=' + node.namespaceURI);
    const attributes = Array.prototype.map.call(node.attributes, (a) => a.name === 'style' || ((a.name === 'id' || a.name === 'class') && a.value === '') ? null : a.name + '=' + JSON.stringify(a.value)).filter(Boolean).sort();
    if (attributes.length) line += ' ' + attributes.join(' ');
    if (node.style && node.style.cssText) line += ' style=' + JSON.stringify(node.style.cssText);
    if ('value' in node && typeof node.value === 'string' && /^(input|textarea|select)$/.test(node.localName)) line += ' .value=' + JSON.stringify(node.value);
    if (node.localName === 'input') line += ' .checked=' + node.checked;
    if ('disabled' in node && node.disabled) line += ' .disabled';
    if (node.localName === 'option') line += ' .selected=' + node.selected;
    if (node === document.activeElement && node !== document.body) line += ' :focus';
    const r = node.getBoundingClientRect();
    line += ' @' + [r.x, r.y, r.width, r.height].map((n) => Math.round(n * 10) / 10).join(',');
    if (node.localName === 'style') { out.push(line + ' text#' + node.textContent.length); return; }
    out.push(line);
    for (let child = node.firstChild; child; child = child.nextSibling) describe(child, depth + 1, out);
  }
  function snapshot() {
    const out = [];
    describe(document.body, 0, out);
    return out;
  }

  function find(selector) {
    const found = document.querySelector(selector);
    if (!found) throw new Error('nothing matches ' + selector);
    return found;
  }
  // The form control a step means: the element itself, or the one in it.
  function control(selector) {
    const found = find(selector);
    return /^(input|textarea|select)$/.test(found.localName) ? found : (found.querySelector('input, textarea, select') || found);
  }
  function perform(step) {
    const [what, selector, value] = step;
    if (what === 'click') find(selector).click();
    else if (what === 'focus') control(selector).focus();
    else if (what === 'type') {
      const el = control(selector);
      el.focus();
      el.value = value;
      el.dispatchEvent(new InputEvent('input', { bubbles: true, data: value, inputType: 'insertText' }));
    } else if (what === 'change') {
      const el = control(selector);
      el.value = value;
      el.dispatchEvent(new Event('input', { bubbles: true }));
      el.dispatchEvent(new Event('change', { bubbles: true }));
    } else if (what === 'key' || what === 'keydown') {
      const el = control(selector);
      const shift = value.startsWith('shift+');
      const key = shift ? value.slice(6) : value;
      el.dispatchEvent(new KeyboardEvent(what === 'key' ? 'keyup' : 'keydown', { key, code: key, shiftKey: shift, bubbles: true, cancelable: true }));
    } else if (what === 'scroll') find(selector).scrollTop = value;
    else if (what === 'mousedown') find(selector).dispatchEvent(new MouseEvent('mousedown', { clientX: value[0], clientY: value[1], bubbles: true }));
    else if (what === 'wait') { /* only the pause after every step */ }
    else throw new Error('no such step: ' + what);
  }

  window.runHarness = async function (steps) {
    const results = { snapshots: [], errors: [] };
    window.addEventListener('error', (event) => results.errors.push(String(event.message)));
    window.addEventListener('unhandledrejection', (event) => results.errors.push(String(event.reason)));
    await wait(100);
    results.snapshots.push(snapshot());
    for (const step of steps) {
      try { perform(step); } catch (error) { results.errors.push(step.join(' ') + ': ' + error.message); }
      await wait(window.harnessPause || 60);
      results.snapshots.push(snapshot());
    }
    const pre = document.createElement('pre');
    pre.id = 'results';
    pre.textContent = JSON.stringify(results);
    document.body.appendChild(pre);
  };
})();
