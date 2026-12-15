// Progressive enhancement for the cliproxy dashboard. Every screen works without this
// file; with it:
//   - regions marked data-poll refresh from data-src every N ms, one read at a time. A
//     refresh waits while the tab is hidden, while text in the region is selected, while
//     anything in it has focus or a checkbox in it is checked, and while Pause is on. An
//     unchanged answer is not swapped in; open details stay open; an alert that says the
//     same thing is kept, so screen readers do not announce it again;
//   - Escape closes an open detail, and focus lands in a detail when it opens;
//   - the theme choice applies at once;
//   - Copy buttons copy the text of their target;
//   - typed, unsubmitted edits in a data-draft form ask before the page is left, and keep
//     the session alive while they are being typed;
//   - success toasts fade after four seconds; failures stay until dismissed;
//   - filter forms marked data-autosubmit submit when a select or checkbox changes.
"use strict";
(() => {
  const doc = document;

  let paused = false;
  for (const button of doc.querySelectorAll("[data-pause]")) {
    button.addEventListener("click", () => {
      paused = !paused;
      for (const b of doc.querySelectorAll("[data-pause]")) {
        b.setAttribute("aria-pressed", String(paused));
        const dot = b.querySelector(".dot");
        const word = b.querySelector("span:last-child");
        if (dot) dot.className = paused ? "dot off" : "dot live pulse";
        if (word) word.textContent = paused ? "Paused" : "Live";
      }
    });
  }

  const holding = (region) => {
    if (paused || doc.hidden) return true;
    const sel = doc.getSelection();
    if (sel && !sel.isCollapsed && sel.anchorNode && region.contains(sel.anchorNode)) return true;
    const active = doc.activeElement;
    if (active && active !== doc.body && region.contains(active)) return true;
    return !!region.querySelector('input[type="checkbox"]:checked');
  };

  // What a swap carries over: which details are open, by position.
  const openDetails = (region) => Array.from(region.querySelectorAll("details"), (d) => d.open);

  const swap = (current, html) => {
    const template = doc.createElement("template");
    template.innerHTML = html.trim();
    const next = template.content.firstElementChild;
    if (!next) return null;
    // Details stay as the user left them.
    const open = openDetails(current);
    next.querySelectorAll("details").forEach((d, i) => {
      if (i < open.length) d.open = open[i];
    });
    // An alert saying the same thing as before is the same node, not a new announcement.
    const old = new Map();
    for (const a of current.querySelectorAll('[role="alert"]')) old.set(a.textContent, a);
    for (const a of next.querySelectorAll('[role="alert"]')) {
      const same = old.get(a.textContent);
      if (same) a.replaceWith(same);
    }
    const scroller = current.querySelector(".scroll");
    const top = scroller ? scroller.scrollTop : 0;
    current.replaceWith(next);
    const s = next.querySelector(".scroll");
    if (s) s.scrollTop = top;
    enhance(next);
    return next;
  };

  // One loop per region: the next read is scheduled only after the last one ended.
  const poll = (id) => {
    const region = doc.getElementById(id);
    if (!region || !region.dataset.poll || !region.dataset.src) return;
    const every = Math.max(1000, Number(region.dataset.poll) || 3000);
    let last = "";
    const tick = async () => {
      const current = doc.getElementById(id);
      if (!current || !current.dataset.poll) return;
      if (!holding(current)) {
        try {
          const r = await fetch(current.dataset.src, {
            credentials: "same-origin",
            cache: "no-store",
            redirect: "error",
            headers: { "X-Dashboard-Fetch": "1" },
          });
          if (r.status === 401) return location.reload();
          if (r.ok) {
            const html = await r.text();
            const now = doc.getElementById(id);
            if (html !== last && now && !holding(now)) {
              last = html;
              swap(now, html);
            }
          }
        } catch {
          // Unreachable for now: the next tick tries again.
        }
      }
      setTimeout(tick, every);
    };
    setTimeout(tick, every);
  };

  const copy = async (button) => {
    const target = doc.querySelector(button.dataset.copy);
    if (!target) return;
    const label = button.textContent;
    try {
      await navigator.clipboard.writeText(target.textContent);
      button.textContent = "Copied";
    } catch {
      button.textContent = "Copy failed";
    }
    setTimeout(() => (button.textContent = label), 2000);
  };

  function enhance(root) {
    // Controls that exist only for script (Pause, Copy, Dismiss) are hidden in the markup;
    // buttons that only matter without script (Apply) go.
    for (const el of root.querySelectorAll("[data-pause], [data-copy], [data-dismiss]")) el.hidden = false;
    for (const el of root.querySelectorAll("[data-js-hide]")) el.hidden = true;
    for (const b of root.querySelectorAll("[data-copy]")) b.addEventListener("click", () => copy(b));
    for (const form of root.querySelectorAll("form[data-autosubmit]")) {
      form.addEventListener("change", (e) => {
        if (e.target.matches("select, input[type=checkbox], input[type=radio]")) form.requestSubmit();
      });
    }
  }
  enhance(doc);
  for (const region of doc.querySelectorAll("[data-poll]")) if (region.id) poll(region.id);

  // A detail opened by a link takes focus; Escape closes it.
  const detail = doc.getElementById("detail");
  if (detail && location.hash === "#detail") detail.focus();
  doc.addEventListener("keydown", (e) => {
    if (e.key !== "Escape" || e.defaultPrevented) return;
    const close = doc.querySelector("#detail [data-close]");
    if (close) {
      e.preventDefault();
      location.href = close.href;
    }
  });

  // Theme: apply on choice, then the form saves it.
  for (const form of doc.querySelectorAll("form[data-theme-form]")) {
    form.addEventListener("change", (e) => {
      const theme = e.target.value;
      if (theme === "dark") delete doc.documentElement.dataset.theme;
      else doc.documentElement.dataset.theme = theme;
      form.requestSubmit();
    });
  }

  // Unsubmitted edits ask before the page is left, and keep the session from ending
  // while they are typed (it ends after 30 idle minutes).
  let dirty = false;
  for (const form of doc.querySelectorAll("form[data-draft]")) {
    form.addEventListener("input", () => (dirty = true));
    form.addEventListener("submit", () => (dirty = false));
  }
  addEventListener("beforeunload", (e) => {
    if (dirty) e.preventDefault();
  });
  const ping = doc.body.dataset.ping;
  if (ping) {
    setInterval(() => {
      if (dirty) fetch(ping, { credentials: "same-origin", cache: "no-store", headers: { "X-Dashboard-Fetch": "1" } }).catch(() => {});
    }, 5 * 60_000);
  }

  // Toasts.
  for (const toast of doc.querySelectorAll("[data-toast]")) {
    if (toast.dataset.toast === "fade") setTimeout(() => toast.remove(), 4000);
    const dismiss = toast.querySelector("[data-dismiss]");
    if (dismiss) dismiss.addEventListener("click", () => toast.remove());
  }

  // A disabled-looking control keeps focus but does nothing.
  doc.addEventListener(
    "click",
    (e) => {
      const t = e.target instanceof Element && e.target.closest('[aria-disabled="true"]');
      if (t) e.preventDefault();
    },
    true,
  );
})();
