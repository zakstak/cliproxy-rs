// Progressive enhancement for the cliproxy dashboard. Every screen works without this
// file; with it:
//   - regions marked data-poll refresh from data-src every N ms, one read at a time,
//     paused while the tab is hidden, while text in the region is selected, while focus
//     is in one of its controls, or while the user pressed Pause;
//   - the theme choice applies at once;
//   - Copy buttons copy the text of their target;
//   - typed, unsubmitted edits in a data-draft form ask before the page is left;
//   - success toasts fade after four seconds; failures stay until dismissed;
//   - filter forms marked data-autosubmit submit when a select or checkbox changes.
"use strict";
(() => {
  const doc = document;

  // Controls that exist only for script (Pause, Copy) are hidden in the markup.
  for (const el of doc.querySelectorAll("[data-pause], [data-copy]")) el.hidden = false;
  // Buttons that only matter without script (Apply) go.
  for (const el of doc.querySelectorAll("[data-js-hide]")) el.hidden = true;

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
    return !!active && region.contains(active) && active.matches("input, select, textarea, details > summary");
  };

  // One loop per region: the next read is scheduled only after the last one ended.
  const poll = (id) => {
    const region = doc.getElementById(id);
    if (!region || !region.dataset.poll || !region.dataset.src) return;
    const every = Math.max(1000, Number(region.dataset.poll) || 3000);
    const tick = async () => {
      const current = doc.getElementById(id);
      if (!current || !current.dataset.poll) return;
      if (!holding(current)) {
        try {
          const r = await fetch(current.dataset.src, { credentials: "same-origin", cache: "no-store", redirect: "error" });
          if (r.status === 401) return location.reload();
          if (r.ok) {
            const html = await r.text();
            const next = doc.getElementById(id);
            if (next && !holding(next)) {
              const scroller = next.querySelector(".scroll");
              const top = scroller ? scroller.scrollTop : 0;
              next.outerHTML = html;
              const fresh = doc.getElementById(id);
              const s = fresh && fresh.querySelector(".scroll");
              if (s) s.scrollTop = top;
              if (fresh) enhance(fresh);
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
    for (const el of root.querySelectorAll("[data-copy]")) el.hidden = false;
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

  // Theme: apply on choice, then the form saves it.
  for (const form of doc.querySelectorAll("form[data-theme-form]")) {
    form.addEventListener("change", (e) => {
      const theme = e.target.value;
      if (theme === "dark") delete doc.documentElement.dataset.theme;
      else doc.documentElement.dataset.theme = theme;
      form.requestSubmit();
    });
  }

  // Unsubmitted edits ask before the page is left.
  let dirty = false;
  for (const form of doc.querySelectorAll("form[data-draft]")) {
    form.addEventListener("input", () => (dirty = true));
    form.addEventListener("submit", () => (dirty = false));
  }
  addEventListener("beforeunload", (e) => {
    if (dirty) e.preventDefault();
  });

  // Toasts.
  for (const toast of doc.querySelectorAll("[data-toast]")) {
    if (toast.dataset.toast === "fade") setTimeout(() => toast.remove(), 4000);
    const dismiss = toast.querySelector("[data-dismiss]");
    if (dismiss) dismiss.addEventListener("click", () => toast.remove());
  }

  // A disabled-looking control keeps focus but does nothing.
  doc.addEventListener("click", (e) => {
    const t = e.target instanceof Element && e.target.closest('[aria-disabled="true"]');
    if (t) e.preventDefault();
  }, true);
})();
