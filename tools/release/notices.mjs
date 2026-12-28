// Writes the licence texts of every crate that ends up in the Windows programs.
//   node tools/release/notices.mjs <file>
import fs from "node:fs";
import path from "node:path";
import { execFileSync } from "node:child_process";
const meta = JSON.parse(execFileSync("cargo", ["metadata", "--format-version", "1", "--locked", "--filter-platform", "x86_64-pc-windows-msvc"], { encoding: "utf8", maxBuffer: 1 << 28 }));
const nodes = new Map(meta.resolve.nodes.map((n) => [n.id, n])), pkgs = new Map(meta.packages.map((p) => [p.id, p]));
const seen = new Set(), todo = [...meta.workspace_members];
while (todo.length) {
  const id = todo.pop();
  if (seen.has(id)) continue;
  seen.add(id);
  for (const d of nodes.get(id).deps) if (d.dep_kinds.some((k) => k.kind === null)) todo.push(d.pkg);
}
const list = [...seen].map((id) => pkgs.get(id)).filter((p) => p.source).sort((a, b) => a.name.localeCompare(b.name));
const texts = new Map(), licences = {}, missing = [];
for (const p of list) {
  licences[p.license ?? "?"] = (licences[p.license ?? "?"] ?? 0) + 1;
  const dir = path.dirname(p.manifest_path);
  const files = fs.readdirSync(dir).filter((f) => /^(licen[cs]e|copying|copyright|notice|unlicense)/i.test(f) && fs.statSync(path.join(dir, f)).isFile());
  if (!files.length) missing.push(`${p.name} ${p.version} (${p.license})`);
  for (const f of files) {
    const t = fs.readFileSync(path.join(dir, f), "utf8").replace(/\r\n/g, "\n").trim();
    if (!texts.has(t)) texts.set(t, []);
    texts.get(t).push(`${p.name} ${p.version}`);
  }
}
let out = "2LogIt includes the following open-source software.\n\n" + list.map((p) => `${p.name} ${p.version} - ${p.license ?? "see text"} - ${p.repository ?? "https://crates.io/crates/" + p.name}`).join("\n") + "\n";
for (const [t, who] of texts) out += `\n${"=".repeat(78)}\n${[...new Set(who)].join(", ")}\n${"-".repeat(78)}\n${t}\n`;
fs.writeFileSync(process.argv[2], out);
console.log(list.length, "crates", out.length, "characters", JSON.stringify(licences, null, 1));
console.log("without a licence file:", missing.join("; "));
