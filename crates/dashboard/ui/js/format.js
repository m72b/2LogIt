const pad = (n, w = 2) => String(n).padStart(w, "0");

/** UTC epoch ms -> "YYYY-MM-DD HH:mm:ss" in local time. */
export function formatTime(ms) {
  if (ms === null || ms === undefined) return "";
  const d = new Date(ms);
  return (
    `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ` +
    `${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`
  );
}

/** Milliseconds -> h:mm:ss (hours may exceed 24). */
export function formatDuration(ms) {
  const total = Math.max(0, Math.round(ms / 1000));
  const h = Math.floor(total / 3600);
  const m = Math.floor((total % 3600) / 60);
  return `${h}:${pad(m)}:${pad(total % 60)}`;
}

/** Milliseconds -> "5h 45m", "47m", "<1m". */
export function formatHours(ms) {
  const minutes = Math.floor(Math.max(0, ms) / 60000);
  if (!minutes) return ms > 0 ? "<1m" : "0m";
  const h = Math.floor(minutes / 60);
  return h ? `${h}h${minutes % 60 ? ` ${pad(minutes % 60)}m` : ""}` : `${minutes}m`;
}

/** "Today", "Yesterday", or the date. */
export function dayText(ms) {
  if (ms >= startOfTodayMs() && ms < startOfTodayMs(1)) return "Today";
  if (ms >= startOfTodayMs(-1) && ms < startOfTodayMs()) return "Yesterday";
  const date = new Date(ms);
  return date.toLocaleDateString(undefined, { day: "numeric", month: "long", ...(date.getFullYear() === new Date().getFullYear() ? {} : { year: "numeric" }) });
}

export function formatBytes(n) {
  if (n < 1024) return `${n} B`;
  const units = ["KiB", "MiB", "GiB"];
  let v = n;
  let i = -1;
  do {
    v /= 1024;
    i++;
  } while (v >= 1024 && i < units.length - 1);
  return `${v.toFixed(1)} ${units[i]}`;
}

export function formatUptime(totalSeconds) {
  const h = Math.floor(totalSeconds / 3600);
  const m = Math.floor((totalSeconds % 3600) / 60);
  const s = totalSeconds % 60;
  return h > 0 ? `${h}h ${m}m ${s}s` : m > 0 ? `${m}m ${s}s` : `${s}s`;
}

/** "YYYY-MM-DD" (local) -> epoch ms of local midnight, or null. */
export function dateInputToMs(value, addDays = 0) {
  const m = /^(\d{4})-(\d{2})-(\d{2})$/.exec(value || "");
  if (!m) return null;
  return new Date(Number(m[1]), Number(m[2]) - 1, Number(m[3]) + addDays).getTime();
}

export function startOfTodayMs(addDays = 0) {
  const d = new Date();
  return new Date(d.getFullYear(), d.getMonth(), d.getDate() + addDays).getTime();
}

/** snake_case enum value -> "Snake case". */
export function humanize(s) {
  if (!s) return "";
  const t = String(s).replace(/_/g, " ").replace(/^tv\b/, "TV");
  return t.charAt(0).toUpperCase() + t.slice(1);
}