import { useState, useSyncExternalStore } from "react";
import { openUrl } from "@tauri-apps/plugin-opener";
import {
  CircleArrowUp,
  CircleCheck,
  LoaderCircle,
  Loader2,
  RotateCw,
  X,
} from "lucide-react";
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

// The header's update slot. It is always rendered (App.tsx reserves its
// width), so an appearing badge never moves the primary action: the slot
// holds an invisible placeholder of the same size until there is an update.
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
export function UpdateDialog({ onClose }: { onClose: () => void }) {
  const s = useSyncExternalStore(subscribeUpdates, updateState);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const available = s.available;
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
    <div
      className="modal-backdrop"
      role="dialog"
      aria-modal="true"
      aria-label={copy.title}
      onClick={(e) => {
        if (e.target === e.currentTarget && !working) onClose();
      }}
    >
      <div className="modal">
        <div className="modal-head">
          <h2 className="modal-title">{copy.title}</h2>
          <button
            className="btn-icon"
            onClick={onClose}
            disabled={working}
            aria-label="Close dialog"
          >
            <X size={16} strokeWidth={1.75} />
          </button>
        </div>

        <div className="modal-body">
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

          {working && canInstall && (
            <div className="update-progress-wrap" role="status" aria-live="polite">
              <div className="update-progress-track">
                <div
                  className={`update-progress-bar${progress == null ? " update-progress-bar-indeterminate" : ""}`}
                  style={progress == null ? undefined : { width: `${progress}%` }}
                />
              </div>
              <span className="update-progress-text tabular">
                {progress == null
                  ? "Installing..."
                  : progress < 100
                    ? `Downloading... ${progress}%`
                    : "Installing..."}
              </span>
            </div>
          )}

          {error && (
            <p className="update-error" role="alert">
              {error}
            </p>
          )}

          <div className="update-actions">
            <button type="button" className="btn-quiet" onClick={onClose} disabled={working}>
              {copy.secondary}
            </button>
            <button
              type="button"
              className="btn-primary"
              onClick={confirm}
              disabled={working}
            >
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
        </div>
      </div>
    </div>
  );
}

// Settings-style row at the foot of the main page: the running version, what
// the last look found, a manual check, and the automatic-check switch.
// Installing always waits for the user's click in the dialog.
export function UpdatesRow({
  version,
  onOpen,
}: {
  version: string | null;
  onOpen: () => void;
}) {
  const s = useSyncExternalStore(subscribeUpdates, updateState);
  const [auto, setAuto] = useState(autoCheck);
  const status = aboutUpdateStatus(s);
  const detail =
    status === "installing"
      ? "Installing. The app restarts when it's done."
      : status === "checking"
        ? "Looking for a newer version..."
        : status === "unavailable"
          ? "This build can't update itself. Download new versions from the release page on GitHub."
          : status === "available"
            ? `Version ${s.available?.version} is ready to install.`
            : status === "error"
              ? `${s.error} Click Check now to retry.`
              : s.checkedAt
                ? "This is the newest version."
                : auto
                  ? "Looks on launch and every 2 hours while the app runs."
                  : "Not checked yet. Press Check now.";

  return (
    <section className="card updates-row" aria-label="App updates">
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
          <button type="button" className="btn-primary updates-install-btn" onClick={onOpen} disabled={s.installing}>
            <CircleArrowUp size={15} strokeWidth={1.75} />
            Install update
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
            <span className={`switch ${auto ? "on" : ""}`}>
              <span className="switch-knob" />
            </span>
          </button>
        )}
      </div>
    </section>
  );
}
