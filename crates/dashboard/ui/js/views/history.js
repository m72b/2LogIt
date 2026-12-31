import { api, describeError } from "../api.js";
import { cover, coverOf, withCredit } from "../covers.js";
import { badge, el, emptyState, errorState, keyValues, labeled, pager, select } from "../dom.js";
import { dateInputToMs, formatDuration, formatTime, humanize, startOfTodayMs } from "../format.js";
import { mountView } from "../view.js";
import { mergeSection } from "./merge.js";

const PAGE = 100;
// Entries of one item with at most this break between them are one row.
const GROUP_GAP_MS = 15 * 60000;
const TYPES = [["", "Everything"], ["game_session", "Games"], ["media_playback", "Music, shows and videos"],
  ["app_foreground", "Apps"], ["web_active", "Websites"], ["custom", "My activities"]];
const PERIODS = [["1", "Today"], ["7", "Last 7 days"], ["30", "Last 30 days"], ["all", "All time"], ["custom", "Custom range"]];
const state = { type: "", period: "7", from: "", to: "", search: "", hidden: false, short: false, offset: 0 };

const dayName = new Intl.DateTimeFormat(undefined, { weekday: "long", day: "numeric", month: "long", year: "numeric" });
const clock = (ms) => formatTime(ms).slice(11, 16);
// Value of an <input type="datetime-local"> in local time, and back.
const toInput = (ms) => formatTime(ms).replace(" ", "T");
const fromInput = (value) => new Date(value).getTime();

function range() {
  if (state.period === "all") return [null, null];
  if (state.period === "custom") return [dateInputToMs(state.from), dateInputToMs(state.to, 1)];
  return [startOfTodayMs(1 - Number(state.period)), null];
}

function entryName(span) {
  const name = span.effective_subject_name;
  return span.show_name && !name.startsWith(span.show_name) ? span.show_name + " · " + name : name;
}

const endOf = (span) => span.effective_end_utc_ms ?? Date.now();

// Rows of one day, newest first: an item that was used again after a short
// break is one group, also when something else was in front in between.
function groupEntries(spans) {
  const groups = [];
  const latest = new Map();
  for (const span of spans) {
    const key = [span.kind, span.effective_subject_id, isHidden(span)].join();
    const group = latest.get(key);
    if (group && group.start - endOf(span) <= GROUP_GAP_MS) {
      group.items.push(span);
      group.start = span.effective_start_utc_ms;
    } else {
      const fresh = { items: [span], start: span.effective_start_utc_ms };
      latest.set(key, fresh);
      groups.push(fresh);
    }
  }
  return groups;
}

// Time covered by the entries (newest first); overlapping time counts once.
function coveredMs(items) {
  let total = 0;
  let from = Infinity;
  for (const span of items) {
    total += Math.max(0, Math.min(endOf(span), from) - span.effective_start_utc_ms);
    from = Math.min(from, span.effective_start_utc_ms);
  }
  return total;
}

const isHidden = (span) => span.excluded || Boolean(span.parent_subject_excluded);

const errorText = (err) => {
  const e = describeError(err);
  return `${e.title}: ${e.text}`;
};

export function history(container) {
  const type = select(TYPES, state.type);
  const period = select(PERIODS, state.period);
  const from = el("input", { type: "date", value: state.from });
  const to = el("input", { type: "date", value: state.to });
  const custom = el("span", { class: "inline" }, labeled("From", from), labeled("To", to));
  custom.hidden = state.period !== "custom";
  const search = el("input", { type: "search", placeholder: "Name, show or artist", value: state.search, maxLength: 100 });
  const hidden = el("input", { type: "checkbox", checked: state.hidden });
  const short = el("input", { type: "checkbox", checked: state.short });
  const detail = el("aside", { class: "detail", hidden: true, "aria-label": "Edit entry" });
  let selected = null;
  let view;

  const apply = () => {
    Object.assign(state, { type: type.value, period: period.value, from: from.value, to: to.value,
      search: search.value.trim(), hidden: hidden.checked, short: short.checked, offset: 0 });
    custom.hidden = state.period !== "custom";
    close();
    view.reload();
  };
  for (const control of [type, period, from, to, search, hidden, short]) control.addEventListener("change", apply);

  function close() {
    selected = null;
    detail.hidden = true;
    for (const row of container.querySelectorAll(".history-entry.selected")) row.classList.remove("selected");
  }

  async function open(id, message) {
    selected = id;
    detail.hidden = false;
    if (!message) detail.replaceChildren(el("p", { class: "muted" }, "Loading…"));
    try {
      const [entry, categories] = await Promise.all([api.span(id), api.categories()]);
      if (selected === id) detail.replaceChildren(...editor(entry, categories, message));
    } catch (err) {
      const e = describeError(err);
      if (selected === id) detail.replaceChildren(errorState(e.title, e.text), el("button", { type: "button", onclick: close }, "Close"));
    }
  }

  function editor(entry, categories, message) {
    const s = entry.span;
    const running = s.effective_end_utc_ms === null;
    const note = el("p", { class: "notice ok", role: "status", hidden: !message }, message || "");
    const save = async (edit, done) => {
      try {
        await api.editHistory(edit);
        view.reload();
        if (selected === s.id) open(s.id, done);
      } catch (err) {
        note.className = "notice err";
        note.textContent = errorText(err);
        note.hidden = false;
      }
    };
    const form = (fields, label, edit, done, extra) => {
      const node = el("form", { class: "history-form" }, fields, el("div", { class: "toolbar" }, el("button", { class: "primary" }, label), extra));
      node.addEventListener("submit", (event) => {
        event.preventDefault();
        save(edit(), done);
      });
      return node;
    };
    const action = (label, edit, done, kind) => el("button", { type: "button", class: kind, onclick: () => save(edit, done) }, label);
    const nodes = [
      el("div", { class: "detail-head" }, el("h2", {}, entryName(s)), el("button", { type: "button", onclick: close }, "Close")),
      note,
    ];
    if (running) {
      nodes.push(el("p", { class: "muted" }, "This is still running. You can change its times once it has ended."));
      if (s.source_id === "manual") nodes.push(action("Stop timer", { action: "stop_timer", span_id: s.id }, "Timer stopped.", "primary"));
    } else {
      const start = el("input", { type: "datetime-local", step: 1, required: true, value: toInput(s.effective_start_utc_ms) });
      const end = el("input", { type: "datetime-local", step: 1, required: true, value: toInput(s.effective_end_utc_ms) });
      // The fields hold whole seconds: an untouched one keeps its exact time.
      const [oldStart, oldEnd] = [start.value, end.value];
      const c = entry.correction;
      const moved = c && (c.corrected_start_utc_ms !== null || c.corrected_end_utc_ms !== null);
      nodes.push(
        el("h3", {}, "Time"),
        form([labeled("Start", start), labeled("End", end)], "Save times", () => ({
          action: "set_times",
          span_id: s.id,
          start_ms: start.value === oldStart ? s.effective_start_utc_ms : fromInput(start.value),
          end_ms: end.value === oldEnd ? s.effective_end_utc_ms : fromInput(end.value),
        }), "Times saved.", moved ? action("Restore recorded times", { action: "restore_times", span_id: s.id }, "Recorded times restored.") : null),
      );
      if (moved) nodes.push(el("p", { class: "muted" }, `Recorded as ${formatTime(s.start_utc_ms)} to ${formatTime(s.end_utc_ms)}.`));
    }
    const item = entry.subject;
    const name = el("input", { type: "text", maxLength: 200, value: item.display_name });
    const category = select([["", "None"], ...categories.map((c) => [String(c.id), c.name])], item.category_id === null ? "" : String(item.category_id));
    // Saved at once, without rebuilding the editor: other fields may hold
    // changes that are not saved yet.
    category.addEventListener("change", async () => {
      try {
        await api.editHistory({ action: "set_category", subject_id: item.id, category_id: category.value ? Number(category.value) : null });
        note.className = "notice ok";
        note.textContent = "Category saved.";
      } catch (err) {
        note.className = "notice err";
        note.textContent = errorText(err);
      }
      note.hidden = false;
    });
    nodes.push(
      el("h3", {}, "Name and category"),
      el("p", { class: "muted" }, "These apply to every entry of this item."),
      form([labeled("Name", name)], "Save name", () => ({ action: "rename", subject_id: item.id, name: name.value }), "Name saved.",
        item.user_name === null ? null : action("Use detected name", { action: "rename", subject_id: item.id, name: null }, "Detected name restored.")),
      el("div", { class: "history-form" }, labeled("Category", category)),
    );
    // Not for own activities: the user names those anyway.
    if (item.kind !== "custom") {
      nodes.push(el("h3", {}, "Merge"), mergeSection(item, {
        onChanged: (message) => {
          view.reload();
          if (selected === s.id) open(s.id, message);
        },
      }));
    }
    if (!running) {
      nodes.push(el("h3", {}, "Visibility"));
      if (s.subject_excluded || s.parent_subject_excluded) nodes.push(el("p", { class: "muted" }, "This item, or its show or artist, is excluded. Include it again in Settings, under Subjects."));
      else if (s.span_excluded) {
        nodes.push(el("p", {}, "This entry is hidden from every view and total."),
          action("Show again", { action: "set_hidden", span_id: s.id, hidden: false }, "Entry shown again."));
      } else nodes.push(action("Hide this entry", { action: "set_hidden", span_id: s.id, hidden: true }, "Entry hidden. You can show it again here.", "danger"));
    }
    nodes.push(el("details", { class: "howto" }, el("summary", {}, "Details"), keyValues([
      ["Type", humanize(s.kind)],
      ["Duration", running ? "Running" : formatDuration(s.effective_end_utc_ms - s.effective_start_utc_ms)],
      ["Source", s.source_id],
      ["Recorded", humanize(s.tracking_method)],
      ["Accuracy", humanize(s.confidence)],
      ["Ended", s.source_id === "manual" && s.end_reason === "imported" ? "Entered by hand" : humanize(s.end_reason)],
      ["Changes", entry.history_total],
    ])));
    return nodes;
  }

  // Built once and kept across reloads, so typed text is not lost.
  function ownActivities() {
    const note = el("p", { class: "notice err", role: "alert", hidden: true });
    const run = async (edit, input) => {
      try {
        await api.editHistory(edit);
        note.hidden = true;
        if (input) input.value = "";
        view.reload();
        if (selected !== null) open(selected);
      } catch (err) {
        note.textContent = errorText(err);
        note.hidden = false;
      }
    };
    const names = el("datalist", { id: "own-activities" });
    const running = el("div", {});
    const nameInput = () => el("input", { type: "text", list: "own-activities", maxLength: 100, required: true, placeholder: "Reading, gym, board games…" });
    const timerName = nameInput();
    const timerForm = el("form", {}, labeled("Activity", timerName), el("button", { class: "primary" }, "Start timer"));
    timerForm.addEventListener("submit", (event) => {
      event.preventDefault();
      run({ action: "start_timer", name: timerName.value }, timerName);
    });
    const pastName = nameInput();
    const now = Math.floor(Date.now() / 60000) * 60000;
    const start = el("input", { type: "datetime-local", required: true, value: toInput(now - 3600000).slice(0, 16) });
    const end = el("input", { type: "datetime-local", required: true, value: toInput(now).slice(0, 16) });
    const pastForm = el("form", {}, labeled("Activity", pastName), labeled("Start", start), labeled("End", end), el("button", { class: "primary" }, "Add"));
    pastForm.addEventListener("submit", (event) => {
      event.preventDefault();
      run({ action: "add_entry", name: pastName.value, start_ms: fromInput(start.value), end_ms: fromInput(end.value) }, pastName);
    });
    const node = el("section", { class: "surface-card history-own" },
      el("h2", {}, "My activities"),
      running,
      timerForm,
      el("p", { class: "muted" }, "A timer stops by itself when the PC sleeps or shuts down, or when the engine stops."),
      el("details", {}, el("summary", {}, "Add a past activity"), pastForm),
      names, note);
    return { node, update(timers, known) {
      names.replaceChildren(...known.map((item) => el("option", { value: item.display_name })));
      running.replaceChildren(...timers.map((timer) => el("div", { class: "timer-row" },
        el("strong", {}, timer.effective_subject_name),
        el("span", { class: "muted" }, "since " + formatTime(timer.effective_start_utc_ms).slice(0, 16)),
        el("button", { type: "button", "aria-label": `Stop ${timer.effective_subject_name}`, onclick: () => run({ action: "stop_timer", span_id: timer.id }) }, "Stop"))));
    } };
  }

  function row(span) {
    const end = span.effective_end_utc_ms;
    const time = clock(span.effective_start_utc_ms) + " – " + (end === null ? "now" : clock(end));
    const node = el("button", { type: "button",
      class: "history-entry" + (isHidden(span) ? " is-hidden" : "") + (span.id === selected ? " selected" : ""),
      onclick: () => {
        close();
        node.classList.add("selected");
        open(span.id);
      } },
      el("span", { class: "mono muted" }, time), cover(coverOf(span), { shape: "square" }),
      el("span", {}, el("strong", { dir: "auto" }, entryName(span)),
        el("span", { class: "badges" }, el("small", { class: "muted" }, humanize(span.effective_subject_kind)),
          span.corrected && !span.span_excluded ? badge("edited", "info") : null,
          isHidden(span) ? badge("hidden", "warn") : null,
          span.confidence === "estimated" ? badge("estimated", "warn") : null)),
      el("span", { class: "mono" }, formatDuration((end ?? Date.now()) - span.effective_start_utc_ms)));
    return el("li", {}, node);
  }

  // Opened groups, by the id of their oldest entry; kept across reloads.
  const opened = new Set();
  function groupRow({ items, start }) {
    if (items.length === 1) return row(items[0]);
    const id = items.at(-1).id;
    const running = items.some((span) => span.effective_end_utc_ms === null);
    const end = Math.max(...items.map(endOf));
    const entries = el("ul", { class: "history-list history-group" });
    const node = el("button", { type: "button", class: "history-entry" + (isHidden(items[0]) ? " is-hidden" : "") },
      el("span", { class: "mono muted" }, clock(start) + " – " + (running ? "now" : clock(end))), cover(coverOf(items[0]), { shape: "square" }),
      el("span", {}, el("strong", { dir: "auto" }, entryName(items[0])),
        el("span", { class: "badges" }, el("small", { class: "muted" }, humanize(items[0].effective_subject_kind)),
          badge(items.length + " entries"),
          items.some((span) => span.corrected && !span.span_excluded) ? badge("edited", "info") : null,
          isHidden(items[0]) ? badge("hidden", "warn") : null)),
      el("span", { class: "mono" }, formatDuration(coveredMs(items))));
    const show = (open) => {
      node.setAttribute("aria-expanded", String(open));
      entries.replaceChildren(...(open ? items.map(row) : []));
    };
    node.addEventListener("click", () => {
      if (!opened.delete(id)) opened.add(id);
      show(opened.has(id));
    });
    show(opened.has(id) || items.some((span) => span.id === selected));
    return el("li", {}, node, entries);
  }

  const own = ownActivities();
  view = mountView(container, {
    title: "History",
    toolbar: [labeled("Show", type), labeled("Period", period), custom, labeled("Search", search),
      el("label", { class: "field check" }, hidden, el("span", {}, "Show hidden")),
      el("label", { class: "field check", title: "Apps and websites in front for less than 5 seconds. They are no longer recorded; older ones still count in totals and reports." },
        short, el("span", {}, "Show quick switches"))],
    async load(out) {
      const [from_ms, to_ms] = range();
      const [page, timers, known] = await Promise.all([
        api.spans({ kind: state.type || null, from_ms, to_ms, search: state.search || null,
          shown_only: !state.hidden, active_only: true, skip_short: !state.short, limit: PAGE, offset: state.offset }),
        api.spans({ kind: "custom", status: "open", limit: 50 }),
        api.subjects({ kind: "custom", limit: 100 }),
      ]);
      own.update(timers.items, known.items);
      out.append(own.node);
      if (!page.items.length) {
        out.append(emptyState("Nothing here", state.search || state.type ? "Try another search, type or period." : "Your activity in this period will appear here."));
      }
      const days = new Map();
      for (const span of page.items) {
        const name = dayName.format(new Date(span.effective_start_utc_ms));
        if (!days.has(name)) days.set(name, []);
        days.get(name).push(span);
      }
      for (const [name, spans] of days) {
        out.append(el("h2", { class: "history-day" }, name),
          withCredit(el("div", {}, el("ul", { class: "history-list" }, groupEntries(spans).map(groupRow)))));
      }
      if (page.total > PAGE || state.offset) {
        out.append(pager({ offset: page.offset, limit: PAGE, total: page.total, onChange: (offset) => {
          state.offset = offset;
          close();
          view.reload();
        } }));
      }
    },
  });
  container.classList.add("with-detail");
  container.append(detail);
}
