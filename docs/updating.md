# In-app updates

SIWC Hub updates itself through Tauri's updater plugin. The pattern is
copied from RMA (`src-tauri/src/updates.rs`, `src/updates.ts`), minus
RMA's delta patches and daemon: SIWC Hub's proxy runs in the app process,
so installing replaces the whole app in one step.

## What the user sees

- About 30 seconds after launch, and every two hours while the app runs,
  the app quietly checks its channel's feed (`latest.json` on this repo's
  GitHub releases). Automatic checks can be turned off under **Settings → Software**;
  **Check now** works any time.
- When a check finds a newer signed release, a reserved slot in the sidebar
  shows an **Update available** badge,
  and the Updates row shows the new version.
- Clicking either opens a confirmation with the target version, the
  release date and the release notes. One click on **Install and restart**
  installs; the download usually already finished in the background during
  the check, and shows a progress bar when it has not. The app restarts
  into the new version by itself.
- Installing always waits for that click. A download whose signature does
  not verify against the public key the app was built with is refused, and
  the running app is left alone.

Windows, macOS and Linux AppImages install in place. `.deb`, `.rpm` and
pacman installs cannot be replaced by the updater (a package manager owns
them), so those builds get an **Open release page** button instead. The
feed's `page` is only ever opened over https, and only the page the feed
announced: the console never sends a URL.

## Channels

Two apps come from this codebase, with separate identities, updater
feeds and signing keys, so a nightly install is never offered a stable
build or the reverse:

| | stable | nightly |
|---|---|---|
| app identity | `io.siwchub.desktop` | `io.siwchub.desktop.nightly` |
| feed | `releases/latest/download/latest.json` | `releases/download/nightly/latest.json` |
| version | the `vX.Y.Z` tag, which must match `tauri.conf.json` | `<next patch>-nightly.<UTC stamp>`, e.g. `0.1.1-nightly.202612180700` |
| config | `src-tauri/tauri.conf.json` | `src-tauri/tauri.nightly.conf.json` overlay, merged in CI |

Installing the nightly for the first time is a separate install next to
the stable one. Older nightlies built before the updater existed (same
identity as stable, version `0.1.0`) need one manual install to switch.

The macOS build is arm64-only, so the feed carries `darwin-aarch64` and no
`darwin-x86_64` entry.

## Keys (read this before losing them)

One key pair per channel. Public halves are committed in the two config
files above. Private keys and passwords live **outside** this repository,
in the GitHub Actions secrets, with a backup on the maintainer's machine
(`~/.tauri/siwc-hub/`):

| Channel | GitHub secret: private key | GitHub secret: password |
|---|---|---|
| stable | `TAURI_SIGNING_PRIVATE_KEY` | `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` |
| nightly | `NIGHTLY_TAURI_SIGNING_PRIVATE_KEY` | `NIGHTLY_TAURI_SIGNING_PRIVATE_KEY_PASSWORD` |

Losing a private key (or its password) means the next release cannot reach
installed copies as an update; users reinstall by hand, and the new
release must be built with a new key pair whose public half replaces the
one in the config. Back the keys up somewhere safe and offline.

Publishing builds refuse to run without their channel's key. CI-only builds
(pull requests, and manual runs on a branch other than `main`) run unsigned
and publish nothing.

## How a release is assembled

`.github/workflows/build.yml` does it, with macOS following in `macos.yml`:

1. `plan` decides the channel and version once, and whether the run
   publishes (only `main` and `v*` tags do). `test` runs the frontend type
   check and build, then `cargo test`, on Windows and Linux.
2. Each OS build stages version-free installers beside their `.sig` files
   (`SIWC-Hub-Setup-x64.exe`, `SIWC-Hub-x86_64.AppImage`,
   `SIWC-Hub-aarch64.app.tar.gz`, plus the `.msi`/`.deb`/`.rpm`/pacman/
   `.dmg` manual downloads; nightly Windows builds NSIS only, since the
   MSI bundler rejects prerelease versions). Version-free names keep the feed's URLs
   stable across releases.
3. `publish` runs when the tests passed. It writes `latest.json` from the
   staged signatures with `scripts/updater-manifest.mjs`, which refuses a
   manifest without Windows and Linux. It then clears the previous nightly's assets when the channel is
   nightly (stable tags are immutable), and publishes everything in the
   one release. The release body becomes the feed's `notes`, shown in
   the app's update dialog.
4. `publish` starts `.github/workflows/macos.yml`, which builds macOS in a
   run of its own and adds its files and `darwin-aarch64` feed entry to the
   release. macOS is optional: if GitHub has no runner for it, only that run
   fails, and installed macOS copies get no update until a later release.

## Cutting a stable release

For custom in-app release notes add `release-notes/vX.Y.Z.md` before tagging.
Bump `version` in `package.json`, `src-tauri/Cargo.toml`, their lockfiles and
`src-tauri/tauri.conf.json` together, push `main`, then tag and push
`vX.Y.Z`. The workflow refuses a tag that does not match
`tauri.conf.json`. Only a plain `vX.Y.Z` tag writes the stable feed,
because the stable app reads `releases/latest`, which a prerelease must
not move.

## Proving it

Before relying on a channel: install the build before the one you test,
push the next build, and check that the installed app offers it, installs
on one click, and comes back on the new version with accounts intact.
Older builds without the updater need one manual install first.
