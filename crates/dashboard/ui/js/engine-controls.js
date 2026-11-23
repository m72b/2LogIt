import { api, describeError } from "./api.js";
import { el } from "./dom.js";

/**
 * "Start engine" button. Launches the engine, waits for the dashboard's
 * start command to confirm, then calls `onDone(result, error)` (exactly one
 * of them is set). Shows progress on the button itself.
 */
export function startEngineButton(onDone, { primary = true } = {}) {
  const button = el("button", { type: "button", class: primary ? "primary" : "" }, "Start engine");
  button.addEventListener("click", async () => {
    button.disabled = true;
    button.textContent = "Starting…";
    try {
      const result = await api.startEngine();
      onDone(result, null);
    } catch (err) {
      button.disabled = false;
      button.textContent = "Start engine";
      onDone(null, describeError(err));
    }
  });
  return button;
}
