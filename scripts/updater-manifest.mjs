// Writes the in-app updater's latest.json for a release: each platform's signed
// update and its signature, from the .sig files the release's builds staged
// beside their version-free installers (only builds made with a signing key
// have them). Two channels share one shape:
//
// - stable: the workflow's `publish` job runs it for a vX.Y.Z tag and ships
//   latest.json in the same release, so `releases/latest/download/latest.json`
//   (the endpoint in tauri.conf.json) always describes the release it sits in.
// - nightly: the same publish job writes it into the rolling `nightly`
//   prerelease (the endpoint in tauri.nightly.conf.json), after clearing the
//   previous nightly's assets, so the download URLs never change.
//
// Usage:
//   node scripts/updater-manifest.mjs <tag> <owner/repo> <sig-dir>
//   node scripts/updater-manifest.mjs --nightly <version> <owner/repo> <sig-dir>
//
// Every URL it writes points at this repository's own release, and the app
// verifies each download against the public key it was built with, so a
// manifest can name a file but never vouch for one. `page` is the release page
// the app's badge opens; Tauri's plugin ignores it.
import { existsSync, readFileSync, readdirSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

// The version-free names the platform jobs stage (build.yml), and the
// updater's platform keys each one serves. The macOS build is arm64-only, so
// it serves darwin-aarch64; there is no darwin-x86_64 build to offer.
export const UPDATE_ASSETS = {
  "SIWC-Hub-Setup-x64.exe": ["windows-x86_64"],
  "SIWC-Hub-x86_64.AppImage": ["linux-x86_64"],
  "SIWC-Hub-aarch64.app.tar.gz": ["darwin-aarch64"],
};

// Windows and Linux must be in the feed. macOS builds separately (macos.yml) and
// is added with `--add` when it arrives; until then installed macOS copies are
// offered nothing.
export const REQUIRED_PLATFORMS = ["windows-x86_64", "linux-x86_64"];

const OWNER_REPO = /^[A-Za-z0-9_.-]+\/[A-Za-z0-9_.-]+$/;

/// The manifest for one release, from `sigs` ({ asset name: signature text }).
/// Stable: `tag` is vX.Y.Z. Nightly: `channel: 'nightly'` and `version` is the
/// nightly version string; its files live under the rolling `nightly` tag.
/// Throws on anything that would make a manifest point somewhere else, or
/// miss a required platform.
export function updaterManifest({
  channel = "stable",
  tag,
  version,
  repo,
  sigs,
  notes = "",
  date = new Date(),
}) {
  let release; // the release tag the manifest's files live under
  let shownVersion;
  if (channel === "stable") {
    // A stable version only: latest.json sits at releases/latest, so a
    // pre-release named here would be offered to every installed copy.
    const v = /^v(\d+\.\d+\.\d+)$/.exec(tag ?? "")?.[1];
    if (!v) throw new Error(`not a stable version tag: ${tag}`);
    release = tag;
    shownVersion = v;
  } else if (channel === "nightly") {
    if (!/^\d+\.\d+\.\d+-nightly\.\d{12}$/.test(version ?? "")) {
      throw new Error(`not a nightly version: ${version}`);
    }
    release = "nightly";
    shownVersion = version;
  } else {
    throw new Error(`unknown channel: ${channel}`);
  }
  if (!OWNER_REPO.test(repo ?? "")) throw new Error(`not an owner/repo: ${repo}`);
  const platforms = platformEntries(sigs, repo, release);
  for (const key of REQUIRED_PLATFORMS) {
    if (!platforms[key]) throw new Error(`no signed update for ${key}`);
  }
  return {
    version: shownVersion,
    notes: String(notes).slice(0, 4000),
    pub_date: date.toISOString(),
    platforms,
    page: `https://github.com/${repo}/releases/tag/${release}`,
  };
}

function platformEntries(sigs, repo, release) {
  const platforms = {};
  for (const [name, signature] of Object.entries(sigs)) {
    if (!Object.hasOwn(UPDATE_ASSETS, name)) continue;
    const text = String(signature).trim();
    if (!text) throw new Error(`${name}.sig is empty`);
    const url = `https://github.com/${repo}/releases/download/${release}/${encodeURIComponent(name)}`;
    for (const key of UPDATE_ASSETS[name]) platforms[key] = { signature: text, url };
  }
  return platforms;
}

/// An existing manifest with the platforms in `sigs` added.
export function addPlatforms(manifest, { tag, repo, sigs }) {
  if (!OWNER_REPO.test(repo ?? "")) throw new Error(`not an owner/repo: ${repo}`);
  const added = platformEntries(sigs, repo, tag);
  if (!Object.keys(added).length) throw new Error("no signed update to add");
  return { ...manifest, platforms: { ...manifest.platforms, ...added } };
}

function readSigs(dir) {
  const sigs = {};
  for (const file of readdirSync(dir).filter((f) => f.endsWith(".sig"))) {
    sigs[file.slice(0, -".sig".length)] = readFileSync(join(dir, file), "utf8");
  }
  return sigs;
}

function main(argv) {
  if (argv[0] === "--add") {
    const [, file, tag, repo, dir] = argv;
    const manifest = JSON.parse(readFileSync(file, "utf8"));
    const next = addPlatforms(manifest, { tag, repo, sigs: readSigs(dir) });
    process.stdout.write(`${JSON.stringify(next, null, 2)}\n`);
    return;
  }
  const nightly = argv[0] === "--nightly";
  const [first, repo, dir] = nightly ? argv.slice(1) : argv;
  if (!first || !repo || !dir) {
    console.error("usage: node scripts/updater-manifest.mjs <tag> <owner/repo> <sig-dir>");
    console.error("       node scripts/updater-manifest.mjs --nightly <version> <owner/repo> <sig-dir>");
    process.exit(2);
  }
  const sigs = readSigs(dir);
  // Release notes shown in the app's update dialog: the publish job passes
  // the release body in SIWC_UPDATE_NOTES; a release-notes/<tag>.md beside the
  // workflow also works for hand-cut releases.
  let notes = process.env.SIWC_UPDATE_NOTES ?? "";
  if (!notes && !nightly) {
    const notesFile = join("release-notes", `${first}.md`);
    notes = existsSync(notesFile) ? readFileSync(notesFile, "utf8") : "";
  }
  let manifest;
  if (nightly) {
    manifest = updaterManifest({ channel: "nightly", version: first, repo, sigs, notes });
  } else {
    manifest = updaterManifest({ tag: first, repo, sigs, notes });
  }
  process.stdout.write(`${JSON.stringify(manifest, null, 2)}\n`);
}

if (process.argv[1] && fileURLToPath(import.meta.url) === process.argv[1]) main(process.argv.slice(2));
