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
  root.append(providers, controls, grid, detail, status);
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
        detail.append(line);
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
    const { providers: entries } = await api("/sources/musid/providers", "GET", undefined, active);
    active.throwIfAborted();
    const services = entries.map((entry) => entry.info)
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
