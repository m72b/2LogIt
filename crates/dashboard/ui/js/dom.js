// DOM helpers. Data is only ever inserted through textContent / text nodes
// (never innerHTML), so database content cannot inject markup.

/** el("div", {class: "x", onclick: fn}, "text", childNode, ...) */
export function el(tag, props, ...children) {
  const node = document.createElement(tag);
  for (const [k, v] of Object.entries(props || {})) {
    if (v === undefined || v === null || v === false) continue;
    if (k === "class") node.className = v;
    else if (k.startsWith("on") && typeof v === "function") node.addEventListener(k.slice(2), v);
    else if (k in node && k !== "list") node[k] = v;
    else node.setAttribute(k, v === true ? "" : String(v));
  }
  append(node, children);
  return node;
}

function append(node, children) {
  for (const c of children.flat()) {
    if (c === null || c === undefined || c === false) continue;
    node.append(c instanceof Node ? c : document.createTextNode(String(c)));
  }
}

export function badge(text, kind) {
  return el("span", { class: `badge ${kind || ""}` }, text);
}

/**
 * columns: [{label, render(row) -> string|Node, class?}]
 * options: {onRowClick(row), rowClass(row)}
 */
export function table(columns, rows, options = {}) {
  const head = el("tr", {}, columns.map((c) => el("th", { class: c.class }, c.label)));
  const body = rows.map((row) => {
    const tr = el(
      "tr",
      { class: options.rowClass ? options.rowClass(row) : "" },
      columns.map((c) => el("td", { class: c.class }, c.render(row))),
    );
    if (options.onRowClick) {
      tr.classList.add("clickable");
      tr.tabIndex = 0;
      tr.addEventListener("click", () => options.onRowClick(row, tr));
      tr.addEventListener("keydown", (e) => {
        if (e.key === "Enter" || e.key === " ") {
          e.preventDefault();
          options.onRowClick(row, tr);
        }
      });
    }
    return tr;
  });
  return el("div", { class: "table-wrap" }, el("table", {}, el("thead", {}, head), el("tbody", {}, body)));
}

export function emptyState(title, text) {
  return el("div", { class: "empty" }, el("p", { class: "empty-title" }, title), text ? el("p", { class: "muted" }, text) : null);
}

export function errorState(title, text) {
  return el("div", { class: "error-box", role: "alert" }, el("p", { class: "empty-title" }, title), el("p", {}, text));
}

export function keyValues(pairs) {
  const dl = el("dl", {});
  for (const [k, v] of pairs) {
    dl.append(el("dt", {}, k), el("dd", {}, v === null || v === undefined || v === "" ? "-" : v));
  }
  return dl;
}

export function jsonBlock(value) {
  return el("pre", { class: "json" }, JSON.stringify(value, null, 2));
}

/** Pager: Prev/Next + "a-b of N". */
export function pager({ offset, limit, total, onChange }) {
  const first = total === 0 ? 0 : offset + 1;
  const last = Math.min(offset + limit, total);
  return el(
    "div",
    { class: "pager" },
    el("button", { type: "button", disabled: offset <= 0, onclick: () => onChange(Math.max(0, offset - limit)) }, "Prev"),
    el("span", { class: "muted" }, `${first}\u2013${last} of ${total}`),
    el("button", { type: "button", disabled: offset + limit >= total, onclick: () => onChange(offset + limit) }, "Next"),
  );
}

export function labeled(label, control) {
  return el("label", { class: "field" }, el("span", { class: "muted" }, label), control);
}

export function select(options, value) {
  const s = el("select", {}, options.map(([v, text]) => el("option", { value: v }, text)));
  s.value = value ?? "";
  return s;
}