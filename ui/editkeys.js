// The line-editing keys of a terminal (readline's emacs mode) in the text fields of the app's own pages.
// Included by a page; nothing to call. Keys that move in a list or accept/cancel are re-sent as the plain
// key (Ctrl+N -> ArrowDown, ...), so the page only has to know the plain ones.
(() => {
  let killed = "";                                   // what Ctrl+K/U/W and Alt+D/Backspace removed last, for Ctrl+Y
  const isWord = (c) => /[\p{L}\p{N}_]/u.test(c);
  // start of the word before i / end of the word after i; `space`: words are split by blanks only (Ctrl+W)
  const back = (v, i, space) => {
    const w = space ? (c) => c !== " " : isWord;
    while (i > 0 && !w(v[i - 1])) i--;
    while (i > 0 && w(v[i - 1])) i--;
    return i;
  };
  const fwd = (v, i) => {
    while (i < v.length && !isWord(v[i])) i++;
    while (i < v.length && isWord(v[i])) i++;
    return i;
  };
  const plain = { n: "ArrowDown", p: "ArrowUp", j: "Enter", m: "Enter", g: "Escape", "[": "Escape" };

  window.addEventListener("keydown", (e) => {
    const t = e.target;
    if (!e.isTrusted || e.isComposing || e.shiftKey || e.metaKey || e.ctrlKey === e.altKey) return;
    if (!(t instanceof HTMLInputElement) || t.selectionStart === null) return;
    const k = e.key.length === 1 ? e.key.toLowerCase() : e.key;
    const v = t.value, s = t.selectionStart, n = t.selectionEnd;
    const done = () => { e.preventDefault(); e.stopImmediatePropagation(); };
    const move = (i) => { done(); t.setSelectionRange(i, i); };
    // remove v[a..b); `keep` puts it where Ctrl+Y finds it
    const cut = (a, b, keep) => {
      done();
      if (a === b) return;
      if (keep) killed = v.slice(a, b);
      t.value = v.slice(0, a) + v.slice(b);
      t.setSelectionRange(a, a);
      t.dispatchEvent(new Event("input", { bubbles: true }));
    };
    const send = (key) => { done(); t.dispatchEvent(new KeyboardEvent("keydown", { key, bubbles: true, cancelable: true })); };

    if (e.ctrlKey) {
      if (plain[k]) send(plain[k]);
      else if (k === "c") { if (s === n) send("Escape"); }           // with a selection: copy, as usual
      else if (k === "a") move(0);
      else if (k === "e") move(v.length);
      else if (k === "b") move(Math.max(0, s - 1));
      else if (k === "f") move(Math.min(v.length, n + 1));
      else if (k === "h") cut(s === n ? Math.max(0, s - 1) : s, n);
      else if (k === "d") { if (!v) send("Escape"); else cut(s, s === n ? Math.min(v.length, n + 1) : n); }
      else if (k === "w") cut(back(v, s, true), n, true);
      else if (k === "u") cut(0, n, true);
      else if (k === "k") cut(s, v.length, true);
      else if (k === "y") {
        done();
        if (!killed) return;
        t.value = v.slice(0, s) + killed + v.slice(n);
        t.setSelectionRange(s + killed.length, s + killed.length);
        t.dispatchEvent(new Event("input", { bubbles: true }));
      }
      else if (k === "t") {
        done();
        const i = Math.max(1, Math.min(s, v.length - 1));              // at the end: the last two
        if (v.length < 2) return;
        t.value = v.slice(0, i - 1) + v[i] + v[i - 1] + v.slice(i + 1);
        t.setSelectionRange(i + 1, i + 1);
        t.dispatchEvent(new Event("input", { bubbles: true }));
      }
    } else {                                                           // Alt
      if (k === "b") move(back(v, s));
      else if (k === "f") move(fwd(v, n));
      else if (k === "d") cut(s, fwd(v, n), true);
      else if (k === "Backspace") cut(back(v, s), n, true);
    }
  }, true);
})();
