import { api, describeError } from "../api.js";
import { badge, el, emptyState, labeled, table } from "../dom.js";
import { mountView } from "../view.js";

// Categories group items in Reports. An item gets its category in History.
export function categories(container) {
  const view = mountView(container, {
    title: "Categories",
    async load(out) {
      const items = await api.categories();
      const note = el("p", { class: "notice err", role: "alert", hidden: true });
      const slot = el("div", {});
      async function save(edit) {
        try {
          await api.editHistory(edit);
          view.reload();
        } catch (err) {
          const e = describeError(err);
          note.textContent = `${e.title}: ${e.text}`;
          note.hidden = false;
        }
      }
      const name = el("input", { type: "text", maxLength: 64, required: true });
      const add = el("form", { class: "toolbar" }, labeled("New category", name), el("button", { class: "primary" }, "Add"));
      add.addEventListener("submit", (event) => {
        event.preventDefault();
        save({ action: "save_category", category_id: null, name: name.value });
      });
      function askRename(category) {
        const input = el("input", { type: "text", maxLength: 64, required: true, value: category.name });
        const form = el("form", { class: "confirm-box toolbar" }, labeled(`Rename ${category.name}`, input),
          el("button", { class: "primary" }, "Save"),
          el("button", { type: "button", onclick: () => slot.replaceChildren() }, "Cancel"));
        form.addEventListener("submit", (event) => {
          event.preventDefault();
          save({ action: "save_category", category_id: category.id, name: input.value });
        });
        slot.replaceChildren(form);
        input.focus();
      }
      function askDelete(category) {
        const cancel = el("button", { type: "button", onclick: () => slot.replaceChildren() }, "Cancel");
        slot.replaceChildren(el("div", { class: "confirm-box", role: "alertdialog", "aria-label": `Delete ${category.name}` },
          el("p", { class: "empty-title" }, `Delete ${category.name}?`),
          el("p", {}, "Its items stay in your history, without a category."),
          el("div", { class: "toolbar" },
            el("button", { type: "button", class: "danger", onclick: () => save({ action: "delete_category", category_id: category.id }) }, "Delete"), cancel)));
        cancel.focus();
      }
      out.append(add, note, slot, items.length ? table([
        { label: "Name", render: (c) => c.name },
        { label: "", render: (c) => (c.builtin ? badge("built-in") : badge("yours", "info")) },
        { label: "", class: "num", render: (c) => el("span", { class: "inline" },
          el("button", { type: "button", "aria-label": `Rename ${c.name}`, onclick: () => askRename(c) }, "Rename"),
          c.builtin ? null : el("button", { type: "button", "aria-label": `Delete ${c.name}`, onclick: () => askDelete(c) }, "Delete")) },
      ], items) : emptyState("No categories yet", "Add one above."));
    },
  });
}
