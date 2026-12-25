import { api } from "../api.js";
import { el } from "../dom.js";

const storageKey = (key) => "2logit.cover-release.v1:" + key;

export function savedRelease(key) {
  try {
    return localStorage.getItem(storageKey(key));
  } catch {
    return null;
  }
}

export function musicBrainzPicker(onSave) {
  const target = el("select", { "aria-label": "Artwork to replace", onchange: resetSearch });
  const title = el("input", { type: "search", maxLength: 200 });
  const artist = el("input", { type: "search", maxLength: 200 });
  const search = el("button", { type: "submit" }, "Search MusicBrainz");
  const results = el("select", { "aria-label": "MusicBrainz release", hidden: true, onchange: previewRelease });
  const preview = el("div", { class: "musicbrainz-preview" });
  const status = el("p", { class: "muted", role: "status" });
  const use = el("button", { type: "button", disabled: true, onclick: save }, "Use this cover");
  const panel = el("details", { class: "musicbrainz-picker", hidden: true },
    el("summary", {}, "Choose a MusicBrainz cover"),
    el("p", { class: "muted" }, "Search sends the title and artist you enter to MusicBrainz."),
    el("form", { onsubmit: findReleases },
      target, el("label", {}, "Release title or MusicBrainz link", title), el("label", {}, "Artist", artist), search),
    results, preview, use, status);

  let choices = [];
  let request = 0;
  let image;
  let displayedRelease;

  function setTargets(next) {
    panel.hidden = !next.length;
    if (choices.length === next.length && choices.every((item, i) => item.key === next[i].key)) return;
    const previous = target.value;
    choices = next;
    target.replaceChildren(...choices.map(({ key, label }) => el("option", { value: key }, label)));
    if (choices.some(({ key }) => key === previous)) {
      target.value = previous;
      return;
    }
    resetSearch();
  }

  function resetPreview() {
    image = null;
    displayedRelease = null;
    preview.replaceChildren();
    use.disabled = true;
  }

  function resetSearch() {
    request++;
    search.disabled = false;
    const choice = choices.find(({ key }) => key === target.value);
    title.value = choice?.title || "";
    artist.value = choice?.artist || "";
    results.hidden = true;
    results.replaceChildren();
    resetPreview();
    status.textContent = choice && savedRelease(choice.key) ? "A cover choice is saved for this entry." : "";
  }

  async function findReleases(event) {
    event.preventDefault();
    if (!title.value.trim() && !artist.value.trim()) {
      status.textContent = "Enter a release title or artist.";
      return;
    }
    const current = ++request;
    search.disabled = true;
    results.hidden = true;
    resetPreview();
    status.textContent = "Searching MusicBrainz…";
    try {
      const releases = await api.calendarMusicBrainzReleases(title.value.trim(), artist.value.trim());
      if (current !== request || !panel.isConnected) return;
      if (!releases) throw new Error();
      if (!releases.length) {
        status.textContent = "No releases found. Try a different spelling, search by artist only, or paste a MusicBrainz release link.";
        return;
      }
      results.replaceChildren(el("option", { value: "", disabled: true, selected: true }, "Select a release to preview"),
        ...releases.map(({ id, title, artist, edition }) =>
          el("option", { value: id }, [title, artist, edition].filter(Boolean).join(" · "))));
      results.hidden = false;
      status.textContent = "Choose a release to check its cover.";
    } catch {
      if (current === request) status.textContent = "MusicBrainz search is unavailable. Try again.";
    } finally {
      if (current === request) search.disabled = false;
    }
  }

  async function previewRelease() {
    const current = ++request;
    const releaseId = results.value;
    resetPreview();
    status.textContent = "Loading cover…";
    try {
      const url = await api.calendarAlbumCover(null, "", null, releaseId);
      if (!url) throw new Error();
      const candidate = el("img", { src: url, alt: "Selected release cover" });
      await candidate.decode();
      if (current !== request || !panel.isConnected) return;
      image = candidate;
      displayedRelease = releaseId;
      preview.replaceChildren(image);
      status.textContent = "";
      use.disabled = false;
    } catch {
      if (current === request) status.textContent = "Cover unavailable for this release. Try another edition.";
    }
  }

  function save() {
    if (!image || !displayedRelease) return;
    try {
      localStorage.setItem(storageKey(target.value), displayedRelease);
    } catch {
      status.textContent = "This device could not save the cover choice.";
      return;
    }
    onSave(target.value, image);
    status.textContent = "Cover saved on this device.";
  }

  return { panel, setTargets };
}
