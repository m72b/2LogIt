import { api } from "../api.js";
import { el, keyValues, table } from "../dom.js";
import { formatBytes, formatUptime } from "../format.js";
import { mountView } from "../view.js";

export function overview(container) {
  mountView(container, {
    title: "Overview",
    async load(out) {
      // Status first: if the engine is down this throws and shows the error state.
      const status = await api.status();
      const info = await api.dbInfo();
      out.append(
        el("h2", {}, "Engine"),
        keyValues([
          ["Status", "Running"],
          ["Engine version", status.engine_version],
          ["Uptime", formatUptime(status.uptime_secs)],
          ["Process ID", status.pid],
          ["Providers", status.provider_count],
        ]),
        el("h2", {}, "Database"),
        keyValues([
          ["Schema version", info.schema_version],
          ["Device ID", info.device_id],
          ["Database file", formatBytes(info.db_file_bytes)],
          ["WAL file", formatBytes(info.wal_file_bytes)],
        ]),
        el("h2", {}, "Rows per table"),
        table(
          [
            { label: "Table", render: (r) => r.table },
            { label: "Rows", class: "num", render: (r) => r.rows },
          ],
          info.tables,
        ),
      );
    },
  });
}