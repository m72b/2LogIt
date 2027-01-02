// Lists from IMDb, TV Time, MyAnimeList and Goodreads, from the file each site
// gives its users. Nothing is written until the user has picked what to import.
import { api, describeError } from "../api.js";
import { el } from "../dom.js";
import { plainDateText } from "../format.js";
import { icon } from "../icons.js";
import { statusLabel } from "../marks.js";
import { markNav, navigate } from "../navigate.js";
import { mountView } from "../view.js";
import { chooser } from "./letterboxd.js";

const PAGE = 200; // the most the engine imports at once
const STAYS = "A status or rating you set in 2LogIt stays as it is.";

/** when: the label of the period; day: what the date in a row means. */
const SITES = {
  imdb: { name: "IMDb", noun: ["title", "titles"], when: "Rated or added", day: "", steps: [
    "On imdb.com, open “Your ratings” or “Your watchlist” and press “Export”.", "Download the CSV file when it is ready.", "Choose the file below. Ratings and the watchlist are two files: import one, then the other."],
  about: `Movies you rated become Finished, and shows get your rating. Your watchlist becomes Want to watch. IMDb does not say when you watched something. ${STAYS}` },
  tvtime: { name: "TV Time", noun: ["title", "titles"], when: "Watched", day: "Last watched", steps: [
    "Find the ZIP file TV Time sent you when you asked for your data.", "Choose it below. You do not need to unpack it.", "Pick the shows and movies to import."],
  about: `Every episode you watched is added with its day, and your followed shows, show ratings and movies. TV Time is reported to have closed in July 2026, so this needs a file you already have. ${STAYS}` },
  myanimelist: { name: "MyAnimeList", noun: ["title", "titles"], when: "Finished", day: "Finished", steps: [
    "On myanimelist.net, open your list and choose “Export”.", "Pick the anime or the manga list and download it.", "Choose the file below. You do not need to unpack it."],
  about: `Anime is added to Shows and movies, with your status, score and how many episodes you watched. Manga is added to Books. ${STAYS}` },
  goodreads: { name: "Goodreads", noun: ["book", "books"], when: "Read", day: "Read", steps: [
    "On goodreads.com, open My Books, then “Import and export”.", "Press “Export Library” and download the file.", "Choose it below and pick the books to import."],
  about: `Books are added with your shelf, rating, pages and the day you finished them. ${STAYS}` },
};
const KINDS = [["movie", "Movies"], ["show", "Shows"], ["book", "Books"]];

/** "Watching, 12 of 24 episodes", "Finished, March 1, 2024". */
function rowText(item, site) {
  const parts = [];
  const status = statusLabel(item.kind, item.status);
  if (status) parts.push(status);
  if (item.episodes) parts.push(item.total ? `${item.episodes.toLocaleString()} of ${item.total.toLocaleString()} episodes` : `${item.episodes.toLocaleString()} ${item.episodes === 1 ? "episode" : "episodes"}`);
  else if (site.day && item.dates.length) parts.push(plainDateText(item.dates[item.dates.length - 1]));
  return parts.join(", ") || "No status";
}

/** source: "imdb", "tvtime", "myanimelist" or "goodreads". */
export function listImport(container, source) {
  const site = SITES[source];
  if (!site) {
    navigate("import");
    return;
  }
  markNav("import");
  const back = el("button", { type: "button", class: "back-button", onclick: () => navigate("import") }, icon("left"), "Import");
  mountView(container, { title: site.name, back, async load(out) {
    await api.status(); // says so when the engine is not running
    const found = el("div", {});
    const note = el("p", { class: "notice", role: "status", hidden: true });
    const say = (text, kind) => {
      note.className = `notice ${kind}`;
      note.textContent = text;
      note.hidden = false;
    };
    const count = (n) => `${n.toLocaleString()} ${site.noun[n === 1 ? 0 : 1]}`;
    function list({ items, skipped }) {
      const rows = items.map((item) => ({ movie: item, checked: true, fits: (inside) => item.dates.some(inside), cell: el("span", { class: "muted" }, rowText(item, site)) }));
      const kinds = KINDS.filter(([kind]) => items.some((item) => item.kind === kind));
      const left = skipped ? el("p", { class: "muted" }, `${skipped.toLocaleString()} ${skipped === 1 ? "entry" : "entries"} in the file ${skipped === 1 ? "has" : "have"} no place in 2LogIt and ${skipped === 1 ? "is" : "are"} not listed${source === "imdb" ? " (such as single episodes and games)" : ""}.`) : null;
      found.replaceChildren(...[left, ...chooser(rows, { period: true, when: site.when, noun: site.noun, kinds: kinds.length > 1 ? kinds : null, busyText: "Importing…", buttons: () => [{
        node: el("button", { type: "button", class: "primary" }), text: (n) => `Import ${count(n)}`, async work(picked) {
          const sum = { added: 0, updated: 0, unchanged: 0 };
          for (let i = 0; i < picked.length; i += PAGE) {
            const part = await api.importListFile(source, picked.slice(i, i + PAGE).map((row) => row.movie.key));
            for (const key of Object.keys(sum)) sum[key] += part[key];
          }
          found.replaceChildren();
          say(`Done. ${count(sum.added)} added, ${sum.updated.toLocaleString()} updated, ${sum.unchanged.toLocaleString()} already here.`, "ok");
        },
      }] })].filter(Boolean));
    }
    const choose = el("button", { type: "button", class: "primary" }, "Choose file…");
    choose.addEventListener("click", async () => {
      choose.disabled = true;
      try {
        const file = await api.readListFile(source);
        if (!file) return; // the dialog was closed
        note.hidden = true;
        list(file);
      } catch (err) {
        const d = describeError(err);
        found.replaceChildren();
        say(`${d.title}: ${d.text}`, "err");
      } finally {
        choose.disabled = false;
      }
    });
    out.append(el("section", { class: "panel import-steps letterboxd-import" }, el("h2", {}, `Get your ${source === "goodreads" ? "books" : "list"} from ${site.name}`),
      el("ol", {}, site.steps.map((step) => el("li", {}, step))), el("p", { class: "muted" }, site.about), el("div", { class: "toolbar" }, choose)), note, found);
  } });
}
