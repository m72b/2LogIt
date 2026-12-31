// "The same game?": games of the list whose names match, for example one
// 2LogIt found itself and one imported from GameLobbies. Only names already
// on the page are compared; nothing is merged without a click.
import { api, describeError } from "../api.js";
import { el } from "../dom.js";
import { formatDuration } from "../format.js";

const DISMISSED = "2logit.different-games";
const MAX_SHOWN = 5;
const EDITION = /\s(?:game of the year|goty|digital deluxe|deluxe|definitive|complete|ultimate|gold|standard|premium)\sedition$/;

/** The name without case, accents, punctuation, trademark signs and edition. */
export function plainName(name) {
  return name
    .replace(/[™®©]/g, "")
    .normalize("NFKD")
    .replace(/[\u0300-\u036f]/g, "")
    .normalize("NFC")
    .toLowerCase()
    .replace(/&/g, " and ")
    .replace(/['’]/g, "")
    .replace(/[^\p{L}\p{N}]+/gu, " ")
    .trim()
    .replace(EDITION, "");
}

function dismissed() {
  try {
    const list = JSON.parse(localStorage.getItem(DISMISSED));
    return new Set(Array.isArray(list) ? list : []);
  } catch {
    return new Set();
  }
}

const pairKey = (a, b) => [a.canonical_key, b.canonical_key].sort().join("|");

/** [[keep, other], ...]: matching games, the most played one first. */
export function sameNamePairs(games, skip = dismissed()) {
  const byName = new Map();
  for (const game of [...games].sort((a, b) => b.total_ms - a.total_ms)) {
    const name = plainName(game.name);
    if (!name) continue;
    if (!byName.has(name)) byName.set(name, []);
    byName.get(name).push(game);
  }
  return [...byName.values()].flatMap(([first, ...others]) =>
    others.filter((other) => !skip.has(pairKey(first, other))).map((other) => [first, other]));
}

const SOURCES = { gamelobby: "GameLobbies", "windows.apps": "2LogIt" };
const describe = (game) =>
  el("span", {}, el("strong", { dir: "auto" }, game.name),
    ` ${formatDuration(game.total_ms)}, from ${game.sources.map((s) => SOURCES[s] || s).join(" and ")}`);

/** The panel, or null without suggestions. onMerged(text) after a merge. */
export async function sameGamesPanel(games, onMerged) {
  const panel = el("section", { class: "panel", "aria-label": "Possible duplicates" },
    el("h2", {}, "The same game?"),
    el("p", { class: "muted" }, "These have matching names. Merged, both count as one game under the first name. You can separate them again later."));

  function card(keep, other) {
    const note = el("p", { class: "notice err", role: "alert", hidden: true });
    const merge = el("button", { type: "button", class: "primary" }, "Merge");
    const different = el("button", { type: "button" }, "Different games");
    const node = el("div", { class: "cand", role: "group", "aria-label": `${keep.name} and ${other.name}` },
      el("div", { class: "cand-facts" }, describe(keep), describe(other)),
      el("div", { class: "cand-actions" }, merge, different),
      note);
    merge.addEventListener("click", async () => {
      merge.disabled = different.disabled = true;
      try {
        await api.editHistory({ action: "merge", subject_id: other.subject_id, into_subject_id: keep.subject_id });
        onMerged(`Both entries now count as ${keep.name}.`);
      } catch (err) {
        const d = describeError(err);
        note.textContent = `${d.title}: ${d.text}`;
        note.hidden = false;
        merge.disabled = different.disabled = false;
      }
    });
    different.addEventListener("click", () => {
      try {
        localStorage.setItem(DISMISSED, JSON.stringify([...dismissed(), pairKey(keep, other)]));
      } catch {
        // Not saved: the question comes back next time.
      }
      node.remove();
      if (!panel.querySelector(".cand")) panel.remove();
    });
    return node;
  }

  let shown = 0;
  for (const [first, second] of sameNamePairs(games)) {
    if (shown === MAX_SHOWN) break;
    // A game with merged entries has to be the one that stays.
    const [a, b] = await Promise.all([first, second].map((g) => api.subjects({ merged_into: g.subject_id, limit: 1, offset: 0 })));
    if (a.items.length && b.items.length) continue;
    shown++;
    panel.append(b.items.length ? card(second, first) : card(first, second));
  }
  return panel.querySelector(".cand") ? panel : null;
}
