// Small helpers for every page (#415 (new site with the book), after the paros
// site.js): a copy button on code blocks, and the search of the site. The
// theme switch and the phone menu are in shared/theme.js.
(function () {
  document.querySelectorAll("pre.astro-code").forEach(function (pre) {
    var b = document.createElement("button");
    b.type = "button";
    b.className = "copy label";
    b.textContent = "Copy";
    b.addEventListener("click", function () {
      navigator.clipboard.writeText(pre.innerText).then(
        function () { b.textContent = "Copied"; setTimeout(function () { b.textContent = "Copy"; }, 1200); },
        function () { b.textContent = "Failed"; }
      );
    });
    var wrap = document.createElement("div");
    wrap.className = "codewrap";
    pre.parentNode.insertBefore(wrap, pre);
    wrap.appendChild(pre);
    wrap.appendChild(b);
  });

  // On a phone the sidebar of a place is a closed menu.
  var side = document.querySelector("[data-sidebar]");
  if (side && matchMedia("(max-width: 1000px)").matches) side.open = false;

  // The search of the site (the pages and the chapters): Pagefind, a static
  // index that `npm run build` writes into dist/pagefind/. The button of the
  // top bar opens the form; the index loads on the first key press.
  var form = document.querySelector("form[data-search]");
  var toggle = document.querySelector("[data-search-toggle]");
  if (!form || !toggle) return;
  var input = form.querySelector("input");
  var status = form.querySelector(".search-status");
  toggle.hidden = false; // the button is of no use with no script
  function open(yes) {
    form.hidden = !yes;
    toggle.setAttribute("aria-expanded", String(yes));
    if (yes) input.focus();
  }
  toggle.addEventListener("click", function () { open(form.hidden); });
  document.addEventListener("keydown", function (e) {
    if (e.key !== "Escape" || form.hidden) return;
    var inside = form.contains(document.activeElement);
    open(false);
    if (inside) toggle.focus();
  });
  var list = form.querySelector(".search-results");
  var pagefind = null, seq = 0;
  function show(items, q) {
    list.replaceChildren();
    status.textContent = !q ? "" : items.length === 0 ? "No page has “" + q + "”." : items.length + (items.length === 1 ? " page" : " pages, the best first");
    items.forEach(function (r) {
      var li = document.createElement("li");
      var a = document.createElement("a");
      a.href = r.url;
      a.textContent = (r.meta && r.meta.title) || r.url;
      var p = document.createElement("p");
      p.innerHTML = r.excerpt; // Pagefind escapes the text and adds <mark>
      li.append(a, p);
      list.append(li);
    });
  }
  // Enter opens the first result.
  form.addEventListener("submit", function () {
    var first = list.querySelector("a");
    if (first) location.href = first.href;
  });
  input.addEventListener("input", function () {
    var q = input.value.trim(), mine = ++seq;
    if (!q) { show([], ""); return; }
    (pagefind ? Promise.resolve(pagefind) : import(form.dataset.search).then(function (m) { pagefind = m; return m; }))
      .then(function (pf) { return pf.debouncedSearch(q, {}, 200); })
      .then(function (res) {
        if (!res || mine !== seq) return null;
        return Promise.all(res.results.slice(0, 8).map(function (r) { return r.data(); }));
      })
      .then(function (items) { if (items) show(items, q); })
      .catch(function () { show([], ""); });
  });
})();
