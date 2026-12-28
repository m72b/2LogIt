// Prepares a release from the signed installer in BUNDLE_DIR (2LogIt_<version>_x64-setup.exe and
// the .sig written by `tauri signer sign`): copies the installer to <outDir> and writes
// <outDir>/latest.json in Tauri's static updater format.
//
// Usage: BUNDLE_DIR=<dir> node .github/scripts/updater-manifest.mjs <version> <outDir> [notesFile]
// Prints the installer's file name and, on GitHub Actions, sets the step output `asset` to it.
// This only checks that the signature names the version; verify-minisign.mjs checks it for real.
import { appendFileSync, copyFileSync, existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'

// Installed copies will accept installers from this repository only.
const REPO = 'm72b/2LogIt'
const BUNDLE_DIR = process.env.BUNDLE_DIR

function fail(message) {
  console.error(`::error::${message}`)
  process.exit(1)
}

const [version, outDir, notesFile] = process.argv.slice(2)
if (!/^\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?$/.test(version ?? '')) fail(`Not a release version: ${version}`)
if (!outDir) fail('Missing the output folder')
if (!BUNDLE_DIR) fail('BUNDLE_DIR is not set')

const asset = `2LogIt_${version}_x64-setup.exe`
const installer = join(BUNDLE_DIR, asset)
for (const file of [installer, `${installer}.sig`]) if (!existsSync(file)) fail(`${file} is missing`)
const signature = readFileSync(`${installer}.sig`, 'utf8').trim()

const decoded = Buffer.from(signature, 'base64').toString('utf8')
const trusted = decoded.split('\n').find(line => line.startsWith('trusted comment:')) ?? ''
if (!trusted.split('\t').includes(`version:${version}`)) {
  fail(`The signature is not bound to version ${version} (trusted comment: "${trusted}")`)
}

mkdirSync(outDir, { recursive: true })
copyFileSync(installer, join(outDir, asset))
const notes = notesFile && existsSync(notesFile) ? readFileSync(notesFile, 'utf8').trim() : ''
const manifest = {
  version,
  notes: notes || `2LogIt ${version}`,
  pub_date: new Date().toISOString().replace(/\.\d{3}Z$/, 'Z'),
  platforms: {
    'windows-x86_64': { signature, url: `https://github.com/${REPO}/releases/download/v${version}/${asset}` }
  }
}
writeFileSync(join(outDir, 'latest.json'), JSON.stringify(manifest, null, 2) + '\n')
if (process.env.GITHUB_OUTPUT) appendFileSync(process.env.GITHUB_OUTPUT, `asset=${asset}\n`)
console.log(asset)
