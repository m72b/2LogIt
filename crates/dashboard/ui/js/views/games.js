import { api, describeError } from "../api.js";
import { badge, el, emptyState, labeled, pager, select, table } from "../dom.js";
import { dateInputToMs, formatDuration, formatTime, startOfTodayMs } from "../format.js";
import { setGamesBadge } from "../nav-badge.js";
import { mountView } from "../view.js";
import { mergeSection } from "./merge.js";
import { sameGamesPanel } from "./same-games.js";

const PAGE = 50;
const MAX_DAYS = 400; // the engine's limit for one games_daily request
const state = { search: "", offset: 0, range: "7d", from: "", to: "", game: "", gameName: "" };

// One-shot message shown after an answer (the view reloads after each one).
let pendingNotice = null;

const SOURCE_NAMES = { "windows.apps": "2LogIt", gamelobby: "Game Lobby" };
const SIGNALS = {
  fullscreen: ["Full screen", "It ran in exclusive full screen while in front."],
  game_folder: ["Game folder", "Its program file lives in a typical game library folder (Steam, Epic, ...)."],
  manual: ["Marked by you", "You marked it as a game."],
};

const plural = (n, one, many) => `${n} ${n === 1 ? one : many}`;
const sourceBadges = (sources) =>
  el("span", { class: "badges" }, sources.map((s) => badge(SOURCE_NAMES[s] || s, "info")));

function resolveRange() {
  if (state.range === "today") return { from: startOfTodayMs(), to: startOfTodayMs(1) };
  if (state.range === "7d") return { from: startOfTodayMs(-6), to: startOfTodayMs(1) };
  if (state.range === "30d") return { from: startOfTodayMs(-29), to: startOfTodayMs(1) };
  const from = dateInputToMs(state.from);
  const to = dateInputToMs(state.to, 1); // the "to" date is inclusive
  if (from === null || to === null) throw { code: "bad_request", message: "Pick both a from and a to date." };
  if (to <= from) throw { code: "bad_request", message: "The to date must not be before the from date." };
  if (Math.round((to - from) / 86400000) > MAX_DAYS) {
    throw { code: "bad_request", message: `Pick at most ${MAX_DAYS} days at a time.` };
  }
  return { from, to };
}

export function games(container) {
  const search = el("input", { type: "search", placeholder: "Search games", value: state.search, maxLength: 100 });
  const range = select(
    [["today", "Today"], ["7d", "Last 7 days"], ["30d", "Last 30 days"], ["custom", "Custom"]],
    state.range,
  );
  const from = el("input", { type: "date", value: state.from });
  const to = el("input", { type: "date", value: state.to });
  const custom = el("span", { class: "inline" }, labeled("From", from), labeled("To", to));
  custom.hidden = state.range !== "custom";
  const gameFilter = select([["", "All games"]], "");

  let view;
  let scrollToDaily = false;
  const applySearch = () => {
    state.search = search.value.trim();
    state.offset = 0;
    view.reload();
  };
  search.addEventListener("keydown", (e) => {
    if (e.key === "Enter") applySearch();
  });
  search.addEventListener("search", applySearch); // the clear button
  const applyDaily = () => {
    state.range = range.value;
    state.from = from.value;
    state.to = to.value;
    state.game = gameFilter.value;
    state.gameName = state.game ? gameFilter.selectedOptions[0].textContent : "";
    custom.hidden = state.range !== "custom";
    view.reload();
  };
  for (const c of [range, from, to, gameFilter]) c.addEventListener("change", applyDaily);

  const showDays = (game) => {
    state.game = String(game.subject_id);
    state.gameName = game.name;
    scrollToDaily = true;
    view.reload();
  };

  function fillGameFilter(all) {
    const options = [["", "All games"], ...all.map((g) => [String(g.subject_id), g.name])];
    // A game picked from a later page of a long list is still offered.
    if (state.game && !options.some(([v]) => v === state.game)) options.push([state.game, state.gameName || `Game #${state.game}`]);
    gameFilter.replaceChildren(...options.map(([v, text]) => el("option", { value: v }, text)));
    gameFilter.value = state.game;
  }

  // ---- needs your answer ----

  function candidateCard(c, allGames, ctx) {
    const slot = el("div", {});
    const msg = el("p", { class: "notice err", role: "alert", hidden: true });
    const fail = (text) => {
      msg.textContent = text;
      msg.hidden = false;
    };
    const stem = c.exe_name.replace(/\.exe$/i, "");
    const nameInput = el("input", {
      type: "text",
      value: c.suggested_name || stem,
      maxLength: 100,
      "aria-label": `Name of the game for ${c.exe_name}`,
    });
    const yes = el("button", { type: "button", class: "primary" }, "It's a game");
    const same = el("button", { type: "button" }, "Same as…");
    const no = el("button", { type: "button" }, "Not a game");
    const controls = [nameInput, yes, same, no];
    const setBusy = (busy) => {
      for (const b of controls) b.disabled = busy;
      for (const b of slot.querySelectorAll("button, select")) b.disabled = busy;
    };

    async function answer(body, okText) {
      msg.hidden = true;
      setBusy(true);
      try {
        await api.answerGameCandidate(c.id, body);
        pendingNotice = { kind: "ok", text: okText };
        ctx.reload();
      } catch (err) {
        const d = describeError(err);
        if (err && (err.code === "conflict" || err.code === "not_found")) {
          pendingNotice = { kind: "err", text: `${c.exe_name}: ${d.title}. ${d.text}` };
          ctx.reload();
          return;
        }
        setBusy(false);
        fail(`${d.title}: ${d.text}`);
      }
    }

    yes.addEventListener("click", () => {
      const name = nameInput.value.trim();
      if (!name) {
        fail("Enter the game's name first.");
        nameInput.focus();
        return;
      }
      slot.replaceChildren();
      answer({ kind: "game", name }, `${name} was added to your games.`);
    });

    same.addEventListener("click", () => {
      msg.hidden = true;
      if (allGames.length === 0) {
        fail("There are no games yet to link this to. Answer \"It's a game\" instead.");
        return;
      }
      const pick = select([["", "Choose a game…"], ...allGames.map((g) => [String(g.subject_id), g.name])], "");
      pick.setAttribute("aria-label", `Existing game that ${c.exe_name} belongs to`);
      const link = el("button", { type: "button", class: "primary" }, "Link");
      const cancel = el("button", { type: "button" }, "Cancel");
      cancel.addEventListener("click", () => slot.replaceChildren());
      link.addEventListener("click", () => {
        if (!pick.value) {
          fail("Choose which game this belongs to.");
          return;
        }
        const target = pick.selectedOptions[0].textContent;
        slot.replaceChildren();
        answer({ kind: "same_as", game_subject_id: Number(pick.value) }, `${c.exe_name} now counts as ${target}.`);
      });
      slot.replaceChildren(el("div", { class: "cand-actions" }, el("span", { class: "muted" }, `${c.exe_name} is another program of:`), pick, link, cancel));
      pick.focus();
    });

    no.addEventListener("click", () => {
      msg.hidden = true;
      const cancel = el("button", { type: "button" }, "Cancel");
      const confirm = el("button", { type: "button", class: "danger" }, "Not a game");
      cancel.addEventListener("click", () => slot.replaceChildren());
      confirm.addEventListener("click", () => {
        slot.replaceChildren();
        answer({ kind: "not_game" }, `${c.exe_name} is not a game. 2LogIt will not ask about it again.`);
      });
      slot.replaceChildren(
        el(
          "div",
          { class: "confirm-box", role: "alertdialog", "aria-label": `Confirm ${c.exe_name} is not a game` },
          el("p", { class: "empty-title" }, `${c.exe_name} is not a game?`),
          el(
            "p",
            {},
            `The ${formatDuration(c.provisional_ms)} recorded for it so far stays hidden from your totals and 2LogIt will not ask about it again.`,
          ),
          el("div", { class: "toolbar" }, confirm, cancel),
        ),
      );
      cancel.focus();
    });

    const [signalText, signalHelp] = SIGNALS[c.signal] || [c.signal, ""];
    return el(
      "div",
      { class: "cand" },
      el(
        "div",
        { class: "cand-head" },
        el("span", { class: "exe mono" }, c.exe_name),
        c.suggested_name ? el("span", { class: "muted" }, `looks like ${c.suggested_name}`) : null,
        el("span", { title: signalHelp }, badge(signalText, "warn")),
      ),
      el(
        "div",
        { class: "cand-facts" },
        el("span", {}, `First seen ${formatTime(c.first_seen_utc_ms)}`),
        el("span", {}, `Played so far ${formatDuration(c.provisional_ms)} in ${plural(c.provisional_sessions, "session", "sessions")} (hidden from totals until you answer)`),
      ),
      el("div", { class: "cand-actions" }, nameInput, yes, same, no),
      slot,
      msg,
    );
  }

  function candidatesPanel(candidates, allGames, ctx) {
    return el(
      "section",
      { class: "panel", "aria-label": "Needs your answer" },
      el("h2", {}, `Needs your answer (${candidates.length})`),
      el(
        "p",
        { class: "muted" },
        candidates.length === 1
          ? "2LogIt noticed a program that may be a game."
          : "2LogIt noticed programs that may be games.",
        " Tell it which are games so their play time counts.",
      ),
      candidates.map((c) => candidateCard(c, allGames, ctx)),
    );
  }

  // ---- lists ----

  function summarySection(page) {
    const parts = [el("div", { class: "section-head" }, el("h2", {}, "Your games"), el("span", { class: "muted" }, plural(page.total, "game", "games")))];
    if (page.items.length === 0) {
      parts.push(
        state.search || state.offset > 0
          ? emptyState("No games match", "Change the search or go back a page.")
          : emptyState(
              "No games yet",
              "Games appear here once 2LogIt (or Game Lobby, see Settings) has recorded play. You can also mark an application as a game in Subjects.",
            ),
      );
    } else {
      parts.push(
        table(
          [
            {
              label: "Game",
              render: (g) => el("span", {}, g.name, g.playing_now ? [" ", badge("playing now", "ok")] : null),
            },
            { label: "Total play", class: "num", render: (g) => formatDuration(g.total_ms) },
            { label: "Active play", class: "num", render: (g) => (g.active_ms > 0 ? formatDuration(g.active_ms) : "–") },
            { label: "Sessions", class: "num", render: (g) => g.session_count },
            { label: "Last played", class: "nowrap", render: (g) => (g.last_played_utc_ms === null ? "" : formatTime(g.last_played_utc_ms)) },
            { label: "Sources", render: (g) => sourceBadges(g.sources) },
          ],
          page.items,
          { onRowClick: showDays },
        ),
        el(
          "p",
          { class: "muted" },
          "Click a game to list its days. Total play counts every session once, even if two sources saw it. " +
            "Active play is time the game was the foreground window; it is only known for games 2LogIt detected itself.",
        ),
      );
    }
    parts.push(pager({ offset: page.offset, limit: PAGE, total: page.total, onChange: go }));
    return parts;
  }

  async function dailySection() {
    const head = el("div", { class: "section-head" }, el("h2", {}, "Play by day"));
    const parts = [head];
    if (state.game) {
      const all = el("button", { type: "button" }, "Show all games");
      all.addEventListener("click", () => {
        state.game = "";
        state.gameName = "";
        view.reload();
      });
      head.append(el("span", { class: "muted" }, `Only ${state.gameName || `game #${state.game}`}`), all);
      const game = { id: Number(state.game), kind: "game", display_name: state.gameName || `game #${state.game}` };
      parts.push(el("details", { class: "howto" }, el("summary", {}, "Merge with another game"), mergeSection(game, {
        onChanged: (message, kept) => {
          state.game = String(kept.id);
          state.gameName = kept.display_name;
          pendingNotice = { kind: "ok", text: message };
          view.reload();
        },
      })));
    }
    let r;
    try {
      r = resolveRange();
    } catch (err) {
      parts.push(el("p", { class: "notice err", role: "alert" }, err.message));
      return parts;
    }
    let daily;
    try {
      daily = await api.gamesDaily({ from_ms: r.from, to_ms: r.to, subject_id: state.game ? Number(state.game) : null });
    } catch (err) {
      const d = describeError(err);
      parts.push(el("p", { class: "notice err", role: "alert" }, `${d.title}: ${d.text}`));
      return parts;
    }
    if (daily.rows.length === 0) {
      parts.push(emptyState("No play in this period", "Pick a longer range or another game."));
      return parts;
    }
    const total = daily.rows.reduce((sum, row) => sum + row.total_ms, 0);
    head.append(el("span", { class: "muted" }, `${plural(daily.rows.length, "row", "rows")}, ${formatDuration(total)} in total`));
    parts.push(
      table(
        [
          { label: "Day", class: "nowrap", render: (row) => row.local_date },
          { label: "Game", render: (row) => row.name },
          { label: "Play time", class: "num", render: (row) => formatDuration(row.total_ms) },
          { label: "Active", class: "num", render: (row) => (row.active_ms > 0 ? formatDuration(row.active_ms) : "–") },
          { label: "Sessions", class: "num", render: (row) => row.session_count },
          { label: "Sources", render: (row) => sourceBadges(row.sources) },
        ],
        daily.rows,
      ),
    );
    if (daily.truncated) {
      parts.push(el("p", { class: "warn-text" }, "Only the newest rows are shown. Choose a shorter range or one game."));
    }
    return parts;
  }

  view = mountView(container, {
    title: "Games",
    toolbar: [labeled("Search games", search), labeled("Days", range), custom, labeled("Game", gameFilter)],
    async load(out) {
      const [candidates, page, everyGame] = await Promise.all([
        api.gameCandidates(),
        api.games({ search: state.search || null, limit: PAGE, offset: state.offset }),
        api.games({ limit: 500, offset: 0 }),
      ]);
      setGamesBadge(candidates.length);
      fillGameFilter(everyGame.items);
      if (pendingNotice) {
        out.append(el("p", { class: pendingNotice.kind === "ok" ? "notice ok" : "notice err", role: "status" }, pendingNotice.text));
        pendingNotice = null;
      }
      if (candidates.length > 0) out.append(candidatesPanel(candidates, everyGame.items, { reload: () => view.reload() }));
      // Only a help: the page works without it.
      const same = await sameGamesPanel(everyGame.items, (text) => {
        pendingNotice = { kind: "ok", text };
        view.reload();
      }).catch(() => null);
      if (same) out.append(same);
      const daily = el("section", {}, ...(await dailySection()));
      out.append(...summarySection(page), daily);
      if (scrollToDaily) {
        scrollToDaily = false;
        requestAnimationFrame(() => daily.scrollIntoView({ block: "start" }));
      }
    },
  });
  function go(offset) {
    state.offset = offset;
    view.reload();
  }
}
