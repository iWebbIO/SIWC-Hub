import { useState, type ReactNode } from "react";
import { ChevronDown, ExternalLink, LogOut, Pencil, Pin, RefreshCw, RotateCcw } from "lucide-react";
import {
  accountName,
  cacheStats,
  compact,
  type DashboardSnapshot,
  type PublicAccount,
  type RunCommand,
} from "../types";
import { availabilityOf, clockTime, timeLeft } from "../time";

const health = {
  ready: "Ready",
  rate_limited: "Rate limited",
  no_plan_scope: "Sign-in only",
  not_eligible: "Not eligible",
  revoked: "Disconnected",
  refresh_error: "Refresh error",
};

function EmptyArt() {
  return (
    <svg
      className="empty-art"
      width="164"
      height="104"
      viewBox="0 0 164 104"
      fill="none"
      aria-hidden="true"
    >
      <g stroke="currentColor" strokeWidth="1.4" strokeLinecap="round">
        <path opacity=".35" d="M14 42h8m-4-4v8m122 22h6m-3-3v6M43 85h5m-2.5-2.5v5" />
        <rect
          x="39"
          y="19"
          width="76"
          height="53"
          rx="9"
          transform="rotate(-13 77 45)"
          fill="var(--rail)"
          opacity=".5"
        />
        <g transform="rotate(6 90 54)">
          <rect x="51" y="27" width="78" height="55" rx="9" fill="var(--surface)" />
          <circle cx="73" cy="50" r="6" stroke="var(--accent)" />
          <path d="M62 65q1-8 11-8t11 8" stroke="var(--accent)" />
          <path d="M94 47h21m-21 8h16m-16 8h10" opacity=".65" strokeWidth="2.5" />
        </g>
        <circle cx="121" cy="77" r="12" fill="var(--accent)" stroke="var(--bg)" strokeWidth="3" />
        <path d="M117 77h8m-4-4v8" stroke="var(--ink)" strokeWidth="1.8" />
        <path
          d="m133 12 1.5 5.5L140 19l-5.5 1.5L133 26l-1.5-5.5L126 19l5.5-1.5Z"
          stroke="var(--accent)"
        />
      </g>
    </svg>
  );
}

export function Accounts({
  data,
  busy,
  add,
  run,
  signIn,
  rename,
  remove,
  openUsage,
}: {
  data: DashboardSnapshot;
  busy: boolean;
  add: ReactNode;
  run: RunCommand;
  signIn: (a: PublicAccount) => void;
  rename: (a: PublicAccount) => void;
  remove: (a: PublicAccount) => void;
  openUsage: () => void;
}) {
  const [expanded, setExpanded] = useState<string | null>(null);
  if (!data.accounts.length)
    return (
      <div className="center">
        <EmptyArt />
        <h2>Connect your first account</h2>
        <p>Sign in with ChatGPT to start using the local API.</p>
        {add}
      </div>
    );
  const ready = data.accounts.filter((a) => availabilityOf(a) === "ready").length;
  return (
    <>
      <div className="account-summary">
        {ready} of {data.accounts.length} ready
      </div>
      <div className="group">
        <div className="account-grid headings">
          <span>Account</span>
          <span>Status</span>
          <span>5h tokens</span>
          <span>7d tokens</span>
        </div>
        {data.accounts.map((a) => {
          const open = a.id === expanded;
          const name = accountName(a);
          const usage = a.usage.all_time;
          const cache = cacheStats(usage);
          const state = availabilityOf(a);
          const until = state === "waiting" ? a.cooldown_until : null;
          const signedOut = state === "sign_in_required";
          const limited = state === "waiting" && a.health === "rate_limited";
          const status =
            state === "ready"
              ? "Ready"
              : signedOut
                ? "Sign in needed"
                : state === "waiting"
                  ? until
                    ? `Back in ${timeLeft(until)}`
                    : health[a.health]
                  : a.health === "not_eligible"
                    ? "Not eligible"
                    : "Sign-in only";
          const note =
            state === "unavailable"
              ? "Reconnect to allow ChatGPT plan usage."
              : signedOut
                ? `Sign in again to use this account.${a.last_error ? ` ${a.last_error}` : ""}`
                : limited && until
                  ? `Rate limited. Nothing is sent to this account until ${clockTime(until)}.`
                  : state === "waiting"
                    ? `${a.last_error ?? health[a.health]}${until ? ` Used again at ${clockTime(until)}.` : ""}`
                    : a.availability === "waiting"
                      ? null
                      : a.last_error;
          return (
            <section key={a.id} className="account">
              <button
                className="account-grid"
                aria-expanded={open}
                onClick={() => setExpanded(open ? null : a.id)}
              >
                <span className="identity">
                  <span className="avatar">{name.slice(0, 2).toUpperCase()}</span>
                  <span className="truncate" title={`${name} · ${a.email}`}>
                    <strong>{name}</strong>
                    <small>{a.email}</small>
                  </span>
                  {a.is_active && (
                    <Pin size={13} aria-label="Preferred account for pinned routing" />
                  )}
                </span>
                <span className="health" title={state === "waiting" ? health[a.health] : undefined}>
                  <i className={`dot ${state === "ready" ? "live" : "warn"}`} />
                  {status}
                </span>
                {/* Reconnect takes these two columns when the account is signed out. */}
                <span title={`${a.usage.window_5h.requests} requests`}>
                  {!signedOut && compact(a.usage.window_5h.total_tokens)}
                </span>
                <span title={`${a.usage.window_7d.requests} requests`}>
                  {!signedOut && compact(a.usage.window_7d.total_tokens)}
                </span>
                <ChevronDown className="chevron" size={15} />
              </button>
              {signedOut && (
                <button className="reconnect" disabled={busy} onClick={() => signIn(a)}>
                  Reconnect
                </button>
              )}
              <div className="disclosure" aria-hidden={!open}>
                <div>
                  <div className="details">
                    {note && <p className="warning">{note}</p>}
                    <p>
                      All time · {compact(usage.input_tokens)} in · {compact(usage.output_tokens)}{" "}
                      out
                    </p>
                    <p title={cache.coverage}>
                      Cache · {cache.read} read · {cache.written} written · {cache.rate} reuse
                      {cache.partial && " (partial)"}
                    </p>
                    <p>
                      {a.models.length} {a.models.length === 1 ? "model" : "models"} ·{" "}
                      <code>{a.client_id}</code>
                    </p>
                    <div className="row-actions">
                      <button tabIndex={open ? 0 : -1} disabled={busy} onClick={() => rename(a)}>
                        <Pencil />
                        Rename
                      </button>
                      {!a.is_active && a.plan_usage_enabled && (
                        <button
                          tabIndex={open ? 0 : -1}
                          disabled={busy}
                          title="Preferred account for pinned routing"
                          onClick={() => run("set_active_account", { accountId: a.id })}
                        >
                          <Pin />
                          Pin
                        </button>
                      )}
                      <button
                        tabIndex={open ? 0 : -1}
                        disabled={busy || limited}
                        title={limited ? "Nothing is sent while rate limited" : undefined}
                        onClick={() => run("refresh_account_models", { accountId: a.id })}
                      >
                        <RefreshCw />
                        Refresh models
                      </button>
                      <button tabIndex={open ? 0 : -1} disabled={busy} onClick={() => signIn(a)}>
                        <RotateCcw />
                        Reconnect
                      </button>
                      <button tabIndex={open ? 0 : -1} onClick={openUsage}>
                        <ExternalLink />
                        Limits
                      </button>
                      <button
                        tabIndex={open ? 0 : -1}
                        disabled={busy}
                        className="danger"
                        onClick={() => remove(a)}
                      >
                        <LogOut />
                        Sign out
                      </button>
                    </div>
                  </div>
                </div>
              </div>
            </section>
          );
        })}
      </div>
    </>
  );
}
