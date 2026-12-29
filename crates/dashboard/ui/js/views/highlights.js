// What was played, heard and watched most in a period, for the Calendar export
// and the year in review.
import { calendarActivity, dateKey, groupedActivity, mergeIntervals } from "./activity-data.js";

export const maxTop = 20;
export const maxAlbums = 50;
// The movie and show the user picked for a week, month or year.
const pickStorageKey = "2logit.calendar-export.picks";
export const normalize = (value) => value.trim().normalize().toLowerCase();
export const albumKey = ({ name, artist }) => JSON.stringify(["album", normalize(name), normalize(artist || "")]);
export const highlightKey = (id, item) => id === "album" ? albumKey(item)
  : ["game", "movie", "show"].includes(id) ? JSON.stringify([id, item.subjectId ?? normalize(item.name)])
  : JSON.stringify([id, normalize(item.name), normalize(item.artist || "")]);
export const placeholders = { song: "Track", artist: "Artist", album: "Album", game: "Game", movie: "Movie", show: "Show" };
// Shown with tall posters rather than square covers.
export const hasPoster = (id) => ["game", "movie", "show"].includes(id);
export const artistPhotoKey = (item) => JSON.stringify(["artist-photo", normalize(item.name)]);

// Choices of the export, remembered on this PC.
export function savedChoices(storageKey) {
  try {
    return JSON.parse(localStorage.getItem(storageKey)) || {};
  } catch {
    return {};
  }
}

export function saveChoices(storageKey, choices) {
  try {
    localStorage.setItem(storageKey, JSON.stringify(choices));
  } catch {
    // The choice still applies to this export.
  }
}

const pickSlot = (id, period, start) => JSON.stringify([id, period, dateKey(start)]);
const pickId = (item) => String(item.subjectId ?? item.name);

// The movie or show the user made the pick of a period, or the most watched one.
export function pickedItem(id, period, start, watched) {
  const wanted = savedChoices(pickStorageKey)[pickSlot(id, period, start)];
  return watched.find((item) => pickId(item) === wanted) || watched[0];
}

export function savePick(id, period, start, item) {
  saveChoices(pickStorageKey, { ...savedChoices(pickStorageKey), [pickSlot(id, period, start)]: pickId(item) });
}

export function shortTime(ms) {
  const minutes = Math.floor(ms / 60000);
  if (!minutes) return "less than 1m";
  const hours = Math.floor(minutes / 60);
  return (hours ? hours + "h " : "") + minutes % 60 + "m";
}

export const episodeText = (count) => count + (count === 1 ? " episode" : " episodes");

// The line below a game, movie or show. Movies have none: their time is not shown.
export function posterInfo(id, item) {
  if (id === "movie") return "";
  if (id === "show" && item.episodes) return episodeText(item.episodes) + " watched (" + shortTime(item.duration) + ")";
  const time = shortTime(item.duration) + (id === "game" ? " played" : " watched");
  return time[0].toUpperCase() + time.slice(1);
}

// An episode counts as watched once more than half of it was played. Without a known
// length, the usual length of the show's other episodes is used, or 20 minutes.
function watchedEpisodes(groups, spans) {
  const lengths = new Map();
  const showLengths = new Map();
  for (const span of spans) {
    if (!(span.episode_length_ms > 0) || lengths.has(span.effective_subject_id)) continue;
    lengths.set(span.effective_subject_id, span.episode_length_ms);
    if (!showLengths.has(span.show_subject_id)) showLengths.set(span.show_subject_id, []);
    showLengths.get(span.show_subject_id).push(span.episode_length_ms);
  }
  for (const known of showLengths.values()) known.sort((a, b) => a - b);
  return groups.filter(({ span, duration }) => {
    const known = showLengths.get(span.show_subject_id);
    const length = lengths.get(span.effective_subject_id) ?? known?.[Math.floor(known.length / 2)] ?? 20 * 60000;
    return duration > length / 2;
  });
}

// Track subject ids behind a ranked item, most played first. They only locate local
// covers; they never change how anything is ranked.
function trackTime(tracks, group) {
  const id = group.span.effective_subject_id;
  if (id == null || group.span.effective_subject_kind !== "music_track") return;
  tracks.set(id, (tracks.get(id) || 0) + (group.duration || 0));
}

function sortedTrackIds(tracks) {
  return [...tracks].sort((a, b) => b[1] - a[1]).map(([id]) => id);
}

function rank(groups, identity) {
  const entries = new Map();
  for (const group of groups) {
    const item = identity(group.span, group);
    if (!item?.name) continue;
    const key = JSON.stringify([normalize(item.name), normalize(item.artist || ""), item.subjectId ?? null]);
    if (!entries.has(key)) entries.set(key, { ...item, intervals: [], tracks: new Map() });
    const entry = entries.get(key);
    entry.cover ||= item.cover;
    entry.fromGameLobby ||= item.fromGameLobby;
    for (const interval of group.intervals) entry.intervals.push(interval);
    trackTime(entry.tracks, group);
  }
  return [...entries.values()].map(({ intervals, tracks, ...item }) => ({
    ...item,
    trackIds: sortedTrackIds(tracks),
    duration: mergeIntervals(intervals).reduce((total, [start, end]) => total + end - start, 0),
  })).sort((a, b) => b.duration - a.duration || a.name.localeCompare(b.name));
}

export function calendarHighlights(spans, start, end) {
  const eligible = calendarActivity(spans);
  const music = eligible.filter((span) =>
    span.kind === "media_playback" && span.effective_subject_kind === "music_track"
    && (span.track_artist?.trim() || span.track_album?.trim() || span.track_album_artist?.trim()));
  const songs = groupedActivity(music, +start, +end, { separateAlbums: true })
    .map((group) => {
      const span = group.span;
      const name = span.effective_subject_name || "";
      const split = name.indexOf(" - ");
      const artist = span.track_artist?.trim() || (split > 0 ? name.slice(0, split).trim() : span.track_album_artist?.trim() || "");
      const prefix = artist + " - ";
      const track = artist && normalize(name.slice(0, prefix.length - 3)) === normalize(artist) && name.slice(prefix.length - 3, prefix.length) === " - "
        ? name.slice(prefix.length) : name;
      return { ...group, span: { ...span, track, artist } };
    });
  const games = groupedActivity(eligible.filter((span) => span.kind === "game_session"), +start, +end);
  const films = groupedActivity(eligible.filter((span) => span.effective_subject_kind === "movie"), +start, +end);
  const episodeSpans = eligible.filter((span) => span.effective_subject_kind === "tv_episode" && span.show_name);
  const episodes = watchedEpisodes(groupedActivity(episodeSpans, +start, +end), episodeSpans);
  const episodeCounts = new Map();
  for (const { span } of episodes) {
    episodeCounts.set(span.show_subject_id, (episodeCounts.get(span.show_subject_id) || 0) + (span.episode_count || 1));
  }
  // Some players only report the show, not the episode.
  const wholeShows = groupedActivity(eligible.filter((span) => span.effective_subject_kind === "tv_show"), +start, +end);
  const albumOf = (span) => ({
    name: span.track_album?.trim(),
    artist: span.track_album_artist?.trim() || span.artist,
  });
  const albums = rank(songs, albumOf);
  const albumTracks = new Map();
  for (const group of songs) {
    const album = albumOf(group.span);
    if (!album.name) continue;
    const key = albumKey({ name: album.name, artist: album.artist });
    if (!albumTracks.has(key)) albumTracks.set(key, new Map());
    trackTime(albumTracks.get(key), group);
  }
  for (const [key, tracks] of albumTracks) albumTracks.set(key, sortedTrackIds(tracks));
  const coverOf = (span) => {
    const album = albumOf(span);
    return album.name && album.artist ? album : null;
  };
  // Everything watched in this period; the user can make any of it the pick.
  const movies = rank(films, (span) => ({ name: span.effective_subject_name, subjectId: span.effective_subject_id }));
  const shows = rank([...episodes, ...wholeShows], (span) => span.effective_subject_kind === "tv_show"
    ? { name: span.effective_subject_name, subjectId: span.effective_subject_id }
    : { name: span.show_name, subjectId: span.show_subject_id })
    .map((show) => ({ ...show, episodes: episodeCounts.get(show.subjectId) || 0 }));
  const ranked = {
    song: rank(songs, (span) => ({ name: span.track, artist: span.artist, cover: coverOf(span) })),
    artist: rank(songs, (span) => ({ name: span.artist, cover: coverOf(span) })),
    game: rank(games, (span, group) => ({
      name: span.effective_subject_name, subjectId: span.effective_subject_id, fromGameLobby: group.fromGameLobby,
    })),
    movie: movies,
    show: shows,
  };
  const top = Object.fromEntries(Object.entries(ranked).map(([id, items]) => [id, items.slice(0, maxTop)]));
  return {
    song: top.song[0],
    artist: top.artist[0],
    album: albums[0],
    game: top.game[0],
    movie: top.movie[0],
    show: top.show[0],
    albums: albums.slice(0, maxAlbums),
    albumTracks,
    top,
    watched: { movie: movies, show: shows },
    // Everything of the period, and the groups with their times.
    ranked,
    groups: { game: games, music: songs, video: [...films, ...groupedActivity(episodeSpans, +start, +end), ...wholeShows] },
  };
}
