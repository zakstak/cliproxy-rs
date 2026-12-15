// /management.html: the former dashboard kept its screens in the URL hash, which a
// server never sees. Map those bookmarks to the dashboard's paths before the page's
// refresh opens dashboard/.
"use strict";
(() => {
  const raw = location.hash.replace(/^#/, "");
  const search = new URLSearchParams(location.search);
  if (!raw && search.get("safe-mode") === "configure") return location.replace("dashboard/tools");
  if (!raw) return;
  const [path, query = ""] = raw.split("?");
  const decode = (v) => {
    try {
      return decodeURIComponent(v);
    } catch {
      return v;
    }
  };
  let [page = "", ...rest] = path.split("/").map(decode);
  const aliases = {
    overview: "logs", use: "tools", keys: "tools", credentials: "accounts", quotas: "accounts",
    oauth: "accounts", connect: "accounts", providers: "settings/keys", configuration: "settings/config",
    config: "settings/config", models: "settings/models", payload: "settings/payload", system: "settings/system",
  };
  if (aliases[page]) [page, ...rest] = aliases[page].split("/");
  const enc = (v) => encodeURIComponent(v);
  let target = "activity";
  if (page === "logs") target = rest[0] === "server" ? "activity/server" : "activity";
  else if (page === "usage" || page === "tools") target = page;
  else if (page === "accounts") target = rest[0] ? `accounts/${enc(rest[0])}` : "accounts";
  else if (page === "settings") target = rest[0] ? `settings/${enc(rest[0])}` : "settings";
  location.replace(`dashboard/${target}${query ? `?${query}` : ""}`);
})();
