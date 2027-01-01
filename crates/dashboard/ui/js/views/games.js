import { api, describeError } from "../api.js";
import { backdropOf, cover } from "../covers.js";
import { badge, el, emptyState, labeled, pager, select, table } from "../dom.js";
import { dateInputToMs, dayText, formatDuration, formatHours, formatTime, startOfTodayMs } from "../format.js";
import { icon } from "../icons.js";
import { markControl, smallStars, statusFilter } from "../marks.js";
import { setGamesBadge } from "../nav-badge.js";
import { focusTitle, mountView } from "../view.js";
import { mergeSection } from "./merge.js";
import { sameGamesPanel } from "./same-games.js";

const PAGE = 50;
const MAX_DAYS = 400; // the engine's limit for one games_daily request
const state = { search: "", status: null, offset: 0, range: "7d", from: "", to: "", game: "", gameName: "" };

// One-shot message shown after an answer (the view reloads after each one).
let pendingNotice = null;

const SOURCE_NAMES = { "windows.apps": "2LogIt", gamelobby: "GameLobbies" };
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

/** All games, or the page of one ({subject_id | id, name}). */
export function games(container, target) {
  state.game = target ? String(target.id) : "";
  state.gameName = target ? target.name : "";
  const search = el("input", { type: "search", placeholder: "Search games", value: state.search, maxLength: 100 });
  search.setAttribute("aria-label", "Search games");
  const status = statusFilter("game", state.status, (value) => {
    state.status = value;
    state.offset = 0;
    view.reload();
  });
  const statusField = labeled("Status", status);
  const range = select(
    [["today", "Today"], ["7d", "Last 7 days"], ["30d", "Last 30 days"], ["custom", "Custom"]],
    state.range,
  );
  range.setAttribute("aria-label", "Days");
  const from = el("input", { type: "date", value: state.from });
  const to = el("input", { type: "date", value: state.to });
  const custom = el("span", { class: "inline" }, labeled("From", from), labeled("To", to));
  custom.hidden = state.range !== "custom";

  let view;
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
    custom.hidden = state.range !== "custom";
    view.reload();
  };
  for (const c of [range, from, to]) c.addEventListener("change", applyDaily);

  const openGame = (game) => {
    state.game = game ? String(game.subject_id) : "";
    state.gameName = game ? game.name : "";
    window.scrollTo(0, 0);
    view.reload();
    focusTitle(container);
  };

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
        state.search || state.status || state.offset > 0
          ? emptyState("No games match", "Change the search or go back a page.")
          : emptyState(
              "No games yet",
              "Games appear here once 2LogIt (or GameLobbies, see Settings) has recorded play. You can also mark an application as a game in Subjects.",
            ),
      );
    } else {
      parts.push(
        el("div", { class: "wall" }, page.items.map((g) => el("button", { type: "button", class: "card", onclick: () => openGame(g) },
          cover({ kind: "game", name: g.name, id: g.subject_id }, { title: true }),
          el("strong", { dir: "auto", title: g.name }, g.name),
          el("small", { class: "muted" }, g.playing_now ? "Playing now" : [formatHours(g.total_ms), g.last_played_utc_ms === null ? "" : dayText(g.last_played_utc_ms)].filter(Boolean).join(", ")),
          smallStars(g.rating)))),
      );
    }
    if (page.total > PAGE || state.offset) parts.push(pager({ offset: page.offset, limit: PAGE, total: page.total, onChange: go }));
    return parts;
  }

  /** The top of one game's page: cover, figures and where they come from. */
  function gameHero(game) {
    const item = { kind: "game", name: game.name, id: game.subject_id };
    const picture = cover(item, { title: true });
    const backdrop = backdropOf(item, picture);
    const fact = (label, value) => el("div", {}, el("dt", {}, label), el("dd", {}, value));
    return [backdrop, el("section", { class: "title-hero" }, picture, el("div", {},
      el("span", { class: "badges" }, badge("Game", "info"), game.playing_now ? badge("Playing now", "ok") : null, ...game.sources.map((s) => badge(SOURCE_NAMES[s] || s))),
      el("p", { class: "title-name", dir: "auto", "aria-hidden": "true" }, game.name),
      el("dl", { class: "hero-stats", title: "Total play counts every session once, even if two sources saw it. Active play is time the game was in front; it is only known for games 2LogIt detected itself." },
        fact("Total play", formatHours(game.total_ms)), game.active_ms > 0 ? fact("Active play", formatHours(game.active_ms)) : null,
        fact("Sessions", game.session_count.toLocaleString()), fact("Last played", game.last_played_utc_ms === null ? "–" : dayText(game.last_played_utc_ms))),
      markControl({ kind: "game", mark: game, save: (status, rating) => api.setMark(game.subject_id, status, rating) })))];
  }

  async function dailySection() {
    const head = el("div", { class: "section-head" }, el("h2", {}, "Play by day"), el("div", { class: "toolbar" }, range, custom));
    const parts = [head];
    if (state.game) {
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

  const back = el("button", { type: "button", class: "back-button", hidden: true, onclick: () => openGame(null) }, icon("left"), "Games");
  view = mountView(container, {
    title: "Games",
    back,
    toolbar: [search, statusField],
    async load(out) {
      const [candidates, page, everyGame] = await Promise.all([
        api.gameCandidates(),
        api.games({ search: state.search || null, status: state.status, limit: PAGE, offset: state.offset }),
        api.games({ limit: 500, offset: 0 }),
      ]);
      setGamesBadge(candidates.length);
      if (!back.isConnected) return; // another page was opened meanwhile
      const wanted = (list) => list.items.find((g) => String(g.subject_id) === state.game);
      let game = state.game ? wanted(everyGame) : null;
      // In a very long list the game may be further back.
      if (state.game && !game) game = wanted(await api.games({ search: Array.from(state.gameName).slice(0, 100).join(""), limit: 500, offset: 0 }));
      if (!back.isConnected) return;
      container.querySelector("h1").textContent = game ? game.name : "Games";
      back.hidden = !game;
      search.hidden = Boolean(game);
      statusField.hidden = Boolean(game);
      container.classList.toggle("is-title", Boolean(game));
      if (!game) state.game = state.gameName = "";
      if (pendingNotice) {
        out.append(el("p", { class: pendingNotice.kind === "ok" ? "notice ok" : "notice err", role: "status" }, pendingNotice.text));
        pendingNotice = null;
      }
      if (game) {
        out.append(...gameHero(game), el("section", {}, ...(await dailySection())));
        return;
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
    },
  });
  function go(offset) {
    state.offset = offset;
    view.reload();
  }
}
