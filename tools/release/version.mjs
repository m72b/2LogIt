// The app's version, which Cargo.toml and tauri.conf.json must agree on.
//   node tools/release/version.mjs [tag]
// Prints the version. With a tag (v1.2.3) it also fails unless the tag names that version.
import { readFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

export function appVersion(root) {
  const cargo = readFileSync(join(root, "Cargo.toml"), "utf8").match(/^\[workspace\.package\]\r?\n(?:(?!\[).*\r?\n)*?version = "([^"]+)"/m)?.[1];
  const tauri = JSON.parse(readFileSync(join(root, "crates", "dashboard", "tauri.conf.json"), "utf8")).version;
  if (!/^\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?$/.test(cargo ?? "")) throw new Error(`Not a version in Cargo.toml: ${cargo}`);
  if (cargo !== tauri) throw new Error(`Cargo.toml has version ${cargo}, tauri.conf.json has ${tauri}`);
  return cargo;
}

export function checkTag(tag, version) {
  if (tag !== `v${version}`) throw new Error(`The tag ${tag} does not match the app's version ${version}`);
}

if (import.meta.url === pathToFileURL(process.argv[1] ?? "").href) {
  try {
    const version = appVersion(resolve(dirname(fileURLToPath(import.meta.url)), "..", ".."));
    if (process.argv.length > 2) checkTag(process.argv[2], version);
    console.log(version);
  } catch (error) {
    console.error(`::error::${error.message}`);
    process.exit(1);
  }
}
