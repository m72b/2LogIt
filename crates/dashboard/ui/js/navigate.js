// Lets a view open another one. main.js provides the two functions.
let open = () => {};
let mark = () => {};

export function setNavigator(openView, markNav) {
  open = openView;
  mark = markNav;
}

/** Open a view; `arg` is passed to it (e.g. the game or show to open). */
export const navigate = (name, arg) => open(name, arg);

/** Highlight another sidebar entry without changing the view. */
export const markNav = (name) => mark(name);
