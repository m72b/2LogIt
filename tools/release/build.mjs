// Builds the unsigned Windows installer, locally and in the release workflow:
//   npm ci --ignore-scripts --prefix tools/release
//   node tools/release/build.mjs
// The engine is built first and packed into the dashboard's installer together with the licence
// texts of the open-source crates. Prints the installer's path; on GitHub Actions it also sets
// the step output `installer`.
import { execFileSync } from "node:child_process";
import { appendFileSync, copyFileSync, mkdirSync, rmSync, statSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { checkRuntime } from "./runtime.mjs";
import { appVersion } from "./version.mjs";

const TARGET = "x86_64-pc-windows-msvc";
const here = dirname(fileURLToPath(import.meta.url));
const root = resolve(here, "..", "..");
const targetDir = resolve(root, process.env.CARGO_TARGET_DIR || "target");
// tauri.release.conf.json names this folder, so it does not follow CARGO_TARGET_DIR.
const input = join(root, "target", "release-input");
const run = (program, args, cwd = root) =>
  execFileSync(program, args, { cwd, stdio: ["ignore", 2, 2], env: { ...process.env, CARGO_TARGET_DIR: targetDir } });

const version = appVersion(root);
const installer = join(targetDir, TARGET, "release", "bundle", "nsis", `2LogIt_${version}_x64-setup.exe`);
// So that a failed build cannot pass off an older installer as the new one.
rmSync(installer, { force: true });
mkdirSync(input, { recursive: true });

// With the Visual C++ runtime inside, which a fresh Windows does not have (Tauri does the same
// for the dashboard).
const staticRuntime = `target.${TARGET}.rustflags=["-C","target-feature=+crt-static"]`;
run("cargo", ["build", "--release", "--locked", "-p", "twologit-engine", "--target", TARGET, "--config", staticRuntime]);
copyFileSync(join(targetDir, TARGET, "release", "2logit-engine.exe"), join(input, `2logit-engine-${TARGET}.exe`));
run(process.execPath, [join(here, "notices.mjs"), join(input, "THIRD-PARTY-NOTICES.txt")]);
run(
  process.execPath,
  [join(here, "node_modules", "@tauri-apps", "cli", "tauri.js"), "build", "--target", TARGET, "--config", "tauri.release.conf.json", "--ci", "--", "--locked"],
  join(root, "crates", "dashboard"),
);

checkRuntime(["2logit-engine.exe", "2logit-dashboard.exe"].map((name) => join(targetDir, TARGET, "release", name)));
statSync(installer); // throws when it is missing
if (process.env.GITHUB_OUTPUT) appendFileSync(process.env.GITHUB_OUTPUT, `installer=${installer}\n`);
console.log(installer);
