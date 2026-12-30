// node --test ".github/scripts/*.test.mjs"
// The version check, the update manifest and the workflow's own rules.
import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import test from 'node:test'
import { fileURLToPath } from 'node:url'
import { appVersion, checkTag } from '../../tools/release/version.mjs'
import { runtimeDlls } from "../../tools/release/runtime.mjs";

const here = dirname(fileURLToPath(import.meta.url))
const root = resolve(here, '..', '..')
const workflow = readFileSync(join(here, '..', 'workflows', 'release.yml'), 'utf8').replace(/\r\n/g, '\n')

function inTemp(body) {
  const dir = mkdtempSync(join(tmpdir(), '2logit-release-'))
  try { return body(dir) } finally { rmSync(dir, { recursive: true, force: true }) }
}

function versions(cargo, tauri) {
  return inTemp(dir => {
    mkdirSync(join(dir, 'crates', 'dashboard'), { recursive: true })
    writeFileSync(join(dir, 'Cargo.toml'), `[workspace]\r\nmembers = []\r\n\r\n[workspace.package]\r\nedition = "2024"\r\nversion = "${cargo}"\r\n\r\n[workspace.dependencies]\r\nx = { version = "9.9.9" }\r\n`)
    writeFileSync(join(dir, 'crates', 'dashboard', 'tauri.conf.json'), JSON.stringify({ version: tauri }))
    return appVersion(dir)
  })
}

test('the app has one version, and only its own tag matches', () => {
  const version = appVersion(root)
  checkTag(`v${version}`, version)
  for (const tag of [version, `v${version}0`, `v${version}-rc.1`, '', undefined]) assert.throws(() => checkTag(tag, version), /does not match/)
  assert.equal(versions('1.2.3-rc.1', '1.2.3-rc.1'), '1.2.3-rc.1')
  assert.throws(() => versions('1.2.3', '1.2.4'), /tauri\.conf\.json has 1\.2\.4/)
  assert.throws(() => versions('1.2', '1.2'), /Not a version/)
})

function manifest(version, { signed = version, notes } = {}) {
  return inTemp(dir => {
    const name = `2LogIt_${version}_x64-setup.exe`
    writeFileSync(join(dir, name), 'not a real installer')
    const trusted = `trusted comment: timestamp:1\tfile:${name}\tversion:${signed}`
    writeFileSync(join(dir, `${name}.sig`), Buffer.from(`untrusted comment: test\nAAAA\n${trusted}\nBBBB\n`).toString('base64'))
    const args = [join(here, 'updater-manifest.mjs'), version, join(dir, 'out')]
    if (notes) { writeFileSync(join(dir, 'notes.txt'), notes); args.push(join(dir, 'notes.txt')) }
    const asset = execFileSync(process.execPath, args, { encoding: 'utf8', stdio: 'pipe', env: { ...process.env, BUNDLE_DIR: dir, GITHUB_OUTPUT: '' } }).trim()
    assert.equal(readFileSync(join(dir, 'out', asset), 'utf8'), 'not a real installer')
    return JSON.parse(readFileSync(join(dir, 'out', 'latest.json'), 'utf8'))
  })
}

test('the manifest names the version, the notes and the installer in this repository', () => {
  const m = manifest('1.2.3', { notes: 'Fixed "things"\n' })
  assert.equal(m.version, '1.2.3')
  assert.equal(m.notes, 'Fixed "things"')
  assert.equal(m.platforms['windows-x86_64'].url, 'https://github.com/m72b/2LogIt/releases/download/v1.2.3/2LogIt_1.2.3_x64-setup.exe')
  assert.equal(manifest('1.2.3').notes, '2LogIt 1.2.3')
})

test('a signature for another version and a bad version are refused', () => {
  assert.throws(() => manifest('1.2.3', { signed: '1.2.2' }), { status: 1 })
  assert.throws(() => manifest('1.2.3', { signed: '1.2.30' }), { status: 1 })
  assert.throws(() => execFileSync(process.execPath, [join(here, 'updater-manifest.mjs'), '../1.2.3', 'x'], { stdio: 'pipe', env: { ...process.env, BUNDLE_DIR: here } }), { status: 1 })
})

test('the workflow keeps its limits', () => {
  for (const line of workflow.split('\n').filter(l => /\buses:/.test(l))) assert.match(line, /@[0-9a-f]{40} # v\d/, line)
  const job = name => workflow.split(`\n  ${name}:\n`)[1].split(/\n {2}(?:#|\w+:\n)/)[0]
  assert.match(workflow, /\npermissions: \{\}\n/)
  // Only the sign job reads secrets, in its protected environment; only publish may write.
  for (const name of ['build', 'test', 'publish']) assert.ok(!job(name).includes('secrets.'), name)
  assert.ok(!job('test').includes('write'))
  // Nothing is signed before the installer passed its test.
  assert.match(job('sign'), /\n? {4}needs: \[build, test\]\n/)
  assert.match(job('sign'), /\n {4}environment: release\n/)
  assert.ok(!job('build').includes('write') && !/contents: write/.test(job('sign')))
  // Only commits on main, and only while the tag still names the commit that was built.
  assert.ok(job('build').includes('/compare/main...$GITHUB_SHA') && job('publish').includes('[ "$commit" != "$GITHUB_SHA" ]'))
  // A run started by hand never signs or publishes.
  for (const name of ['sign', 'publish']) assert.match(job(name), /\n {4}if: github\.event_name == 'push'\n/)
})

test("a program that needs the Visual C++ runtime is recognised", () => {
  const program = (...names) => Buffer.from("MZ\0" + names.join("\0") + "\0");
  assert.deepEqual(
    runtimeDlls(program("KERNEL32.dll", "VCRUNTIME140.dll", "MSVCP140.dll", "VCRUNTIME140_1.dll", "vcruntime140.dll")),
    ["msvcp140.dll", "vcruntime140.dll", "vcruntime140_1.dll"],
  );
  assert.deepEqual(runtimeDlls(program("KERNEL32.dll", "api-ms-win-crt-heap-l1-1-0.dll", "bcryptprimitives.dll")), []);
});
