import { api } from "../api.js";
import { badge, emptyState, table } from "../dom.js";
import { formatTime, humanize } from "../format.js";
import { mountView } from "./../view.js";

function listView(container, title, fetch, columns, emptyText) {
  mountView(container, {
    title,
    async load(out) {
      const items = await fetch();
      out.append(
        items.length === 0 ? emptyState(`No ${title.toLowerCase()} yet`, emptyText) : table(columns, items),
      );
    },
  });
}

export function devices(container) {
  listView(
    container,
    "Devices",
    api.devices,
    [
      { label: "Name", render: (d) => d.name },
      { label: "Kind", render: (d) => humanize(d.kind) },
      { label: "", render: (d) => (d.is_local ? badge("this device", "info") : "") },
      { label: "First seen", render: (d) => formatTime(d.first_seen_utc_ms) },
      { label: "ID", class: "mono", render: (d) => d.id },
    ],
    "The local device is registered when the engine first runs.",
  );
}

export function sources(container) {
  listView(
    container,
    "Sources",
    api.sources,
    [
      { label: "Name", render: (s) => s.display_name },
      { label: "Kind", render: (s) => humanize(s.kind) },
      { label: "ID", class: "mono", render: (s) => s.id },
    ],
    "Sources appear when a tracking provider or importer registers (tracking starts in a later feature).",
  );
}

export function categories(container) {
  listView(
    container,
    "Categories",
    api.categories,
    [
      { label: "Name", render: (c) => c.name },
      { label: "Key", class: "mono", render: (c) => c.key || "" },
      { label: "", render: (c) => (c.builtin ? badge("built-in") : badge("custom", "info")) },
      { label: "Parent ID", class: "num", render: (c) => (c.parent_id === null ? "" : c.parent_id) },
      { label: "ID", class: "num", render: (c) => c.id },
    ],
    "No categories defined.",
  );
}