import { useEffect, useState, useSyncExternalStore } from "react";
import { openUrl } from "@tauri-apps/plugin-opener";
import { CircleArrowUp, CircleCheck, LoaderCircle, Loader2, RotateCw } from "lucide-react";
import { Dialog } from "./Dialog";
import {
  aboutUpdateStatus,
  autoCheck,
  checkForUpdates,
  confirmCopy,
  installUpdate,
  setAutoCheck,
  subscribeUpdates,
  updateBadge,
  updateState,
} from "../updates";

// Reserve the sidebar slot so a delayed offer never moves navigation.
export function UpdateBadgeButton({ onOpen }: { onOpen: () => void }) {
  const s = useSyncExternalStore(subscribeUpdates, updateState);
  const badge = updateBadge({
    available: s.available,
    enabled: s.enabled,
    installing: s.installing,
  });

  if (!badge.show) {
    return (
      <span className="btn-update-badge btn-update-badge-placeholder" aria-hidden="true">
        <CircleArrowUp size={15} strokeWidth={1.75} />
        {badge.label}
      </span>
    );
  }
  const version = s.available?.version ?? "";
  return (
    <button
      type="button"
      className="btn-update-badge btn-update-badge-available"
      onClick={onOpen}
      title={`SIWC Hub ${version} is available`}
      aria-label={`${badge.label}: SIWC Hub ${version}`}
      aria-haspopup="dialog"
    >
      <CircleArrowUp size={15} strokeWidth={1.75} />
      {badge.label}
    </button>
  );
}

// The confirmation: version, release notes, what an install does, and one
// primary button. Installing waits for this click; the download usually
// already finished in the background, and its progress shows here when not.
export function UpdateDialog({
  onClose,
  activeRequests,
}: {
  onClose: () => void;
  activeRequests: number;
}) {
  const s = useSyncExternalStore(subscribeUpdates, updateState);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const available = s.available;
  // A later check can withdraw the offer; don't leave an invisible dialog open.
  useEffect(() => {
    if (!available) onClose();
  }, [available, onClose]);
  if (!available) return null;

  const canInstall = available.can_install === true;
  const copy = confirmCopy({ available, canInstall });
  const working = busy || s.installing;
  const progress = s.progress;

  const confirm = async () => {
    setBusy(true);
    setError(null);
    const outcome = await installUpdate();
    if (outcome.ok) {
      // A built-in install restarts the app, so the dialog stays busy until
      // it does. A release page opens and the dialog has nothing more to say.
      if (!canInstall) onClose();
      return;
    }
    setError(outcome.error);
    setBusy(false);
  };

  return (
    <Dialog title={copy.title} onClose={onClose} locked={working}>
      {available.date && (
        <p className="update-date">
          Released{" "}
          {new Date(available.date).toLocaleDateString(undefined, {
            year: "numeric",
            month: "short",
            day: "numeric",
          })}
        </p>
      )}
      {copy.body.map((line) => (
        <p key={line} className="update-body">
          {line}
        </p>
      ))}
      {available.notes && (
        <div className="update-notes" aria-label="Release notes">
          {available.notes}
        </div>
      )}

      {canInstall && (
        <p className="update-warning" role="status">
          {!working &&
            activeRequests > 0 &&
            `Installing now cuts off ${activeRequests} ${
              activeRequests === 1 ? "request" : "requests"
            } in progress.`}
        </p>
      )}

      <div className="feedback">
        {canInstall && working && (
          <div className="update-progress-wrap" role="status" aria-live="polite">
            <progress max={100} value={progress ?? undefined} />
            <span className="update-progress-text tabular">
              {progress == null
                ? "Installing..."
                : progress < 100
                  ? `Downloading... ${progress}%`
                  : "Installing..."}
            </span>
          </div>
        )}

        {error && <div role="alert">{error}</div>}
      </div>

      <div className="actions">
        <button type="button" className="btn-quiet" onClick={onClose} disabled={working}>
          {copy.secondary}
        </button>
        <button type="button" className="primary install" onClick={confirm} disabled={working}>
          {working ? (
            <>
              <Loader2 size={15} strokeWidth={2} className="spin" />
              {canInstall ? "Installing..." : "Opening..."}
            </>
          ) : (
            copy.primary
          )}
        </button>
      </div>
    </Dialog>
  );
}

// Settings row: the running version, what
// the last look found, a manual check, and the automatic-check switch.
// Installing always waits for the user's click in the dialog.
export function UpdatesRow({ version, onOpen }: { version: string | null; onOpen: () => void }) {
  const s = useSyncExternalStore(subscribeUpdates, updateState);
  const [auto, setAuto] = useState(autoCheck);
  const status = aboutUpdateStatus(s);
  const canInstall = s.available?.can_install === true;
  const detail =
    status === "installing"
      ? "Installing. The app restarts when it's done."
      : status === "checking"
        ? "Looking for a newer version..."
        : status === "unavailable"
          ? "This build can't update itself. Download new versions from the release page on GitHub."
          : status === "available"
            ? canInstall
              ? `Version ${s.available?.version} is ready to install.`
              : `Version ${s.available?.version} is on the release page.`
            : status === "error"
              ? // The button beside an offer installs it, so don't point at Check now.
                `${s.error} ${s.available ? "Try again." : "Click Check now to retry."}`
              : s.checkedAt
                ? "This is the newest version."
                : auto
                  ? "Checks on launch and every 2 hours."
                  : "Not checked yet. Press Check now.";

  return (
    <section className="group updates-row" aria-label="App updates">
      <div className="updates-text">
        <div className="updates-name">
          Updates
          {version && <span className="mono updates-version">v{version}</span>}
        </div>
        <p className="updates-detail" role="status" aria-live="polite">
          {status === "checking" ? (
            <>
              <LoaderCircle size={13} strokeWidth={1.75} className="spin" aria-hidden="true" />{" "}
              {detail}
            </>
          ) : status === "current" ? (
            <>
              <CircleCheck size={13} strokeWidth={1.75} aria-hidden="true" /> {detail}
            </>
          ) : (
            detail
          )}
        </p>
      </div>

      <div className="updates-controls">
        {status === "unavailable" ? (
          <button
            type="button"
            className="btn-quiet"
            onClick={() =>
              openUrl("https://github.com/iWebbIO/SIWC-Hub/releases/latest").catch(() => {})
            }
          >
            Open release page
          </button>
        ) : s.available ? (
          <button type="button" className="primary" onClick={onOpen} disabled={s.installing}>
            <CircleArrowUp size={15} strokeWidth={1.75} />
            {canInstall ? "Install update" : "Get update"}
          </button>
        ) : (
          <button
            type="button"
            className="btn-quiet"
            onClick={() => checkForUpdates()}
            disabled={s.checking || s.installing}
          >
            {s.checking ? (
              <Loader2 size={15} strokeWidth={1.75} className="spin" />
            ) : (
              <RotateCw size={15} strokeWidth={1.75} />
            )}
            Check now
          </button>
        )}

        {s.enabled && (
          <button
            type="button"
            role="switch"
            aria-checked={auto}
            className="toggle-label"
            onClick={() => {
              setAutoCheck(!auto);
              setAuto(!auto);
            }}
          >
            <span>Auto-check</span>
            <span className="switch" />
          </button>
        )}
      </div>
    </section>
  );
}
