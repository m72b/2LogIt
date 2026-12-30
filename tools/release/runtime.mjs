// Programs may only need DLLs that come with Windows. The Visual C++ runtime does not:
// it is on most PCs, but a program that needs it does not start on a fresh Windows.
import { readFileSync } from "node:fs";
import { basename } from "node:path";

/** Names of Visual C++ runtime DLLs mentioned in a program. */
export function runtimeDlls(bytes) {
  const names = bytes.toString("latin1").match(/\b(?:vcruntime|msvcp|concrt|vccorlib|vcomp)\d+\w*\.dll/gi) ?? [];
  return [...new Set(names.map((name) => name.toLowerCase()))].sort();
}

/** Throws when one of the programs needs such a DLL. */
export function checkRuntime(files) {
  for (const file of files) {
    const needed = runtimeDlls(readFileSync(file));
    if (needed.length) throw new Error(`${basename(file)} needs ${needed.join(", ")}, which a fresh Windows does not have`);
  }
}
