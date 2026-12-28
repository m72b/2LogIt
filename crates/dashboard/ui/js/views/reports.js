import { api } from "../api.js";
import { el, emptyState, labeled, select, table } from "../dom.js";
import { dateInputToMs, formatDuration, formatTime, humanize, startOfTodayMs } from "../format.js";
import { dailyTotals, heatLevel } from "./activity-data.js";
import { mountView } from "../view.js";

const PAGE = 500;
const FILTERS = [
  ["all", "All activity"],
  ["apps", "Apps & websites"],
  ["games", "Games"],
  ["music", "Music"],
  ["shows", "Shows & movies"],
  ["social", "Social"],
  ["other", "Other media"],
  ["custom", "My activities"],
];
const METRICS = [
  ["app_foreground", "Apps"],
  ["game_session", "Games"],
  ["media_playback", "Media"],
  ["custom", "My activities"],
];
const state = { period: "30d", from: "", to: "", category: "all", search: "" };

function resolveRange() {
  const end = startOfTodayMs(1);
  if (state.period === "7d" || state.period === "30d" || state.period === "90d") {
    const days = Number(state.period.slice(0, -1));
    return { from: startOfTodayMs(1 - days), to: end };
  }
  if (state.period === "year") return { from: +new Date(new Date().getFullYear(), 0, 1), to: end };
  const from = dateInputToMs(state.from);
  const to = dateInputToMs(state.to, 1);
  if (from === null || to === null || to <= from) throw { code: "bad_request", message: "Choose a valid date range." };
  return { from, to };
}

function socialName(name) {
  return /\b(instagram|facebook|tiktok|snapchat|reddit|discord|whatsapp|telegram|pinterest|threads|x\.com|twitter)\b/i.test(name || "");
}

function categoryFor({ subject_kind: kind, metric, subject_name: name }, categoryName) {
  if ((categoryName.toLowerCase().includes("social") || socialName(name)) && ["application", "website"].includes(kind)) return "social";
  if (metric === "custom") return "custom";
  if (metric === "game_session" || kind === "game") return "games";
  if (metric === "app_foreground" || metric === "web_active" || ["application", "website"].includes(kind)) return "apps";
  if (["artist", "music_album", "music_track"].includes(kind)) return "music";
  if (["movie", "tv_show", "tv_episode"].includes(kind)) return "shows";
  return "other";
}

function previousPeriod({ from, to }) {
  const start = new Date(from);
  const end = new Date(to);
  const localDay = (date) => Date.UTC(date.getFullYear(), date.getMonth(), date.getDate()) / 86400000;
  const dayCount = localDay(end) - localDay(start);
  return { from: +new Date(start.getFullYear(), start.getMonth(), start.getDate() - dayCount), to: from };
}

export function reports(container) {
  const period = select([["7d", "Last 7 days"], ["30d", "Last 30 days"], ["90d", "Last 90 days"], ["year", "This year"], ["custom", "Custom range"]], state.period);
  const from = el("input", { type: "date", value: state.from });
  const to = el("input", { type: "date", value: state.to });
  const custom = el("span", { class: "inline report-custom-range" }, labeled("From", from), labeled("To", to));
  custom.hidden = state.period !== "custom";
  let view;
  const applyRange = () => {
    state.period = period.value;
    state.from = from.value;
    state.to = to.value;
    custom.hidden = state.period !== "custom";
    view.reload();
  };
  for (const control of [period, from, to]) control.addEventListener("change", applyRange);

  view = mountView(container, { title: "Reports", toolbar: [labeled("Period", period), custom], async load(out) {
    const range = resolveRange();
    const previous = previousPeriod(range);
    const [ranking, totals, priorTotals, categories, days] = await Promise.all([
      api.reportTotals({ from_ms: range.from, to_ms: range.to, group_by: "subject", limit: PAGE }),
      api.reportTotals({ from_ms: range.from, to_ms: range.to, group_by: "kind" }),
      api.reportTotals({ from_ms: previous.from, to_ms: previous.to, group_by: "kind" }),
      api.categories(),
      dailyTotals(range.from, range.to, "report"),
    ]);
    const categoryNames = new Map(categories.map((category) => [category.id, category.name]));
    const rows = ranking.rows.map((row) => {
      const categoryName = categoryNames.get(row.category_id) || "";
      return {
        ...row,
        name: row.subject_name || "Unknown activity",
        type: humanize(row.subject_kind || row.metric),
        category: categoryFor(row, categoryName),
        categoryName,
      };
    });
    const priorByMetric = new Map(priorTotals.rows.map((row) => [row.metric, row.total_ms]));
    const reportByMetric = new Map(totals.rows.map((row) => [row.metric, row.total_ms]));
    const summaries = el("section", { class: "report-metrics" }, ...METRICS.map(([metric, label]) => {
      const current = reportByMetric.get(metric) || 0;
      const prior = priorByMetric.get(metric) || 0;
      const delta = prior > 0 ? Math.round(((current - prior) / prior) * 100) : null;
      return el("article", { class: "metric-card" },
        el("span", { class: "metric-label" }, label),
        el("strong", { class: "metric-value mono" }, formatDuration(current)),
        el("span", { class: "metric-foot" }, delta === null ? "No activity in previous period" : `${delta > 0 ? "+" : ""}${delta}% vs ${formatDuration(prior)} in previous period`),
      );
    }));
    const activeDays = [...days.values()].filter((duration) => duration > 0).length;
    const dailyRows = Array.from(days, ([key, duration]) => ({ key, duration }));
    const heatCells = dailyRows.map(({ key, duration }) => {
      const label = `${key} · ${formatDuration(duration)}`;
      return el("span", { class: `heatmap-cell heat-${heatLevel(duration)}`, title: label, role: "img", "aria-label": label });
    });
    const trendRows = dailyRows.length > 90
      ? Array.from({ length: Math.ceil(dailyRows.length / 7) }, (_, i) => ({
        key: dailyRows[i * 7].key,
        duration: dailyRows.slice(i * 7, i * 7 + 7).reduce((sum, day) => sum + day.duration, 0),
      }))
      : dailyRows;
    const maxTrend = Math.max(1, ...trendRows.map((day) => day.duration));
    const top = rows[0];
    const feature = el("section", { class: "report-feature surface-card" },
      el("div", { class: "report-feature-art" }, el("span", { class: "eyebrow" }, "Your highlight"), top ? el("strong", { class: "mono" }, formatDuration(top.total_ms)) : null),
      el("div", { class: "report-feature-copy" },
        el("p", { class: "eyebrow" }, top ? top.type : "Your activity"),
        el("h2", {}, top ? top.name : "A clearer view of your time"),
        el("p", { class: "muted" }, top ? `${top.span_count.toLocaleString()} ${top.category === "music" ? "plays" : "sessions"} in this period.` : "Your reports will take shape as activity is recorded."),
      ),
    );
    const chart = el("section", { class: "surface-card report-chart" },
      el("div", { class: "section-heading" }, el("div", {}, el("p", { class: "eyebrow" }, "Activity trend"), el("h2", {}, "Time tracked")), el("span", { class: "muted" }, `${activeDays} active days`)),
      el("div", { class: "report-trend" }, ...trendRows.map((day) => el("span", { class: `report-bar heat-${day.duration === 0 ? 0 : day.duration / maxTrend < 0.25 ? 1 : day.duration / maxTrend < 0.5 ? 2 : day.duration / maxTrend < 0.75 ? 3 : 4}`, title: `${day.key} · ${formatDuration(day.duration)}`, style: `height:${Math.max(day.duration ? 5 : 2, day.duration / maxTrend * 100)}%` }))),
      el("div", { class: "trend-labels" }, el("span", { class: "mono" }, trendRows[0]?.key || ""), el("span", { class: "mono" }, trendRows.at(-1)?.key || "")),
      el("div", { class: "section-heading heatmap-heading" }, el("div", {}, el("p", { class: "eyebrow" }, "Consistency"), el("h2", {}, "Activity by day"))),
      el("div", { class: "report-heatmap" }, heatCells.length ? heatCells : el("span", { class: "muted" }, "No activity in this period.")),
      el("div", { class: "heatmap-legend" }, "Less", ...[1, 2, 3, 4].map((level) => el("span", { class: `heatmap-cell heat-${level}` })), "More"),
    );
    const search = el("input", { type: "search", placeholder: "Search tracked activity", value: state.search, "aria-label": "Search tracked activity" });
    const tableHost = el("div", { class: "report-table-host", id: "report-activity", role: "tabpanel", tabIndex: 0 });
    const renderRows = () => {
      tableHost.setAttribute("aria-labelledby", `report-tab-${state.category}`);
      const filtered = rows.filter((row) => (state.category === "all" || row.category === state.category) && row.name.toLowerCase().includes(state.search.toLowerCase()));
      tableHost.replaceChildren(filtered.length ? table([
        { label: "Activity", render: (row) => el("div", { class: "report-item" }, el("span", { class: "activity-dot" }), el("span", {}, el("strong", {}, row.name), el("small", { class: "muted" }, row.categoryName || row.type))) },
        { label: "Type", render: (row) => (row.category === "custom" ? "My activity" : humanize(row.category)) },
        { label: "Time", class: "num mono", render: (row) => formatDuration(row.total_ms) },
        { label: state.category === "music" ? "Plays" : state.category === "all" ? "Sessions / plays" : "Sessions", class: "num", render: (row) => row.span_count.toLocaleString() },
        { label: "Last active", class: "nowrap mono", render: (row) => row.last_active_ms === null ? "–" : formatTime(row.last_active_ms).slice(0, 16) },
      ], filtered) : emptyState("No matching activity", "Try another category or search term."));
      if (ranking.truncated) tableHost.append(el("p", { class: "muted" }, `Search and filters cover the top ${PAGE} activity entries for this period.`));
    };
    const buttons = FILTERS.map(([key, label]) => {
      const active = state.category === key;
      const tab = el("button", { type: "button", class: `report-tab${active ? " active" : ""}`, role: "tab", id: `report-tab-${key}`,
        "aria-controls": "report-activity", "aria-selected": String(active), tabIndex: active ? 0 : -1, onclick: () => {
        state.category = key;
        for (const button of buttons) {
          button.classList.toggle("active", button === tab);
          button.setAttribute("aria-selected", String(button === tab));
          button.tabIndex = button === tab ? 0 : -1;
        }
        renderRows();
      } }, label);
      return tab;
    });
    const categoryTabs = el("div", { class: "report-tabs", role: "tablist", "aria-label": "Activity category", onkeydown: (event) => {
      const i = buttons.indexOf(event.target);
      const next = { ArrowLeft: (i + buttons.length - 1) % buttons.length, ArrowRight: (i + 1) % buttons.length, Home: 0, End: buttons.length - 1 }[event.key];
      if (next === undefined || i === -1) return;
      event.preventDefault();
      buttons[next].focus();
      buttons[next].click();
    } }, buttons);
    search.addEventListener("input", () => { state.search = search.value; renderRows(); });
    renderRows();
    out.append(
      summaries,
      el("div", { class: "report-grid" }, feature, chart),
      el("section", { class: "surface-card report-table-card" },
        el("div", { class: "section-heading" }, el("div", {}, el("p", { class: "eyebrow" }, "Your library"), el("h2", {}, "Tracked activity")), search),
        categoryTabs,
        tableHost,
      ),
    );
  }});
}
