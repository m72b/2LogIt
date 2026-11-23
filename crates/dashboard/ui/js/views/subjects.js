import { api } from "../api.js";
import { badge, el, emptyState, labeled, pager, select, table } from "../dom.js";
import { humanize } from "../format.js";
import { mountView } from "../view.js";

const PAGE = 100;
const KINDS = ["application", "website", "game", "music_track", "music_album", "artist", "movie", "tv_show", "tv_episode", "video", "podcast", "podcast_episode", "audiobook", "custom"];
const state = { kind: "", search: "", excluded: false, offset: 0 };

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
      out.append(
        table(
          [
            { label: "Name", render: (s) => s.display_name },
            { label: "Kind", render: (s) => humanize(s.kind) },
            { label: "Canonical key", class: "mono", render: (s) => s.canonical_key },
            { label: "Category", render: (s) => (s.category_id === null ? "" : (catName.get(s.category_id) ?? `#${s.category_id}`)) },
            { label: "", render: (s) => (s.excluded ? badge("excluded", "warn") : "") },
          ],
          page.items,
        ),
        pager({ offset: page.offset, limit: PAGE, total: page.total, onChange: go }),
      );
    },
  });
  function go(offset) {
    state.offset = offset;
    view.reload();
  }
}