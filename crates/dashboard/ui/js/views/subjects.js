import { api, describeError } from "../api.js";
import { badge, el, emptyState, labeled, pager, select, table } from "../dom.js";
import { humanize } from "../format.js";
import { mountView } from "../view.js";
import { mergeSection } from "./merge.js";

const PAGE = 100;
const KINDS = ["application", "website", "game", "music_track", "music_album", "artist", "movie", "tv_show", "tv_episode", "video", "podcast", "podcast_episode", "audiobook", "custom"];
const state = { kind: "", search: "", excluded: false, offset: 0 };

function groupTracks(grid, subjects, openArtists) {
  const rows = Array.from(grid.querySelector("tbody").rows);
  const artists = new Map(subjects.flatMap((subject, i) =>
    subject.kind === "artist" ? [[subject.id, { subject, row: rows[i] }]] : [],
  ));
  const groups = new Map();
  for (const [i, subject] of subjects.entries()) {
    if (subject.kind !== "music_track") continue;
    const parent = artists.get(subject.parent_subject_id);
    const separator = subject.canonical_key.indexOf("|");
    const artistKey = separator >= 0 ? subject.canonical_key.slice(0, separator) : null;
    const split = [...subject.detected_name.matchAll(/ - /g)].find(({ index }) =>
      artistKey === null || subject.detected_name.slice(0, index).toLowerCase() === artistKey,
    )?.index;
    const prefix = split ? subject.detected_name.slice(0, split) : "";
    const name = parent?.subject.display_name || prefix || artistKey || "Unknown artist";
    const key = subject.parent_subject_id ?? (artistKey ?? prefix.normalize("NFC").toLowerCase());
    if (!groups.has(key)) groups.set(key, { name, parent, tracks: [] });
    const row = rows[i];
    if (!subject.user_name && prefix) row.cells[0].textContent = subject.detected_name.slice(prefix.length + 3);
    groups.get(key).tracks.push(row);
  }

  // shortcut: groups contain the matching subjects on this page; move pagination to group level for cross-page groups.
  for (const [key, { name, parent, tracks }] of groups) {
    const expanded = openArtists.has(key);
    const count = `${tracks.length} ${tracks.length === 1 ? "track" : "tracks"}`;
    const toggle = el("button", {
      type: "button",
      class: "artist-toggle",
      "aria-label": `${name}, ${count}`,
      "aria-expanded": String(expanded),
      onclick: () => {
        const open = !openArtists.has(key);
        if (open) openArtists.add(key);
        else openArtists.delete(key);
        toggle.setAttribute("aria-expanded", String(open));
        tracks.forEach((row) => { row.hidden = !open; });
      },
    }, name, el("small", { class: "muted" }, count));
    const heading = parent?.row ?? el("tr", {}, el("td", { colSpan: tracks[0].cells.length }));
    if (!parent) tracks[0].before(heading);
    heading.cells[0].replaceChildren(toggle);
    heading.after(...tracks);
    tracks.forEach((row) => { row.hidden = !expanded; });
  }
}

export function subjects(container) {
  const kind = select([["", "All kinds"], ...KINDS.map((k) => [k, humanize(k)])], state.kind);
  const search = el("input", { type: "search", placeholder: "Search name or key", value: state.search, maxLength: 100 });
  const excluded = el("input", { type: "checkbox", checked: state.excluded });

  let view;
  const apply = () => {
    state.kind = kind.value;
    state.search = search.value.trim();
    state.excluded = excluded.checked;
    state.offset = 0;
    view.reload();
  };
  kind.addEventListener("change", apply);
  excluded.addEventListener("change", apply);
  search.addEventListener("keydown", (e) => {
    if (e.key === "Enter") apply();
  });

  view = mountView(container, {
    title: "Subjects",
    toolbar: [
      labeled("Kind", kind),
      labeled("Search", search),
      el("label", { class: "field check" }, excluded, el("span", {}, "Include excluded")),
    ],
    async load(out) {
      const [page, cats] = await Promise.all([
        api.subjects({
          kind: state.kind || null,
          search: state.search || null,
          include_excluded: state.excluded,
          limit: PAGE,
          offset: state.offset,
        }),
        api.categories(),
      ]);
      if (page.items.length === 0) {
        out.append(
          state.offset > 0 || state.search || state.kind
            ? emptyState("No subjects match", "Change the filters or go back a page.")
            : emptyState("No subjects yet", "Subjects (applications, sites, games, ...) are created as activity is recorded."),
        );
        if (state.offset > 0) out.append(pager({ offset: state.offset, limit: PAGE, total: page.total, onChange: go }));
        return;
      }
      const catName = new Map(cats.map((c) => [c.id, c.name]));
      // Confirmation box and result/error line shown above the table.
      const slot = el("div", {});
      const note = el("p", { class: "notice", role: "status", hidden: true });
      const showNote = (kind, text) => {
        note.className = `notice ${kind}`;
        note.textContent = text;
        note.hidden = false;
      };
      let tableNode = null;
      const openArtists = new Set();
      const rerender = () => {
        const fresh = renderTable();
        tableNode.replaceWith(fresh);
        tableNode = fresh;
      };
      async function applyExclusion(subject, excluded, control) {
        control.disabled = true;
        try {
          const updated = await api.setSubjectExcluded(subject.id, excluded);
          Object.assign(subject, updated);
          showNote(
            "ok",
            excluded
              ? `${subject.display_name} is excluded: it is no longer recorded and its history is hidden from totals.`
              : `${subject.display_name} is included again and will be recorded.`,
          );
        } catch (err) {
          const d = describeError(err);
          showNote("err", `${d.title}: ${d.text}`);
        }
        rerender();
      }
      async function applyGameChange(subject, action, okText, control) {
        control.disabled = true;
        try {
          const updated = await action();
          Object.assign(subject, updated);
          showNote("ok", okText(updated));
        } catch (err) {
          const d = describeError(err);
          showNote("err", `${d.title}: ${d.text}`);
        }
        rerender();
      }
      function promptMarkAsGame(subject, control) {
        const name = el("input", { type: "text", maxLength: 100, placeholder: subject.display_name, "aria-label": "Game name (optional)" });
        const cancel = el("button", { type: "button" }, "Cancel");
        const confirm = el("button", { type: "button", class: "primary" }, "Mark as game");
        cancel.addEventListener("click", () => slot.replaceChildren());
        confirm.addEventListener("click", () => {
          const chosen = name.value.trim();
          slot.replaceChildren();
          applyGameChange(
            subject,
            () => api.markAsGame(subject.id, chosen),
            (u) => `${u.display_name} is now a game. Its play time shows up in Games.`,
            control,
          );
        });
        name.addEventListener("keydown", (e) => {
          if (e.key === "Enter") confirm.click();
        });
        slot.replaceChildren(
          el(
            "div",
            { class: "confirm-box", role: "dialog", "aria-label": `Mark ${subject.display_name} as a game` },
            el("p", { class: "empty-title" }, `Mark ${subject.display_name} as a game?`),
            el("p", {}, "Optionally give it a different name (leave empty to keep the current one)."),
            el("div", { class: "toolbar" }, name, confirm, cancel),
          ),
        );
        name.focus();
      }
      function openMerge(subject) {
        const close = el("button", { type: "button", onclick: () => slot.replaceChildren() }, "Close");
        slot.replaceChildren(
          el(
            "div",
            { class: "confirm-box", role: "dialog", "aria-label": `Merge ${subject.display_name}` },
            el("p", { class: "empty-title" }, `Merge ${subject.display_name} with…`),
            mergeSection(subject, {
              onChanged: () => {
                slot.replaceChildren();
                view.reload();
              },
            }),
            el("div", { class: "toolbar" }, close),
          ),
        );
        slot.querySelector("input[type=search]")?.focus();
      }
      function confirmExclude(subject, control) {
        control.checked = false; // stays off until the user confirms
        const cancel = el("button", { type: "button" }, "Cancel");
        const confirm = el("button", { type: "button", class: "danger" }, "Exclude");
        cancel.addEventListener("click", () => slot.replaceChildren());
        confirm.addEventListener("click", () => {
          slot.replaceChildren();
          applyExclusion(subject, true, control);
        });
        slot.replaceChildren(
          el(
            "div",
            { class: "confirm-box", role: "alertdialog", "aria-label": `Confirm excluding ${subject.display_name}` },
            el("p", { class: "empty-title" }, `Exclude ${subject.display_name}?`),
            el(
              "p",
              {},
              "2LogIt will stop recording this subject entirely (any open time for it ends now) and " +
                "hide its history from totals. You can include it again later (use \"Include excluded\" " +
                "to list excluded subjects).",
            ),
            el("div", { class: "toolbar" }, confirm, cancel),
          ),
        );
        cancel.focus();
      }
      const renderTable = () => {
        const grid = table(
          [
            { label: "Name", render: (s) => (s.merged_count ? [s.display_name, " ", badge(`${s.merged_count} merged`, "info")] : s.display_name) },
            { label: "Kind", render: (s) => humanize(s.kind) },
            { label: "Canonical key", class: "mono", render: (s) => s.canonical_key },
            { label: "Category", render: (s) => (s.category_id === null ? "" : (catName.get(s.category_id) ?? `#${s.category_id}`)) },
            { label: "", render: (s) => (s.excluded ? badge("excluded", "warn") : "") },
            {
              label: "Game",
              render: (s) => {
                if (s.kind === "application") {
                  const b = el("button", { type: "button", "aria-label": `Mark ${s.display_name} as a game` }, "Mark as game");
                  b.addEventListener("click", () => promptMarkAsGame(s, b));
                  return b;
                }
                if (s.kind === "game") {
                  const b = el("button", { type: "button", "aria-label": `Unmark ${s.display_name} as a game` }, "Unmark game");
                  b.addEventListener("click", () =>
                    applyGameChange(s, () => api.unmarkGame(s.id), (u) => `${u.display_name} is no longer a game. Sessions recorded so far stay.`, b),
                  );
                  return b;
                }
                return "";
              },
            },
            {
              label: "Merge",
              render: (s) => {
                if (s.kind === "custom") return "";
                const b = el("button", { type: "button", "aria-label": `Merge ${s.display_name} with another entry` }, "Merge with…");
                b.addEventListener("click", () => openMerge(s));
                return b;
              },
            },
            {
              label: "Exclude",
              render: (s) => {
                const box = el("input", { type: "checkbox", checked: s.excluded, "aria-label": `Exclude ${s.display_name}` });
                box.addEventListener("change", () => {
                  if (box.checked) confirmExclude(s, box);
                  else applyExclusion(s, false, box);
                });
                return box;
              },
            },
          ],
          page.items,
        );
        groupTracks(grid, page.items, openArtists);
        return grid;
      };
      tableNode = renderTable();
      out.append(
        slot,
        note,
        tableNode,
        pager({ offset: page.offset, limit: PAGE, total: page.total, onChange: go }),
      );
    },
  });
  function go(offset) {
    state.offset = offset;
    view.reload();
  }
}
