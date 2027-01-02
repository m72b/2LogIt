// Import: every place 2LogIt can bring history from. Files are imported on
// this page; accounts and servers open their own settings.
import { api } from "../api.js";
import { el } from "../dom.js";
import { dayText } from "../format.js";
import { icon } from "../icons.js";
import { navigate } from "../navigate.js";
import { mountView } from "../view.js";
import { fileImports } from "./imports.js";
import { openSettings } from "./settings.js";

const synced = (ms) => (ms === null || ms === undefined ? "Connected, not synced yet" : `Connected, last sync ${dayText(ms).replace(/^(Today|Yesterday)$/, (day) => day.toLowerCase())}`);

/** A service from a list of records: connected when one of its kind is signed in and on. */
function account(records, kind, about) {
  const record = records?.find((r) => r.kind === kind && r.signed_in && r.enabled);
  return record ? { note: synced(record.last_sync_success_utc_ms), done: true } : { note: about };
}

/** A file source: done once a file of its kind was imported. */
function files(imports, kind, about) {
  const count = imports.filter((r) => r.kind?.startsWith(kind) && r.state === "done").length;
  return count ? { note: `Imported, ${count} ${count === 1 ? "file" : "files"}`, done: true } : { note: about };
}

export function importPage(container) {
  mountView(container, { title: "Import", async load(out) {
    await api.status(); // says so when the engine is not running
    const or = (promise, fallback) => promise.catch(() => fallback);
    const [servers, stremio, trakt, music, games] = await Promise.all([
      or(api.mediaServers(), []), or(api.stremioSettings(), null), or(api.traktStatus(), null), or(api.musicServices(), []), or(api.gamesSettings(), null),
    ]);
    const list = (value) => (Array.isArray(value) ? value : value?.items || []);
    const fileCards = [];
    const imports = fileImports((records) => {
      for (const update of fileCards) update(records);
    });

    function card(name, short, open) {
      const note = el("small", { class: "muted" });
      const mark = el("span", { class: "source-mark" });
      const button = el("button", { type: "button", class: "source-card", onclick: () => open(button) },
        el("span", { class: "source-tile", "aria-hidden": "true" }, short), el("span", { class: "source-text" }, el("strong", {}, name), note), mark);
      const show = ({ note: text, done }) => {
        note.textContent = text;
        mark.classList.toggle("is-done", Boolean(done));
        mark.replaceChildren(icon(done ? "check" : "right"));
      };
      return { button, show };
    }
    const setting = (name, short, category, status) => {
      const { button, show } = card(name, short, () => {
        openSettings(category);
        navigate("settings");
      });
      show(status);
      return button;
    };
    const file = (name, short, kind, about) => {
      const { button, show } = card(name, short, () => {
        const open = button.getAttribute("aria-expanded") !== "true";
        for (const other of out.querySelectorAll(".source-card[aria-expanded]")) other.setAttribute("aria-expanded", "false");
        imports.steps.hidden = !open;
        if (!open) return;
        button.setAttribute("aria-expanded", "true");
        imports.choose(kind);
        button.closest(".source-grid").after(imports.steps);
        imports.steps.querySelector("button").focus({ preventScroll: true });
        imports.steps.scrollIntoView({ block: "nearest" });
      });
      button.setAttribute("aria-expanded", "false");
      fileCards.push((records) => show(files(records, kind, about)));
      show({ note: about });
      return button;
    };
    const page = (name, short, note, open) => {
      const { button, show } = card(name, short, open);
      show({ note });
      return button;
    };
    const group = (iconName, title, ...cards) => el("section", {}, el("div", { class: "home-heading" }, icon(iconName), el("h2", {}, title)), el("div", { class: "source-grid" }, cards));

    out.append(el("div", { class: "import-page" },
      el("p", { class: "import-intro" }, "Bring the history you have elsewhere. Files are read on this PC and never uploaded."),
      group("video", "Shows, movies and video",
        file("YouTube", "YT", "youtube", "Watch history from Google Takeout"),
        page("Letterboxd", "Lb", "Movies, ratings and watchlist, from a file", () => navigate("letterboxd", "import")),
        page("IMDb", "IM", "Ratings and watchlist, from a file", () => navigate("list-import", "imdb")),
        page("TV Time", "TT", "Every episode you watched, from a file", () => navigate("list-import", "tvtime")),
        page("MyAnimeList", "MA", "Anime and manga, from a file", () => navigate("list-import", "myanimelist")),
        setting("Trakt", "Tr", "servers", trakt?.signed_in ? { note: synced(trakt.last_sync_utc_ms), done: true } : { note: "Watched shows and movies" }),
        setting("Stremio", "St", "servers", stremio?.enabled ? { note: "On, records while you watch", done: true } : { note: "Records while you watch" }),
        setting("Plex", "Px", "servers", account(list(servers), "plex", "Your server's watch history")),
        setting("Jellyfin", "Jf", "servers", account(list(servers), "jellyfin", "Your server's watch history"))),
      group("games", "Games",
        setting("GameLobbies", "GL", "games", games?.source === "gamelobby" ? { note: "On, imports your sessions", done: true } : { note: "Sessions from your library on this PC" })),
      group("music", "Music",
        file("Spotify history", "Sp", "spotify", "Everything you played, from a file"),
        setting("Spotify account", "Sp", "music", account(list(music), "spotify", "New plays from all your devices")),
        setting("Last.fm", "Lf", "music", account(list(music), "lastfm", "Your scrobbles, needs Last.fm Pro"))),
      group("book", "Books",
        page("Goodreads", "Gr", "Books, shelves and ratings, from a file", () => navigate("list-import", "goodreads"))),
      imports.past));
  } });
}
