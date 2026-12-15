// Progressive enhancement for the cliproxy dashboard. Every screen works without this
// file; with it:
//   - regions marked data-poll refresh from data-src every N ms, one read at a time. A
//     refresh waits while the tab is hidden, while text in the region is selected, while
//     a field, select or summary in it has focus or a checkbox in it is checked, and while
//     Pause is on; the Live label says so. An unchanged answer is not swapped in; open
//     details stay open; focus stays where it was; an alert that says the same thing is
//     kept, so screen readers do not announce it again;
//   - the proxy address in Tools follows this page's own location, reverse-proxy path
//     prefix included;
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
  // The Live label: the server's state, or why the script holds the list still.
  const label = doc.querySelector("[data-live-state]");
  const words = label && label.querySelector(".dot + span");
  const dot = label && label.querySelector(".dot");
  let original = words ? words.textContent : "";
  let originalDot = dot ? dot.className : "";
  const say = (why) => {
    if (!words || !dot) return;
    words.textContent = why ?? original;
    dot.className = why ? "dot off" : originalDot;
  };
  for (const button of doc.querySelectorAll("[data-pause]")) {
    button.addEventListener("click", () => {
      paused = !paused;
      button.setAttribute("aria-pressed", String(paused));
      button.textContent = paused ? "Resume" : "Pause";
      say(paused ? "Paused" : null);
    });
  }

  const typing = 'input:not([type="checkbox"]):not([type="radio"]):not([type="button"]):not([type="submit"]), select, textarea';
  const focusable = "a[href], button, input, select, textarea, summary, [tabindex]";
  // How a focused control in `region` is found again after a refresh: its own id, or
  // the nearest element with an id (the region at the latest) and its place among that
  // element's controls.
  const keyOf = (region, el) => {
    if (el.id) return { id: el.id };
    let owner = el.parentElement && el.parentElement.closest("[id]");
    if (!owner || !region.contains(owner)) owner = region;
    return { owner: owner.id, i: Array.from(owner.querySelectorAll(focusable)).indexOf(el) };
  };
  const find = (key) => {
    if (!key) return null;
    if (key.id) return doc.getElementById(key.id);
    const owner = doc.getElementById(key.owner);
    return owner ? owner.querySelectorAll(focusable)[key.i] || null : null;
  };
  // Why a refresh of `region` waits now; null when it may run.
  const holding = (region) => {
    if (paused) return "Paused";
    if (doc.hidden) return "hidden";
    const sel = doc.getSelection();
    if (sel && !sel.isCollapsed && sel.anchorNode && region.contains(sel.anchorNode)) return "Paused while you select text";
    const active = doc.activeElement;
    if (active && region.contains(active) && active.matches(typing)) return "Paused while you use a control";
    if (region.querySelector('input[type="checkbox"]:checked')) return "Paused while rows are selected";
    return null;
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
    const active = doc.activeElement;
    const focusedInside = !!active && active !== current && current.contains(active);
    const key = focusedInside ? keyOf(current, active) : null;
    current.replaceWith(next);
    const s = next.querySelector(".scroll");
    if (s) s.scrollTop = top;
    enhance(next);
    live(next);
    // Focus stays on the same control; when that control is gone, it moves to the
    // region's status line, or to the region itself.
    if (focusedInside) {
      let again = find(key) || next.querySelector("[data-status]");
      if (!again) {
        next.tabIndex = -1;
        again = next;
      }
      again.focus({ preventScroll: true });
    }
    return next;
  };

  // A refreshed region says whether it is still live; Pause goes when it is not.
  const live = (region) => {
    const text = region.dataset.liveText;
    if (!text) return;
    original = text;
    originalDot = text === "Live" ? "dot live pulse" : "dot off";
    if (!region.dataset.poll) {
      paused = false;
      for (const b of doc.querySelectorAll("[data-pause]")) b.remove();
    }
    if (!paused) say(null);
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
      const why = holding(current);
      if (why !== "hidden") say(why);
      if (!why) {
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

  // A detail opened by a link takes focus; closing it returns to the row that opened it;
  // a confirmation focuses its safe choice (browsers skip autofocus with a fragment).
  const detail = doc.getElementById("detail");
  const autofocus = doc.querySelector("[autofocus]");
  if (location.hash && autofocus) autofocus.focus();
  else if (detail && location.hash === "#detail") detail.focus();
  else if (/^#(req|acct|line)-/.test(location.hash)) {
    // Ids carry percent-encoded keys, as the links that return to them do.
    const raw = location.hash.slice(1);
    let opener = doc.getElementById(raw);
    try {
      opener = opener || doc.getElementById(decodeURIComponent(raw));
    } catch {}
    if (opener) opener.focus();
  }
  // Escape closes a detail, but not while typing: there it clears a search field.
  doc.addEventListener("keydown", (e) => {
    if (e.key !== "Escape" || e.defaultPrevented || e.isComposing) return;
    const t = e.target;
    if (t instanceof Element && (t.matches("input, textarea, select") || t.isContentEditable)) return;
    const close = doc.querySelector("#detail [data-close]");
    if (close) {
      e.preventDefault();
      location.href = close.href;
    }
  });

  // Tools: the server knows the address it was reached at, not a path prefix a reverse
  // proxy strips; this page's location has both. The prefix is whatever comes before
  // the Tools route, which may itself contain "dashboard" or characters a shell or a
  // string literal would read, so each address is quoted for its language here.
  const route = /^(.*)\/dashboard\/tools\/?$/.exec(location.pathname);
  if (route) {
    const base = location.origin + route[1];
    const quote = (how, s) => {
      if (how === "json") return JSON.stringify(s);
      if (how !== "shell" || /^[A-Za-z0-9_@%+=:,.\/-]+$/.test(s)) return s;
      return "'" + s.split("'").join("'\\''") + "'";
    };
    for (const el of doc.querySelectorAll("[data-base]")) {
      if (el.dataset.base === base) continue;
      if (el.matches("input")) el.value = base;
      else if (el.dataset.quote) el.textContent = quote(el.dataset.quote, base + (el.dataset.suffix || ""));
    }
    for (const el of doc.querySelectorAll("[data-page-base]")) el.value = base;
    for (const el of doc.querySelectorAll("[data-page-base-text]")) el.textContent = base;
    // An address set for the session that is this page's own needs no way back to it.
    for (const el of doc.querySelectorAll("[data-hide-at]")) if (el.dataset.hideAt === base) el.hidden = true;
  }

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
    form.addEventListener("input", () => {
      dirty = true;
      // Closing a changed form would drop the change: it becomes a discard, confirmed.
      for (const close of form.querySelectorAll("[data-close-draft]")) {
        close.textContent = "Discard…";
        close.name = "intent";
        close.value = "discard";
      }
    });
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
