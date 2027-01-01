// Books: the user's own list, kept in 2LogIt. Books have no time; nothing about
// them is looked up unless the user presses Search in the form.
import { api, describeError } from "../api.js";
import { cover } from "../covers.js";
import { el, emptyState, labeled, select } from "../dom.js";
import { plainDateText, todayInput } from "../format.js";
import { icon } from "../icons.js";
import { ratingInput, smallStars, statusFilter, statusLabel, statusPick } from "../marks.js";
import { navigate } from "../navigate.js";
import { mountView } from "../view.js";

const PAGE = 48;
const MAX_PAGES = 100_000;
const TABS = [[null, "All"], ["in_progress", "Reading"], ["planned", "Want to read"], ["finished", "Finished"]];
const state = { status: null, sort: "updated", search: "" };
let notice = null; // shown once, after a book was saved or deleted

/** The line under a card: where the user is in the book, or when it was finished. */
function progress(book) {
  if (book.status === "finished") return book.finished_date ? `Finished ${plainDateText(book.finished_date)}` : "Finished";
  if (book.status === "in_progress") return book.page ? (book.pages ? `Page ${book.page} of ${book.pages}` : `Page ${book.page}`) : "Reading";
  return statusLabel("book", book.status);
}

const coverOf = (book) => cover({ kind: "book", name: book.title, id: book.id, coverId: book.cover_id }, { title: true });

function card(book, open) {
  const line = progress(book);
  return el("button", { type: "button", class: "card", onclick: () => open(book) },
    coverOf(book),
    el("strong", { dir: "auto", title: book.title }, book.title),
    book.author ? el("small", { class: "muted", dir: "auto" }, book.author) : null,
    line ? el("small", { class: "muted" }, line) : null,
    smallStars(book.rating));
}

/** The wall for one query, page by page with "Load more". */
function wall(query, empty, open) {
  const holder = el("div", {}, el("p", { class: "muted" }, "Loading…"));
  const failed = el("p", { class: "notice err", role: "alert", hidden: true });
  const more = el("button", { type: "button", onclick: () => load() });
  const pager = el("div", { class: "pager", hidden: true }, more);
  let offset = 0;
  let grid = null;
  async function load() {
    more.disabled = true;
    failed.hidden = true;
    try {
      const page = await api.listBooks({ ...query, limit: PAGE, offset });
      offset += page.items.length;
      if (grid) grid.append(...page.items.map((book) => card(book, open)));
      else {
        grid = page.items.length ? el("div", { class: "wall" }, page.items.map((book) => card(book, open))) : null;
        holder.replaceChildren(grid || empty(), failed, pager);
      }
      more.textContent = `Load more (${Math.max(0, page.total - offset).toLocaleString()} left)`;
      pager.hidden = !page.items.length || offset >= page.total;
    } catch (err) {
      const d = describeError(err);
      failed.textContent = `${d.title}: ${d.text}`;
      failed.hidden = false;
      more.textContent = "Try again";
      pager.hidden = false;
      if (!grid) holder.replaceChildren(failed, pager);
    } finally {
      more.disabled = false;
    }
  }
  load();
  return holder;
}

/** The books page: tabs, search, sort and a wall of covers. */
export function books(container) {
  const search = el("input", { type: "search", placeholder: "Search", "aria-label": "Search books", value: state.search, maxLength: 100 });
  const sort = select([["updated", "Recently changed"], ["title", "Title"], ["author", "Author"], ["rating", "Rating"]], state.sort);
  const filter = statusFilter("book", state.status, (value) => {
    state.status = value;
    paintTabs();
    fill();
  });
  const tabs = TABS.map(([id, label]) => el("button", { type: "button", "aria-pressed": "false", onclick: () => {
    state.status = id;
    filter.value = id || "";
    paintTabs();
    fill();
  } }, label));
  const paintTabs = () => tabs.forEach((button, i) => button.setAttribute("aria-pressed", String(TABS[i][0] === state.status)));
  const list = el("div", {});

  function fill() {
    list.replaceChildren(wall({ status: state.status, search: state.search || null, sort: state.sort },
      () => (state.search || state.status
        ? emptyState("Nothing matches", "Try another name or status.")
        : emptyState("No books yet", "Add the books you read, are reading or want to read. They stay on this PC.")),
      (book) => form(container, book)));
  }
  let typing;
  search.addEventListener("input", () => {
    clearTimeout(typing);
    typing = setTimeout(() => {
      if (!list.isConnected || state.search === search.value.trim()) return;
      state.search = search.value.trim();
      fill();
    }, 300);
  });
  sort.addEventListener("change", () => {
    state.sort = sort.value;
    fill();
  });

  mountView(container, { title: "Books", async load(out) {
    await api.status(); // says so when the engine is not running
    paintTabs();
    if (notice) {
      out.append(el("p", { class: "notice ok", role: "status" }, notice));
      notice = null;
    }
    out.append(el("div", { class: "wall-tools" },
      el("div", { class: "tabs", role: "group", "aria-label": "Show" }, tabs),
      el("button", { type: "button", class: "primary", onclick: () => form(container, null) }, "Add a book")),
    el("div", { class: "toolbar book-tools" }, search, labeled("Status", filter), labeled("Sort", sort)), list);
    fill();
  } });
}

const integer = (input, what) => {
  const text = input.value.trim();
  if (text === "") return null;
  const n = Number(text);
  if (!Number.isInteger(n) || n < 0 || n > MAX_PAGES) throw new Error(`${what} must be a whole number from 0 to ${MAX_PAGES.toLocaleString()}.`);
  return n;
};

/** The form to add a book, or to change or delete `book`. */
function form(container, book) {
  const back = el("button", { type: "button", class: "back-button", onclick: () => navigate("books") }, icon("left"), "Books");
  mountView(container, { title: book ? book.title : "Add a book", back, async load(out) {
    const current = book ? await api.getBook(book.id) : null;
    const chosen = { key: current?.open_library_key ?? null, coverId: current?.cover_id ?? null };
    const text = (name, value, max) => el("input", { type: "text", name, value: value ?? "", maxLength: max, dir: "auto", autocomplete: "off" });
    const number = (name, value) => el("input", { type: "number", name, min: 0, max: MAX_PAGES, step: 1, value: value ?? "", inputMode: "numeric" });
    const title = text("title", current?.title, 200);
    const author = text("author", current?.author, 200);
    const page = number("page", current?.page);
    const pages = number("pages", current?.pages);
    const started = el("input", { type: "date", name: "started", value: current?.started_date ?? "" });
    const finished = el("input", { type: "date", name: "finished", value: current?.finished_date ?? "" });
    const rating = ratingInput({ value: current?.rating ?? null, onChange: () => {} });
    // Finished: today's date is offered in the empty field; the user can change or remove it.
    const status = statusPick({ kind: "book", value: current?.status ?? null, onChange: (value) => {
      if (value === "finished" && !finished.value) finished.value = todayInput();
    } });
    const error = el("p", { class: "notice err", role: "alert", hidden: true });
    const fail = (message) => {
      error.textContent = message;
      error.hidden = false;
    };

    // ---- search at Open Library, only when pressed ----
    const searchButton = el("button", { type: "button" }, "Search");
    const found = el("div", { class: "book-found" });
    const searchNote = el("p", { class: "muted", role: "status" });
    const preview = el("div", { class: "book-cover" });
    const paintCover = () => preview.replaceChildren(cover({ kind: "book", name: title.value.trim() || "New book", id: current?.id ?? 0, coverId: chosen.coverId }, { title: true }));
    async function pick(hit) {
      title.value = hit.title;
      author.value = hit.author;
      if (hit.pages) pages.value = hit.pages;
      chosen.key = hit.key;
      chosen.coverId = hit.cover_id;
      found.replaceChildren();
      searchNote.textContent = "Filled in from Open Library. Check the details, then press Save.";
      // The user chose this one, so its cover may be fetched and kept.
      if (hit.cover_id) await api.bookCover(hit.cover_id, true, true).catch(() => null);
      paintCover();
    }
    searchButton.addEventListener("click", async () => {
      const query = title.value.trim();
      if (!query) {
        searchNote.textContent = "Type a title first.";
        title.focus();
        return;
      }
      searchButton.disabled = true;
      searchNote.textContent = "Searching openlibrary.org…";
      found.replaceChildren();
      try {
        const hits = await api.searchBooks(query);
        searchNote.textContent = hits.length ? `${hits.length} ${hits.length === 1 ? "result" : "results"}. Choose one to fill in the form.` : "Nothing found. You can fill in the form yourself.";
        found.replaceChildren(el("ul", { class: "book-results" }, hits.map((hit) => el("li", {},
          el("button", { type: "button", class: "link-button", onclick: () => pick(hit) },
            el("strong", { dir: "auto" }, hit.title),
            el("small", { class: "muted", dir: "auto" }, [hit.author, hit.year, hit.pages ? `${hit.pages} pages` : ""].filter(Boolean).join(", ")))))));
      } catch (err) {
        const d = describeError(err);
        searchNote.textContent = `${d.title}: ${d.text}`;
      } finally {
        searchButton.disabled = false;
      }
    });

    // ---- save and delete ----
    const save = el("button", { type: "submit", class: "primary" }, "Save");
    const slot = el("div", {});
    const buttons = [save];
    async function submit(event) {
      event.preventDefault();
      error.hidden = true;
      let input;
      try {
        const name = title.value.trim();
        if (!name) throw new Error("Enter the title.");
        const [pageNumber, pagesNumber] = [integer(page, "The page"), integer(pages, "The number of pages")];
        if (pageNumber !== null && pagesNumber !== null && pageNumber > pagesNumber) throw new Error("The page is past the last page.");
        if (started.value && finished.value && finished.value < started.value) throw new Error("It cannot be finished before it was started.");
        input = { title: name, author: author.value.trim(), status: status.get(), rating: rating.get(), pages: pagesNumber, page: pageNumber,
          started_date: started.value || null, finished_date: finished.value || null, open_library_key: chosen.key, cover_id: chosen.coverId };
      } catch (err) {
        fail(err.message);
        return;
      }
      for (const button of buttons) button.disabled = true;
      try {
        await api.saveBook(current?.id ?? null, input);
        notice = `Saved ${input.title}.`;
        navigate("books");
      } catch (err) {
        const d = describeError(err);
        fail(`${d.title}: ${d.text}`);
        for (const button of buttons) button.disabled = false;
      }
    }
    const actions = [save, el("button", { type: "button", onclick: () => navigate("books") }, "Cancel")];
    if (current) {
      const remove = el("button", { type: "button", class: "danger" }, "Delete");
      buttons.push(remove);
      remove.addEventListener("click", () => {
        const cancel = el("button", { type: "button" }, "Keep it");
        const confirm = el("button", { type: "button", class: "danger" }, "Delete the book");
        cancel.addEventListener("click", () => {
          slot.replaceChildren();
          remove.focus();
        });
        confirm.addEventListener("click", async () => {
          confirm.disabled = cancel.disabled = true;
          try {
            await api.deleteBook(current.id);
            notice = `Deleted ${current.title}.`;
            navigate("books");
          } catch (err) {
            const d = describeError(err);
            fail(`${d.title}: ${d.text}`);
            confirm.disabled = cancel.disabled = false;
          }
        });
        slot.replaceChildren(el("div", { class: "confirm-box", role: "alertdialog", "aria-label": `Delete ${current.title}` },
          el("p", { class: "empty-title" }, `Delete “${current.title}”?`),
          el("p", {}, "It is removed from your list. This cannot be undone."),
          el("div", { class: "toolbar" }, confirm, cancel)));
        cancel.focus();
      });
      actions.push(remove);
    }

    paintCover();
    out.append(el("form", { class: "book-form", onsubmit: submit },
      preview,
      el("div", { class: "book-fields" },
        el("div", { class: "book-title-row" }, labeled("Title", title), searchButton),
        el("p", { class: "muted book-search-note" }, "Search sends the title you typed to openlibrary.org, and nothing is sent until you press it."),
        searchNote, found,
        labeled("Author", author),
        el("div", { class: "book-pair" },
          el("div", { class: "field" }, el("span", { class: "muted" }, "Status"), status.node),
          el("div", { class: "field" }, el("span", { class: "muted" }, "Rating"), rating.node)),
        el("div", { class: "book-pair" }, labeled("Page", page), labeled("Pages", pages)),
        el("div", { class: "book-pair" }, labeled("Started", started), labeled("Finished", finished)),
        error,
        el("div", { class: "toolbar" }, actions),
        slot)));
  } });
}
