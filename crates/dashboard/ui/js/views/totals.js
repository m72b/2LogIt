import { api } from "../api.js";
import { badge, el, emptyState, labeled, select, table } from "../dom.js";
import { dateInputToMs, formatDuration, humanize, startOfTodayMs } from "../format.js";
import { mountView } from "../view.js";

const state = { range: "today", group: "kind", from: "", to: "" };

function resolveRange() {
  if (state.range === "today") return { from: startOfTodayMs(), to: startOfTodayMs(1) };
  if (state.range === "7d") return { from: Date.now() - 7 * 86400000, to: Date.now() };
  const from = dateInputToMs(state.from);
  const to = dateInputToMs(state.to, 1); // "to" date is inclusive
  if (from === null || to === null) throw { code: "bad_request", message: "Pick both a from and a to date." };
  if (to <= from) throw { code: "bad_request", message: "The to date must not be before the from date." };
  return { from, to };
}

export function totals(container) {
  const range = select(
    [["today", "Today"], ["7d", "Last 7 days"], ["custom", "Custom"]],
    state.range,
  );
  const from = el("input", { type: "date", value: state.from });
  const to = el("input", { type: "date", value: state.to });
  const group = select([["kind", "Kind"], ["subject", "Subject"]], state.group);
  const custom = el("span", { class: "inline" }, labeled("From", from), labeled("To", to));
  custom.hidden = state.range !== "custom";

  let view;
  const apply = () => {
    state.range = range.value;
    state.group = group.value;
    state.from = from.value;
    state.to = to.value;
    custom.hidden = state.range !== "custom";
    view.reload();
  };
  for (const c of [range, group, from, to]) c.addEventListener("change", apply);

  view = mountView(container, {
    title: "Totals",
    toolbar: [labeled("Range", range), custom, labeled("Group by", group)],
    async load(out) {
      const r = resolveRange();
      const result = await api.totals({ from_ms: r.from, to_ms: r.to, group_by: state.group, limit: 500 });
      if (result.rows.length === 0) {
        out.append(
          emptyState(
            "No activity in this range",
            "Totals appear once spans have been recorded. Tracking starts in a later feature; the demo seed tool can fill the database for testing.",
          ),
        );
        return;
      }
      const columns = [
        {
          label: "Metric",
          render: (row) =>
            row.metric === "background_runtime"
              ? el("span", {}, humanize(row.metric), " ", badge("derived", "info"))
              : humanize(row.metric),
        },
      ];
      if (state.group === "subject") columns.push({ label: "Subject", render: (row) => row.subject_name ?? "" });
      columns.push(
        { label: "Total (h:mm:ss)", class: "num", render: (row) => formatDuration(row.total_ms) },
        { label: "Spans", class: "num", render: (row) => row.span_count },
      );
      out.append(table(columns, result.rows));
      if (result.truncated) out.append(el("p", { class: "muted" }, "More rows exist than are shown (largest 500)."));
      out.append(
        el(
          "p",
          { class: "muted" },
          "Background runtime is derived: time an application was running minus the time it was in the foreground. Excluded spans are not counted; open spans count up to now.",
        ),
      );
    },
  });
}