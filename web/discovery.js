import { $, button, cover, el, icon, notice, releaseCovers, run, tr } from "./ui.js";
import { api } from "./connection.js";

function artwork(picture, signal) {
  const node = el("span", "cover");
  node.append(icon("rufin-symbolic"));
  if (picture) run(() => cover(node, { picture }, signal));
  return node;
}

function selector(title, choices, select) {
  const node = el("select");
  node.setAttribute("aria-label", title);
  for (const [id, name] of choices) node.add(new Option(name, id));
  node.onchange = () => select(node.value);
  return node;
}

export function discovery(charts, signal) {
  const root = el("section", "discovery");
  const providers = el("div", "discovery-services");
  const controls = el("div", "discovery-controls");
  const grid = el("div", "discovery-grid");
  const detail = el("div", "discovery-detail");
  const status = el("div", "discovery-status");
  status.setAttribute("role", "status");
  const tools = el("div", "discovery-actions");
  tools.append(button(tr("Daily mix"), () => musicChoices("", "daily"), null, "primary"),
    button(tr("Favorites"), () => musicChoices("", "favorites"), null, "text-button"),
    button(tr("Music services"), () => musicChoices("", "status"), null, "text-button"));
  root.append(tools, providers, controls, grid, detail, status);
  $("content").replaceChildren(root);
  let provider, category, keyword, page, request, serviceRequest, scroll;
  const ids = new Set();
  const read = async (data, active) => {
    const result = await api("/sources/musid/discover", "POST", { provider_id: provider, ...data }, active);
    active.throwIfAborted();
    return result.items;
  };
  function load(label, work) {
    request?.abort();
    request = new AbortController();
    const active = AbortSignal.any([signal, request.signal]);
    status.textContent = label;
    run(async () => {
      try {
        await work(active);
      } catch (error) {
        if (!active.aborted) status.replaceChildren(el("span", "", error.message),
          button(tr("Retry"), () => load(label, work), null, "text-button"));
      }
    });
  }
  function more() {
    status.replaceChildren(button(tr("Load More"), () => playlists(true), null, "text-button"));
  }
  function tracks(id, title) {
    const data = { operation: charts ? "chart" : "playlist", id };
    if (!charts) scroll = $("main").scrollTop;
    grid.hidden = !charts;
    controls.hidden = !charts;
    detail.replaceChildren();
    releaseCovers();
    if (!charts) {
      $("main").scrollTop = 0;
      detail.append(button(tr("Back"), () => {
        request.abort();
        detail.replaceChildren();
        releaseCovers();
        grid.hidden = controls.hidden = false;
        status.replaceChildren();
        if (page) more();
        $("main").scrollTop = scroll;
      }, "rufin-go-previous-symbolic"));
    }
    if (!charts) detail.append(el("h2", "", title));
    load(tr("Loading tracks..."), async (active) => {
      const rows = await read(data, active);
      status.textContent = rows.length ? "" : tr("Nothing here yet");
      if (!rows.length) return;
      const queue = async (mode, index = 0) => {
        await api("/queue", "POST", { mode, index, uris: rows.map((row) => row.uri) });
        if (mode === "append") notice(tr("Added to queue"));
      };
      const actions = el("div", "discovery-actions");
      const save = button(tr("Save to Playlists"), async () => {
        save.disabled = true;
        try {
          await read({ ...data, save_title: title }, active);
          notice(tr("Saved to Playlists"));
        } finally {
          save.disabled = false;
        }
      }, null, "text-button");
      actions.append(button(tr("Play All"), () => queue("replace"), null, "primary"),
        button(tr("Add to Queue"), () => queue("append"), null, "text-button"), save);
      detail.append(actions);
      rows.forEach((row, index) => {
        const line = button(row.title, () => queue("replace", index), null, "discovery-track");
        const names = el("span");
        names.append(el("strong", "", row.title), el("small", "", [row.artist, row.album].filter(Boolean).join(" · ")));
        line.replaceChildren(el("span", "rank", row.rank), artwork(row.picture, active), names,
          el("small", "quality", row.format), el("time", "", row.duration));
        const track = el("div", "musid-line");
        track.append(line, button(tr("Versions"), () => musicChoices(row.uri), null, "text-button"));
        detail.append(track);
      });
    });
  }
  function playlists(append = false) {
    if (!append) {
      ids.clear();
      page = 1;
      grid.replaceChildren();
      releaseCovers();
    }
    load(tr("Loading playlists..."), async (active) => {
      const lists = await read({ operation: "playlists", page, category, keyword }, active);
      const before = ids.size;
      for (const list of lists) {
        if (ids.has(list.id)) continue;
        ids.add(list.id);
        const card = button(list.title, () => tracks(list.id, list.title), null, "discovery-card");
        card.replaceChildren(artwork(list.picture, serviceRequest.signal), el("strong", "", list.title));
        if (list.creator) card.append(el("small", "", list.creator));
        grid.append(card);
      }
      status.textContent = ids.size ? "" : tr("No results");
      page = ids.size > before ? page + 1 : 0;
      if (page) more();
    });
  }
  function choose(id) {
    provider = id;
    for (const node of providers.children) node.setAttribute("aria-pressed", String(node.value === id));
    serviceRequest?.abort();
    serviceRequest = new AbortController();
    const scope = AbortSignal.any([signal, serviceRequest.signal]);
    controls.replaceChildren();
    detail.replaceChildren();
    grid.replaceChildren();
    grid.hidden = controls.hidden = false;
    releaseCovers();
    if (charts) {
      load(tr("Loading charts..."), async (active) => {
        const boards = await read({ operation: "charts" }, active);
        if (!boards.length) {
          status.textContent = tr("Nothing here yet");
          return;
        }
        const list = selector(tr("Charts"), boards.map((board) => [board.chart_id, board.title]), open);
        function open() { tracks(list.value, list.selectedOptions[0].text); }
        controls.append(list, button(tr("Refresh"), open, "rufin-view-refresh-symbolic"));
        open();
      });
      return;
    }
    category = keyword = "";
    const search = el("input");
    search.type = "search";
    search.placeholder = tr("Search playlists...");
    search.setAttribute("aria-label", search.placeholder);
    const categories = selector(tr("Filter"), [["", tr("Recommended")]], (value) => {
      category = value;
      playlists();
    });
    categories.disabled = true;
    controls.append(categories, search);
    const submit = () => {
      keyword = search.value.trim();
      categories.hidden = Boolean(keyword);
      playlists();
    };
    search.onkeydown = (event) => { if (event.key === "Enter" && !event.isComposing) submit(); };
    search.oninput = () => { if (!search.value && keyword) submit(); };
    controls.append(button(tr("Search"), submit, "rufin-search-symbolic"));
    run(async () => {
      try {
        const tags = await read({ operation: "categories" }, scope);
        for (const tag of tags.sort((a, b) => Number(b.hot) - Number(a.hot))) categories.add(new Option(tag.name, tag.id));
        categories.disabled = !tags.length;
      } catch (error) {
        if (!scope.aborted) categories.title = error.message;
      }
    });
    playlists();
  }
  signal.addEventListener("abort", () => serviceRequest?.abort(), { once: true });
  load(tr("Loading..."), async (active) => {
    const { providers: entries } = await api("/sources/musid/discovery-providers", "GET", undefined, active);
    active.throwIfAborted();
    const services = entries
      .filter((info) => charts ? info.supports_charts : info.supports_playlists);
    if (!services.length) {
      status.textContent = tr("Nothing here yet");
      return;
    }
    for (const service of services) {
      const node = button(tr(service.name), () => choose(service.id), null, "text-button");
      node.value = service.id;
      providers.append(node);
    }
    choose(services[0].id);
  });
}

// Why a pick is in the list.
function why(reason) {
  switch (reason) {
    case "original": return tr("The original");
    case "cached": return tr("A download");
    case "favorite": return tr("A favorite");
    case "artist": return tr("Same artist");
    case "unplayed": return tr("Not played yet");
    case "mix": return tr("From your mix");
    default: return tr("Another version");
  }
}

// Why the service that served a stream did.
function because(reason) {
  switch (reason) {
    case "LX": return tr("Custom source script");
    case "original": return tr("The track's own service");
    case "preference": return tr("Your playback source");
    default: return tr("Another service");
  }
}

// A service's last answer.
function answered(state) {
  switch (state) {
    case "ok": return tr("Answered");
    case "error": return tr("Failed");
    case "timeout": return tr("Timed out");
    case "unreachable": return tr("Unreachable");
    case "preview": return tr("Preview clip");
    case "resolve_error": return tr("Could not resolve");
    default: return tr("Unknown");
  }
}

// The player and discovery pages use the same picker. Never put a resolved stream URL in the DOM.
export function musicChoices(uri, operation = "versions") {
  const panel = el("dialog", "musid-picker");
  const head = el("div", "discovery-actions");
  const content = el("section");
  const activity = new AbortController();
  let current;
  const post = (path, data) => api("/sources/musid/" + path, "POST", data, activity.signal);
  const save = async (kind, choice) => {
    await post("choose", { kind, uri, choice });
    notice(tr("Saved"));
    if (kind !== "policy") await load("versions");
  };
  const queue = async (uris, mode) => {
    await api("/queue", "POST", { mode, uris, index: 0 });
    panel.close();
  };
  const load = async (op) => {
    current?.abort();
    current = new AbortController();
    const signal = AbortSignal.any([activity.signal, current.signal]);
    content.replaceChildren(el("p", "", tr("Loading...")));
    try {
      const data = await api("/sources/musid/listen", "POST", { operation: op, uri }, signal);
      if (signal.aborted) return;
      content.replaceChildren();
      const r = data.resolution;
      if (r) content.append(el("p", "musid-summary",
        [tr(r.service), r.requested + " → " + r.quality, r.format, because(r.reason),
          r.preview ? tr("Preview clip") : "",
          !r.duration_known ? tr("Unknown duration") : ""].filter(Boolean).join(" · ")));
      if (op === "status") {
        if (data.failures.length) {
          const [state, ...names] = data.failures;
          const message = state === "all" ? tr("All services failed") : tr("Some services failed");
          content.append(el("p", "", message + " · " + names.map(name => tr(name)).join(", ")),
            button(tr("Retry failed services"), () => load("retry"), null, "text-button"));
        }
        const { providers } = await api("/sources/musid/discovery-providers", "GET", undefined, signal);
        const choices = [["", tr("Automatic")], ["local", tr("Prefer local files")],
          ["cached", tr("Prefer downloads")], ["lossless", tr("Prefer lossless")],
          ["album", tr("Keep album source")], ...providers.map(p => [p.id, tr(p.name)])];
        const policy = selector(tr("Playback source"), choices, value => run(() => save("policy", value)));
        policy.value = data.policy;
        content.append(el("h3", "", tr("Playback source")), policy);
        for (const p of providers) {
          const h = data.health[p.id];
          const line = el("div", "musid-line");
          line.append(el("strong", "", tr(p.name)), el("span", "", h ? answered(h.status) + " · " + h.ms + " ms" : "—"));
          content.append(line);
        }
        return;
      }
      const versions = op === "versions" || op === "match";
      const rows = data.items;
      if (!rows.length) content.append(el("p", "", tr("No results")));
      if (rows.length && !versions) {
        const uris = rows.map(item => item.uri);
        content.append(button(tr("Play All"), () => queue(uris, "replace"), null, "primary"),
          button(tr("Add to Queue"), () => queue(uris, "append"), null, "text-button"));
      }
      if (versions) content.append(el("p", "pref-note", tr("Pins apply the next time this track plays.")));
      for (const item of rows) {
        const line = el("article", "musid-option");
        const label = [item.artist, item.album, item.source, item.format, item.seconds ? Math.floor(item.seconds/60) + ":" + String(item.seconds%60).padStart(2,"0") : "", why(item.reason)].filter(Boolean).join(" · ");
        line.append(el("strong", "", item.title), el("small", "", label));
        const actions = el("div", "discovery-actions");
        actions.append(button(tr("Play"), () => queue([item.uri], "replace"), null, "text-button"));
        if (versions) {
          actions.append(button(item.pinned ? tr("Unpin") : tr("Pin version"), () => save("version", item.pinned ? "" : item.uri), null, item.pinned ? "primary" : "text-button"));
          if (item.lyrics) actions.append(button(item.lyrics_pinned ? tr("Unpin lyrics") : tr("Pin lyrics"),
            () => save("lyrics", item.lyrics_pinned ? "" : item.uri), null, item.lyrics_pinned ? "primary" : "text-button"));
        } else actions.append(button(tr("Versions"), () => musicChoices(item.uri), null, "text-button"));
        line.append(actions);
        content.append(line);
      }
    } catch (error) {
      if (!signal.aborted) content.replaceChildren(el("p", "", error.message), button(tr("Retry"), () => load(op), null, "text-button"));
    }
  };
  if (uri) head.append(button(tr("Versions"), () => load("versions"), null, "text-button"),
    button(tr("Find matches"), () => load("match"), null, "text-button"),
    button(tr("Track radio"), () => load("radio"), null, "text-button"));
  head.append(button(tr("Music services"), () => load("status"), null, "text-button"),
    button(tr("Close"), () => panel.close(), null, "text-button"));
  panel.append(head, content);
  document.body.append(panel);
  panel.addEventListener("close", () => { activity.abort(); panel.remove(); }, { once: true });
  panel.showModal();
  run(() => load(operation));
}
