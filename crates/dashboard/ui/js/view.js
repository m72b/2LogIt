import { describeError } from "./api.js";
import { el, errorState } from "./dom.js";
import { startEngineButton } from "./engine-controls.js";

/**
 * Standard view frame: title, a toolbar (with Refresh), and a body that shows
 * loading / error / content. `load(body)` fills the body (or throws).
 * Returns {reload}. Refresh is on demand only; nothing polls.
 */
export function mountView(container, { title, toolbar, load }) {
  const refresh = el("button", { type: "button", class: "primary" }, "Refresh");
  const body = el("div", { class: "view-body" });
  container.replaceChildren(
    el("header", { class: "view-head" }, el("h1", {}, title), el("div", { class: "toolbar" }, toolbar || [], refresh)),
    body,
  );

  let token = 0;
  async function reload() {
    const mine = ++token;
    refresh.disabled = true;
    body.replaceChildren(el("p", { class: "muted" }, "Loading\u2026"));
    const out = el("div", {});
    try {
      await load(out);
      if (mine === token) body.replaceChildren(out);
    } catch (err) {
      if (mine !== token) return;
      const d = describeError(err);
      const box = errorState(d.title, d.text);
      if (err && err.code === "engine_not_running") {
        const note = el("p", { class: "muted", role: "status" });
        box.append(
          el("div", { class: "toolbar" }, startEngineButton((result, failure) => {
            if (result) reload();
            else note.textContent = `${failure.title}: ${failure.text}`;
          })),
          note,
        );
      }
      body.replaceChildren(box);
    } finally {
      if (mine === token) refresh.disabled = false;
    }
  }
  refresh.addEventListener("click", reload);
  reload();
  return { reload };
}