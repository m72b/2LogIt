# Releasing 2LogIt

For maintainers. `.github/workflows/release.yml` builds, signs and publishes the Windows installer.

**Not ready for a public release yet.** There is no signing key, so the sign job stops with an error, and the app's updater stays off until the public key is set (step 5 of the setup).

## Test the installer build

On GitHub, open **Actions > Release > Run workflow**. This builds the unsigned installer from the chosen branch and keeps it as the artifact `unsigned` for seven days. A second, clean Windows machine then installs it, updates a running copy and uninstalls it (`tools/release/test-install.ps1`, which refuses to run anywhere else). It cannot click through the installer's pages: before a release, update an older version once by hand on a spare PC or virtual machine, with **Uninstall before installing** selected. The artifact `picture` shows the app's window on that machine. Nothing is signed or published.

On your PC (Node 24 and Rust):

```powershell
npm ci --ignore-scripts --prefix tools/release
node tools/release/build.mjs
```

The last line printed is the installer's path.

## One-time setup

Do this before the first `v*` tag is pushed. Otherwise GitHub creates the `release` environment by itself, without any protection.

1. Create a signing key on your own PC, outside the repository. Use a new key, not one from another app. Choose a password when asked:
   ```powershell
   node tools/release/node_modules/@tauri-apps/cli/tauri.js signer generate -w "$HOME\2logit-updater.key"
   ```
   Keep a backup of the key and its password somewhere safe. If the key is lost, installed copies can no longer update themselves. If it leaks, its holder can sign updates that those copies accept, and there is no way to withdraw it: publish a version with a new public key, signed with the old key, as soon as possible.
2. In **Settings > Environments**, create `release`. Add yourself as **required reviewer**, and under **Deployment branches and tags** allow only the tag rule `v*`.
3. Add two secrets to that environment, not to the repository: `TAURI_SIGNING_PRIVATE_KEY` (the contents of the key file) and `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`.
4. In **Settings > Rules > Rulesets**, add a tag ruleset for `v*` so that only you can create, change or delete those tags.
5. Put the public key (the contents of the `.pub` file) into `crates/dashboard/tauri.conf.json` as `plugins.updater.pubkey`. This also turns on **Settings > General > Updates** in release builds.

Never commit the private key or its password.

## Cut a release

1. Set the same version in `Cargo.toml` and `crates/dashboard/tauri.conf.json`, update `Cargo.lock` and `CHANGELOG.md`, push, and wait until CI passes.
2. Tag that commit. The tag's message becomes the release notes:
   ```powershell
   git tag -a v0.9.0 -m "Release notes"
   ```
   ```powershell
   git push origin v0.9.0
   ```
3. Approve the sign job when GitHub asks, within seven days. Do not move the tag: the workflow refuses to publish if it no longer names the commit that was built, and it only releases commits on `main`.

| Job | What it does | What it can access |
| --- | --- | --- |
| build | Checks the tag against the app's version and builds the installer | No secrets |
| test | Installs, updates and uninstalls it on a clean Windows machine | No secrets |
| sign | Signs the installer, writes `latest.json` and checks the signature separately | The signing key, after your approval |
| publish | Creates the release with the installer, its `.sig` and `latest.json` | May write releases; runs no project code |

Versions such as `0.9.0-rc.1` are published as pre-releases and are not offered as updates.

## Updates in the app

Installed copies read `latest.json` from the release marked **Latest** (`crates/dashboard/src/updates.rs`). They only accept a newer version whose installer belongs to that release of this repository and is signed for exactly that version. Then they copy the database, and the installer stops the engine and starts everything again.

The complete path can only be tried with two real releases. After the first one, publish a small second one and update a spare PC or virtual machine before announcing it.

## If a release goes wrong

Do not replace files in a published release. Fix the problem and publish a higher version. Until then, mark the previous release as **Latest** so the bad one is no longer offered.

An older 2LogIt refuses a database that a newer version has changed. Going back means restoring the copy made before the update.

## Pinned versions

Actions are pinned to commits, Rust in `rust-toolchain.toml` and the Tauri CLI in `tools/release/package-lock.json`. Change them on purpose, then run a test build.
