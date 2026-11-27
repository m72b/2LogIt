import { api } from "./api.js";

const badge = document.getElementById("games-badge");

/** Show the number of games waiting for an answer on the Games nav item (0 hides it). */
export function setGamesBadge(count) {
  if (!badge) return;
  badge.textContent = String(count);
  badge.hidden = !(count > 0);
  badge.setAttribute("aria-label", `${count} waiting for your answer`);
}

/**
 * One request, no timer: called at startup, on every view switch and after
 * answers. Failures (engine down, older engine) just leave the badge hidden.
 */
export async function refreshGamesBadge() {
  try {
    setGamesBadge((await api.gameCandidates()).length);
  } catch {
    setGamesBadge(0);
  }
}
