// One set of line icons, drawn as SVG nodes (no markup is ever parsed).
const PATHS = {
  home: "M3 11l9-8 9 8v9a1 1 0 0 1-1 1H4a1 1 0 0 1-1-1zM9 21v-6a3 3 0 0 1 6 0v6",
  history: "M3 12a9 9 0 1 0 3-6.7L3 8M3 3v5h5M12 7v5l3 2",
  video: "M4 4h16a1 1 0 0 1 1 1v11a1 1 0 0 1-1 1H4a1 1 0 0 1-1-1V5a1 1 0 0 1 1-1zM8 21h8M10.5 8l4 2.5-4 2.5z",
  games: "M7 6h10a5 5 0 0 1 4.9 6l-.9 4.5a2.5 2.5 0 0 1-4.4 1L15 15H9l-1.6 2.5a2.5 2.5 0 0 1-4.4-1L2.1 12A5 5 0 0 1 7 6zM8 9v4M6 11h4M15.5 10h.01M17.5 12h.01",
  book: "M4 5a2 2 0 0 1 2-2h13v16H6a2 2 0 0 0-2 2zM4 19V5M8 7h7M8 11h5",
  star: "M12 3.2l2.7 5.6 6.1.9-4.4 4.3 1 6.1-5.4-2.9-5.4 2.9 1-6.1-4.4-4.3 6.1-.9z",
  chevron: "M6 9l6 6 6-6",
  music: "M9 18V5l12-2v13M9 18a3 3 0 1 1-6 0 3 3 0 0 1 6 0zM21 16a3 3 0 1 1-6 0 3 3 0 0 1 6 0z",
  apps: "M4 4h6v6H4zM14 4h6v6h-6zM4 14h6v6H4zM14 14h6v6h-6z",
  calendar: "M4 5h16a1 1 0 0 1 1 1v14a1 1 0 0 1-1 1H4a1 1 0 0 1-1-1V6a1 1 0 0 1 1-1zM3 10h18M8 3v4M16 3v4",
  reports: "M4 13h4v8H4zM10 4h4v17h-4zM16 9h4v12h-4z",
  import: "M12 3v12M7 10l5 5 5-5M4 20h16",
  settings: "M4 7h9M17 7h3M4 17h3M11 17h9M15 9a2 2 0 1 0 0-4 2 2 0 0 0 0 4zM9 19a2 2 0 1 0 0-4 2 2 0 0 0 0 4z",
  clock: "M12 21a9 9 0 1 0 0-18 9 9 0 0 0 0 18zM12 7v5l3 2",
  check: "M5 12.5l4.5 4.5L19 7.5",
  right: "M9 5l7 7-7 7",
  left: "M15 5l-7 7 7 7",
  pause: "M9 5v14M15 5v14",
  play: "M7 4l12 8-12 8z",
};

export function icon(name) {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", "0 0 24 24");
  svg.setAttribute("class", "icon");
  svg.setAttribute("aria-hidden", "true");
  const path = document.createElementNS("http://www.w3.org/2000/svg", "path");
  path.setAttribute("d", PATHS[name] || PATHS.apps);
  svg.append(path);
  return svg;
}
