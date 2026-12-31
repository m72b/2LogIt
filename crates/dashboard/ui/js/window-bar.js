// Window buttons. The window has no Windows title bar; dragging and
// double-click to maximize come from the data-tauri-drag-region attributes.
export function windowBar() {
  const bar = document.getElementById("window-bar");
  const current = window.__TAURI__?.window?.getCurrentWindow?.();
  if (!current) return;
  const maximize = document.getElementById("window-maximize");
  const on = (id, action) => document.getElementById(id).addEventListener("click", () => action().catch(() => {}));
  on("window-minimize", () => current.minimize());
  on("window-maximize", () => current.toggleMaximize());
  on("window-close", () => current.close());
  const sync = async () => {
    const maximized = await current.isMaximized();
    bar.classList.toggle("is-maximized", maximized);
    maximize.setAttribute("aria-label", maximized ? "Restore" : "Maximize");
    maximize.title = maximized ? "Restore" : "Maximize";
  };
  window.addEventListener("resize", () => sync().catch(() => {}));
  sync().catch(() => {});
  // See-through over the top of a page, solid once the page is scrolled.
  const scrolled = () => bar.classList.toggle("is-solid", window.scrollY > 4);
  window.addEventListener("scroll", scrolled, { passive: true });
  scrolled();
}
