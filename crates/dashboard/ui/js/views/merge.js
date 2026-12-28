// "Merge with…" and "Merged entries" (protocol 13, ADR 0011): the user
// says two entries are the same item. Shared by History, Settings >
// Subjects, Games and the media library. Nothing recorded changes; a merge
// is undone with "Separate".
import { api, describeError } from "../api.js";
import { el } from "../dom.js";
import { humanize } from "../format.js";

// Mirrors twologit_core::query::mergeable_kinds.
const MERGEABLE = { movie: ["movie", "video"], video: ["movie", "video"] };
let dialogs = 0; // radio groups are per document: each dialog needs its own
const kindsFor = (kind) => MERGEABLE[kind] ?? [kind];

function errorText(err) {
  const d = describeError(err);
  return `${d.title}: ${d.text}`;
}

/**
 * A section for `subject` ({id, kind, display_name, merged_count}; without
 * merged_count its merged entries are looked up). onChanged(message, kept)
 * runs after a merge or a separation, `kept` being the entry that counts
 * now (reload the view there).
 */
export function mergeSection(subject, { onChanged }) {
  const note = el("p", { class: "notice", role: "status", hidden: true });
  const show = (kind, text) => {
    note.className = `notice ${kind}`;
    note.textContent = text;
    note.hidden = false;
  };
  const slot = el("div", {});
  let memberCount = subject.merged_count ?? 0;
  const members = el("div", {});
  const kinds = kindsFor(subject.kind);
  const named = humanize(subject.kind);
  const word = kinds.length > 1 ? "movie or video" : named.startsWith("TV") ? named : named.toLowerCase();

  const search = el("input", { type: "search", maxLength: 100, placeholder: `Search for the same ${word}`, "aria-label": `Find the ${word} to merge with` });
  const results = el("div", { class: "merge-results", role: "list" });
  let seq = 0;
  async function find() {
    const text = search.value.trim();
    const mine = ++seq;
    if (!text) {
      results.replaceChildren();
      return;
    }
    try {
      const pages = await Promise.all(kinds.map((kind) => api.subjects({ kind, search: text, limit: 20, offset: 0 })));
      if (mine !== seq) return;
      const found = pages.flatMap((p) => p.items).filter((s) => s.id !== subject.id).slice(0, 20);
      results.replaceChildren(
        ...(found.length
          ? found.map((other) => el("button", { type: "button", role: "listitem", class: "merge-result", onclick: () => confirm(other) },
            other.display_name, el("small", { class: "muted" }, kinds.length > 1 ? humanize(other.kind) : "", other.merged_count ? ` ${other.merged_count} merged` : "")))
          : [el("p", { class: "muted" }, "Nothing found.")]),
      );
    } catch (err) {
      if (mine === seq) results.replaceChildren(el("p", { class: "notice err" }, errorText(err)));
    }
  }
  let timer = null;
  search.addEventListener("input", () => {
    clearTimeout(timer);
    timer = setTimeout(find, 250);
  });
  search.addEventListener("keydown", (e) => {
    if (e.key === "Enter") {
      e.preventDefault();
      clearTimeout(timer);
      find();
    }
  });

  // Which name stays decides the direction: the other one is merged into it.
  // An entry that has merged entries itself has to stay.
  function confirm(other) {
    const thisStays = memberCount > 0;
    const otherStays = (other.merged_count ?? 0) > 0;
    if (thisStays && otherStays) {
      slot.replaceChildren();
      show("err", `Both have merged entries. Separate those of ${subject.display_name} or ${other.display_name} first.`);
      return;
    }
    note.hidden = true;
    const name = `merge-keep-${++dialogs}`;
    const keepThis = el("input", { type: "radio", name, checked: !otherStays, disabled: otherStays });
    const keepOther = el("input", { type: "radio", name, checked: otherStays, disabled: thisStays });
    const text = el("p", {});
    const update = () => {
      const [stays, goes] = keepThis.checked ? [subject, other] : [other, subject];
      text.textContent = `${goes.display_name} will count as ${stays.display_name}, its past and future time included. ` +
        `The name ${stays.display_name} stays. Nothing recorded is changed, and you can separate them again under Merged entries.`;
    };
    keepThis.addEventListener("change", update);
    keepOther.addEventListener("change", update);
    update();
    const cancel = el("button", { type: "button", onclick: () => slot.replaceChildren() }, "Cancel");
    const go = el("button", { type: "button", class: "primary" }, "Merge");
    go.addEventListener("click", async () => {
      go.disabled = true;
      const [stays, goes] = keepThis.checked ? [subject, other] : [other, subject];
      try {
        await api.editHistory({ action: "merge", subject_id: goes.id, into_subject_id: stays.id });
        slot.replaceChildren();
        onChanged(`${goes.display_name} now counts as ${stays.display_name}.`, stays);
      } catch (err) {
        go.disabled = false;
        show("err", errorText(err));
      }
    });
    slot.replaceChildren(el("div", { class: "confirm-box", role: "alertdialog", "aria-label": `Merge ${subject.display_name} with ${other.display_name}` },
      el("p", { class: "empty-title" }, `Merge ${subject.display_name} and ${other.display_name}?`),
      el("div", { class: "toolbar" },
        el("label", { class: "field check" }, keepThis, el("span", {}, `Keep ${subject.display_name}`)),
        el("label", { class: "field check" }, keepOther, el("span", {}, `Keep ${other.display_name}`))),
      text,
      el("div", { class: "toolbar" }, go, cancel)));
    go.focus();
  }

  async function loadMembers() {
    if (subject.merged_count === 0) {
      members.replaceChildren();
      return;
    }
    try {
      const page = await api.subjects({ merged_into: subject.id, limit: 100, offset: 0 });
      memberCount = page.items.length;
      if (page.items.length === 0) {
        members.replaceChildren();
        return;
      }
      members.replaceChildren(
        el("h4", {}, "Merged entries"),
        el("ul", { class: "merge-members" }, page.items.map((m) => {
          const separate = el("button", { type: "button", "aria-label": `Separate ${m.display_name}` }, "Separate");
          separate.addEventListener("click", async () => {
            separate.disabled = true;
            try {
              await api.editHistory({ action: "separate", subject_id: m.id });
              onChanged(`${m.display_name} counts on its own again.`, subject);
            } catch (err) {
              separate.disabled = false;
              show("err", errorText(err));
            }
          });
          return el("li", {}, el("span", {}, m.display_name, m.excluded ? el("small", { class: "muted" }, " excluded") : null), separate);
        })),
      );
    } catch (err) {
      members.replaceChildren(el("p", { class: "notice err" }, errorText(err)));
    }
  }
  loadMembers();

  return el("div", { class: "merge-section" },
    el("p", { class: "muted" }, `Found twice? Merge it with the same ${word}: both count as one.`),
    el("div", { class: "toolbar" }, search),
    results,
    slot,
    note,
    members);
}
