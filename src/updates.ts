// Updates, as the console knows them: what the last look found, and a look
// every two hours while the app runs (unless the user turned that off). The
// shell does the looking and the installing through Tauri's updater, which
// verifies every download against the public key the app was built with.
// Adapted from RMA's updates.js, minus the running-chat warnings.
//
// The look is the updater plugin's own request for the release's latest.json,
// and nothing else: the console adds no id, no count and no header of its own.

import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

const AUTO_KEY = "siwc-check-updates";
const LAST_KEY = "siwc-last-update-check";

const HOUR = 3600 * 1000;
// The launch look waits for the app to come up, so it never competes with the
// proxy starting or the first paint. Every launch looks once, whatever the
// last look was: a restart is the user saying they want to see what is new.
export const FIRST_LOOK_AFTER = 30_000;
// How long after a look the next one is due.
export const LOOK_EVERY = 2 * HOUR;
// How often a running app asks whether a look is due. Asking reads one number
// from storage, so it is free. A look lands at the first ask after two hours
// have passed, so it can be up to this long after the two hours.
export const ASK_EVERY = 5 * 60 * 1000;

export interface AvailableUpdate {
  version: string;
  notes: string | null;
  date: string | null;
  page: string | null;
  can_install: boolean;
  ready: boolean;
}

export interface UpdateCheck {
  enabled: boolean;
  available: AvailableUpdate | null;
}

export interface UpdateState {
  checking: boolean;
  enabled: boolean;
  available: AvailableUpdate | null;
  error: string | null;
  checkedAt: number | null;
  installing: boolean;
  /** Download percent 0-100 while an installer is fetched, else null. */
  progress: number | null;
}

let state: UpdateState = {
  checking: false,
  enabled: true,
  available: null,
  error: null,
  checkedAt: null,
  installing: false,
  progress: null,
};
const listeners = new Set<() => void>();

function set(change: Partial<UpdateState>) {
  state = { ...state, ...change };
  for (const fn of listeners) fn();
}

export function updateState(): UpdateState {
  return state;
}

export function subscribeUpdates(fn: () => void): () => void {
  listeners.add(fn);
  return () => listeners.delete(fn);
}

// The Updates row must distinguish a successful check from a build with no
// signing key, a failed request, and a result that has not arrived yet.
export type AboutUpdateStatus =
  | "installing"
  | "checking"
  | "error"
  | "unavailable"
  | "available"
  | "idle"
  | "current";

export function aboutUpdateStatus(s: UpdateState): AboutUpdateStatus {
  if (s.installing) return "installing";
  if (s.checking) return "checking";
  if (s.error) return "error";
  if (s.enabled === false) return "unavailable";
  if (s.available) return "available";
  return s.checkedAt ? "current" : "idle";
}

function readAuto(storage: Storage): boolean {
  try {
    return storage.getItem(AUTO_KEY) !== "off";
  } catch {
    return true;
  }
}

export function autoCheck(): boolean {
  return typeof localStorage === "undefined" ? true : readAuto(localStorage);
}

export function setAutoCheck(on: boolean) {
  try {
    localStorage.setItem(AUTO_KEY, on ? "on" : "off");
  } catch {
    /* storage unavailable: the default (on) stays */
  }
  set({});
}

/// Whether the automatic look is due. A last look in the future means the
/// clock was set back, and waiting for it to catch up could take years.
export function isDue({
  auto,
  last,
  now,
}: {
  auto: boolean;
  last: number;
  now: number;
}): boolean {
  if (!auto) return false;
  if (!Number.isFinite(last) || last <= 0 || last > now) return true;
  return now - last >= LOOK_EVERY;
}

/// Ask the shell whether a newer signed release exists. The shell answers
/// `{ enabled, available }`: a build without the signing key's public half
/// is not switched on and asks nothing of the network.
export async function checkForUpdates(): Promise<void> {
  if (state.checking || state.installing) return;
  set({ checking: true, error: null });
  try {
    const found = await invoke<UpdateCheck>("update_check");
    // An install that began meanwhile keeps the offer it is installing.
    if (state.installing) return;
    set({
      enabled: found?.enabled !== false,
      available: found?.available ?? null,
      checkedAt: Date.now(),
    });
  } catch (e) {
    set({ error: String(e) });
  } finally {
    set({ checking: false });
  }
}

/// Which shell command the offer uses. Only a build that can install itself
/// installs (the shell says so with `can_install`); everything else gets the
/// release page. A reply without the flag is treated as link-only, so the
/// console never asks for an install the shell did not offer.
export function installCommand(
  available: AvailableUpdate | null
): "update_install" | "update_open_page" {
  return available?.can_install === true
    ? "update_install"
    : "update_open_page";
}

/// On a self-updating build, the shell verifies the download, installs it and
/// restarts into the new version. Elsewhere the shell opens the release page
/// it read at the last check. The console does not pass a URL either way: the
/// shell opens only what it already holds, so this code cannot send the
/// browser anywhere else.
///
/// Resolves to `{ ok, error }`, so the confirmation can say what failed. The
/// state keeps the error as well.
export async function installUpdate(): Promise<{
  ok: boolean;
  error: string | null;
}> {
  const command = installCommand(state.available);
  if (command === "update_open_page") {
    try {
      await invoke(command);
      return { ok: true, error: null };
    } catch (error) {
      set({ error: String(error) });
      return { ok: false, error: String(error) };
    }
  }
  set({ installing: true, error: null, progress: null });
  try {
    await invoke(command);
    return { ok: true, error: null };
  } catch (error) {
    set({ installing: false, progress: null, error: String(error) });
    return { ok: false, error: String(error) };
  }
}

/// What the header shows for an update. It shows only when the shell found a
/// newer release and updates are switched on here. It stays hidden while the
/// install runs, because the app is about to restart.
export function updateBadge({
  available = null,
  enabled = false,
  installing = false,
}: {
  available?: AvailableUpdate | null;
  enabled?: boolean;
  installing?: boolean;
} = {}): { show: boolean; label: string } {
  return {
    show: available != null && Boolean(enabled) && !installing,
    label: "Update available",
  };
}

/// The words of the confirmation. A built-in install restarts the app, so the
/// local API proxy is briefly unavailable. Nothing restarts when the release
/// page opens.
export function confirmCopy({
  available = null,
  canInstall = false,
}: {
  available?: AvailableUpdate | null;
  canInstall?: boolean;
} = {}) {
  const version = available?.version ?? "";
  if (canInstall === true) {
    return {
      title: `SIWC Hub ${version} is ready`,
      body: [
        "The app restarts to install it. Your local API proxy is briefly unavailable while SIWC Hub restarts.",
      ],
      primary: "Install and restart",
      secondary: "Not now",
    };
  }
  return {
    title: `SIWC Hub ${version} is on the release page`,
    body: [
      "This build cannot install updates itself. Open the release page to download the new version.",
    ],
    primary: "Open release page",
    secondary: "Not now",
  };
}

interface ProgressPayload {
  downloaded: number;
  total: number | null;
  percent: number | null;
}

/// The schedule: one look shortly after every launch, then one each time two
/// hours have passed since the last attempt. Returns a stop function, which
/// also drops the download-progress listener.
export function startUpdateChecks({
  timers = globalThis,
  storage = typeof localStorage === "undefined" ? null : localStorage,
  now = Date.now,
  check = checkForUpdates,
}: {
  timers?: typeof globalThis;
  storage?: Storage | null;
  now?: () => number;
  check?: () => Promise<void>;
} = {}): () => void {
  let unlisten: (() => void) | null = null;
  let stopped = false;
  listen<ProgressPayload>("update-progress", (event) => {
    const percent = event.payload?.percent;
    if (typeof percent === "number") set({ progress: percent });
  })
    .then((fn) => {
      if (stopped) fn();
      else unlisten = fn;
    })
    .catch(() => {
      /* not running in the Tauri shell (browser dev): progress stays null */
    });

  // `launch` is the look that follows the start of the app: it runs whatever
  // the last attempt was, and only the automatic-check switch can stop it.
  const look = (launch: boolean) => {
    const auto = storage ? readAuto(storage) : true;
    let last = 0;
    try {
      last = Number(storage?.getItem(LAST_KEY) ?? 0);
    } catch {
      last = 0;
    }
    if (launch ? !auto : !isDue({ auto, last, now: now() })) return;
    // The attempt is what is recorded, not the success: a release page that
    // is not answering is asked again in two hours, not at every ask.
    try {
      storage?.setItem(LAST_KEY, String(now()));
    } catch {
      /* the next start looks again */
    }
    check().catch(() => {});
  };
  const first = timers.setTimeout(() => look(true), FIRST_LOOK_AFTER);
  const every = timers.setInterval(() => look(false), ASK_EVERY);
  return () => {
    stopped = true;
    unlisten?.();
    timers.clearTimeout(first);
    timers.clearInterval(every);
  };
}
