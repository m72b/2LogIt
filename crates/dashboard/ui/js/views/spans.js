import { api, describeError } from "../api.js";
import { badge, el, emptyState, errorState, jsonBlock, keyValues, labeled, pager, select, table } from "../dom.js";
import { dateInputToMs, formatDuration, formatTime, humanize } from "../format.js";
import { mountView } from "../view.js";

const PAGE = 100;
const KINDS = ["app_running", "app_foreground", "media_playback", "game_session", "web_active", "web_open", "custom"];
const STATUSES = ["open", "closed", "recovered", "merged"];
const state = { kind: "", status: "", source: "", from: "", to: "", offset: 0, selected: null };

/** Lets main.js pre-select a span (dev aid for screenshots). */
export const spanSelection = { select: (id) => (state.selected = id) };

function duration(s) {
  const end = s.effective_end_utc_ms ?? Date.now();
  return formatDuration(end - s.effective_start_utc_ms);
}

function badges(s) {
  const out = [];
  if (s.corrected) out.push(badge("corrected", "info"));
  if (s.excluded) out.push(badge("excluded", "warn"));
  if (s.confidence === "estimated" || s.tracking_method === "imported_estimated") out.push(badge("estimated", "warn"));
  if (s.status === "open") out.push(badge("open", "ok"));
  return el("span", { class: "badges" }, out);
}

function groupSongs(grid, spans) {
  const artists = new Map();
  const body = grid.querySelector("tbody");
  const rows = Array.from(body.rows);
  for (const [i, span] of spans.entries()) {
    if (span.effective_subject_kind !== "music_track") continue;
    const name = span.effective_subject_name;
    const split = name.indexOf(" - ");
    const artist = span.track_artist || (split > 0 ? name.slice(0, split) : "Unknown artist");
    const key = artist.trim().normalize("NFC").toLowerCase();
    if (!artists.has(key)) artists.set(key, { artist, entries: [] });
    const row = rows[i];
    if (split > 0 && (!span.track_artist || name.startsWith(artist + " - "))) {
      row.cells[0].firstElementChild.firstElementChild.textContent = name.slice(split + 3);
    }
    artists.get(key).entries.push(row);
  }
  for (const { artist, entries } of artists.values()) {
    const expanded = entries.some(row => row.classList.contains("selected"));
    const toggle = el("button", { type: "button", class: "artist-toggle", "aria-expanded": String(expanded),
      onclick: () => {
        const open = toggle.getAttribute("aria-expanded") !== "true";
        toggle.setAttribute("aria-expanded", String(open));
        entries.forEach(row => { row.hidden = !open; });
      },
    }, artist, el("small", { class: "muted" }, entries.length + (entries.length === 1 ? " play" : " plays")));
    const heading = el("tr", {}, el("td", { colSpan: entries[0].cells.length }, toggle));
    entries[0].before(heading);
    heading.after(...entries);
    entries.forEach(row => { row.hidden = !expanded; });
  }
}

export function spans(container) {
  const kind = select([["", "All kinds"], ...KINDS.map((k) => [k, humanize(k)])], state.kind);
  const status = select([["", "Any status"], ...STATUSES.map((k) => [k, humanize(k)])], state.status);
  const source = select([["", "All sources"]], "");
  const from = el("input", { type: "date", value: state.from });
  const to = el("input", { type: "date", value: state.to });
  const detail = el("aside", { class: "detail", hidden: true });

  let view;
  const apply = () => {
    state.kind = kind.value;
    state.status = status.value;
    state.source = source.value;
    state.from = from.value;
    state.to = to.value;
    state.offset = 0;
    state.selected = null;
    view.reload();
  };
  for (const c of [kind, status, source, from, to]) c.addEventListener("change", apply);

  // Source choices come from the engine; failure here is not fatal.
  api.sources().then(
    (items) => {
      for (const s of items) source.append(el("option", { value: s.id }, s.display_name));
      source.value = state.source;
    },
    () => {},
  );

  async function openDetail(id) {
    state.selected = id;
    detail.hidden = false;
    detail.replaceChildren(el("p", { class: "muted" }, "Loading\u2026"));
    try {
      const d = await api.span(id);
      if (state.selected === id) detail.replaceChildren(...detailNodes(d, () => closeDetail()));
    } catch (err) {
      const e = describeError(err);
      if (state.selected === id) detail.replaceChildren(errorState(e.title, e.text));
    }
  }
  function closeDetail() {
    state.selected = null;
    detail.hidden = true;
    for (const r of container.querySelectorAll("tr.selected")) r.classList.remove("selected");
  }

  view = mountView(container, {
    title: "Spans",
    toolbar: [
      labeled("Kind", kind),
      labeled("Status", status),
      labeled("Source", source),
      labeled("From", from),
      labeled("To", to),
    ],
    async load(out) {
      const query = {
        kind: state.kind || null,
        status: state.status || null,
        source_id: state.source || null,
        from_ms: dateInputToMs(state.from),
        to_ms: dateInputToMs(state.to, 1),
        limit: PAGE,
        offset: state.offset,
      };
      const page = await api.spans(query);
      if (page.items.length === 0) {
        out.append(
          state.offset > 0 || state.kind || state.status || state.source || state.from || state.to
            ? emptyState("No spans match", "Change the filters or go back a page.")
            : emptyState("No spans yet", "Spans are recorded as activity is tracked. Tracking starts in a later feature."),
        );
        if (state.offset > 0) out.append(pager({ offset: state.offset, limit: PAGE, total: page.total, onChange: go }));
        return;
      }
      const grid = table(
          [
            {
              label: "Subject",
              render: (s) => el("div", {}, el("div", {}, s.effective_subject_name), badges(s)),
            },
            { label: "Kind", class: "nowrap", render: (s) => humanize(s.kind) },
            { label: "Start", class: "nowrap", render: (s) => formatTime(s.effective_start_utc_ms) },
            { label: "End", class: "nowrap", render: (s) => (s.effective_end_utc_ms === null ? "\u2013" : formatTime(s.effective_end_utc_ms)) },
            { label: "Duration", class: "num", render: duration },
            { label: "Status", class: "nowrap", render: (s) => humanize(s.status) },
            { label: "Tracking", class: "nowrap", render: (s) => humanize(s.tracking_method) },
            { label: "Confidence", class: "nowrap", render: (s) => humanize(s.confidence) },
            { label: "Source", class: "mono", render: (s) => s.source_id },
          ],
          page.items,
          {
            rowClass: (s) => (s.id === state.selected ? "selected" : ""),
            onRowClick: (s, tr) => {
              for (const r of container.querySelectorAll("tr.selected")) r.classList.remove("selected");
              tr.classList.add("selected");
              openDetail(s.id);
            },
          },
        );
      groupSongs(grid, page.items);
      out.append(
        grid,
        pager({ offset: page.offset, limit: PAGE, total: page.total, onChange: go }),
      );
    },
  });
  function go(offset) {
    state.offset = offset;
    state.selected = null;
    detail.hidden = true;
    view.reload();
  }

  container.classList.add("with-detail");
  container.append(detail);
  if (state.selected !== null) openDetail(state.selected);
}

function detailNodes(d, onClose) {
  const s = d.span;
  const tz = (min) => (min === null || min === undefined ? "" : ` (UTC${min >= 0 ? "+" : "-"}${Math.floor(Math.abs(min) / 60)}:${String(Math.abs(min) % 60).padStart(2, "0")})`);
  const nodes = [
    el("div", { class: "detail-head" }, el("h2", {}, `Span #${s.id}`), el("button", { type: "button", onclick: onClose }, "Close")),
    badges(s),
    el("h3", {}, "Original vs effective"),
    table(
      [
        { label: "Field", render: (r) => r[0] },
        { label: "Original", render: (r) => r[1] },
        { label: "Effective", render: (r) => r[2] },
      ],
      [
        ["Subject", `#${s.subject_id}`, `${s.effective_subject_name} (#${s.effective_subject_id}, ${humanize(s.effective_subject_kind)})`],
        ["Start", formatTime(s.start_utc_ms) + tz(s.start_tz_offset_min), formatTime(s.effective_start_utc_ms)],
        [
          "End",
          s.end_utc_ms === null ? "open" : formatTime(s.end_utc_ms) + tz(s.end_tz_offset_min),
          s.effective_end_utc_ms === null ? "open" : formatTime(s.effective_end_utc_ms),
        ],
        ["Duration", s.end_utc_ms === null ? "open" : formatDuration(s.end_utc_ms - s.start_utc_ms), duration(s)],
      ],
    ),
    keyValues([
      ["Kind", humanize(s.kind)],
      ["Status", humanize(s.status)],
      ["End reason", humanize(s.end_reason)],
      ["Tracking method", humanize(s.tracking_method)],
      ["Confidence", humanize(s.confidence)],
      ["Last seen", formatTime(s.last_seen_utc_ms)],
      ["Source", s.source_id],
      ["Device", s.device_id],
      ["External ID", s.external_id],
      ["Parent span", s.parent_span_id],
      ["UUID", s.uuid],
      ["Excluded", s.excluded ? (s.span_excluded ? "by span correction" : "subject excluded") : "no"],
    ]),
    el("h3", {}, "Correction"),
  ];
  const c = d.correction;
  if (!c) nodes.push(el("p", { class: "muted" }, "No correction."));
  else
    nodes.push(
      keyValues([
        ["Corrected start", c.corrected_start_utc_ms === null ? "" : formatTime(c.corrected_start_utc_ms)],
        ["Corrected end", c.corrected_end_utc_ms === null ? "" : formatTime(c.corrected_end_utc_ms)],
        ["Corrected subject", c.corrected_subject_id === null ? "" : `#${c.corrected_subject_id}`],
        ["Excluded", c.excluded ? "yes" : "no"],
        ["Note", c.note],
        ["Updated", formatTime(c.updated_utc_ms)],
      ]),
    );

  nodes.push(el("h3", {}, `History (${d.history_total})`));
  if (d.history.length === 0) nodes.push(el("p", { class: "muted" }, "No correction history."));
  for (const h of d.history) {
    nodes.push(
      el(
        "div",
        { class: "history" },
        el("div", { class: "muted" }, formatTime(h.changed_utc_ms)),
        el("div", { class: "before-after" }, el("div", {}, el("div", { class: "muted" }, "before"), jsonBlock(h.before)), el("div", {}, el("div", { class: "muted" }, "after"), jsonBlock(h.after))),
      ),
    );
  }
  if (d.history_total > d.history.length) nodes.push(el("p", { class: "muted" }, `Showing the newest ${d.history.length} entries.`));

  nodes.push(
    el("h3", {}, "Tags"),
    d.tags.length === 0 ? el("p", { class: "muted" }, "No tags.") : el("div", { class: "badges" }, d.tags.map((t) => badge(t.name))),
    el("h3", {}, "Provider metadata"),
    d.provider_metadata === null ? el("p", { class: "muted" }, "None.") : jsonBlock(d.provider_metadata),
  );
  if (d.user_metadata !== null && d.user_metadata !== undefined) nodes.push(el("h3", {}, "User metadata"), jsonBlock(d.user_metadata));
  return nodes;
}
