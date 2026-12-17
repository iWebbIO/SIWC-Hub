import {
  CheckCircle2,
  ExternalLink,
  LogOut,
  RefreshCw,
  RotateCcw,
} from "lucide-react";
import type { AccountHealth, PublicAccount } from "../types";

interface AccountRowProps {
  account: PublicAccount;
  busy: boolean;
  onSetActive: (id: string) => void;
  onRefreshModels: (id: string) => void;
  onReconnect: (id: string, forceConsent: boolean) => void;
  onOpenUsage: () => void;
  onSignOut: (id: string) => void;
}

function formatCompact(n: number): string {
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(2)}M`;
  if (n >= 1_000) return `${(n / 1_000).toFixed(1)}k`;
  return String(n);
}

function healthBadge(health: AccountHealth) {
  switch (health) {
    case "ready":
      return { label: "Plan active", cls: "badge-ready" };
    case "rate_limited":
      return { label: "Rate limited", cls: "badge-warn" };
    case "no_plan_scope":
      return { label: "Sign-in only", cls: "badge-warn" };
    case "not_eligible":
      return { label: "Not eligible", cls: "badge-error" };
    case "revoked":
      return { label: "Disconnected", cls: "badge-error" };
    case "refresh_error":
      return { label: "Refresh error", cls: "badge-warn" };
  }
}

export function AccountRow({
  account,
  busy,
  onSetActive,
  onRefreshModels,
  onReconnect,
  onOpenUsage,
  onSignOut,
}: AccountRowProps) {
  const badge = healthBadge(account.health);
  const initials = (account.name || account.email).slice(0, 2).toUpperCase();
  const shortClient =
    account.client_id.length > 16
      ? `${account.client_id.slice(0, 14)}…`
      : account.client_id;

  return (
    <div className={`card account-row ${account.is_active ? "is-active" : ""}`}>
      {/* Column 1: Identity & Status */}
      <div className="account-id-col">
        <div className="avatar">
          {account.picture ? (
            <img src={account.picture} alt="" />
          ) : (
            <span>{initials}</span>
          )}
        </div>

        <div className="account-meta">
          <div className="account-email-line">
            <span className="account-email" title={account.email}>
              {account.email}
            </span>
            <span className={`badge ${badge.cls}`}>{badge.label}</span>
            {account.is_active && (
              <span className="badge badge-neutral">Pinned</span>
            )}
          </div>

          <div className="account-sub">
            <span className="mono" title={account.client_id}>
              {shortClient}
            </span>
            <span>·</span>
            <span className="tabular">{account.models.length} models</span>
            {account.usage.window_5h.rate_limit_hits > 0 && (
              <>
                <span>·</span>
                <span className="tabular" style={{ color: "var(--status-warn)" }}>
                  {account.usage.window_5h.rate_limit_hits}× 429 (5h)
                </span>
              </>
            )}
          </div>
        </div>
      </div>

      {/* Column 2: Local Usage Metrics (tabular figures) */}
      <div className="usage-col">
        <div className="metric-cell">
          <span className="metric-cell-label">5h tokens</span>
          <span className="metric-cell-val tabular">
            {formatCompact(account.usage.window_5h.total_tokens)}
          </span>
          <span className="metric-cell-sub tabular">
            {account.usage.window_5h.requests} reqs
          </span>
        </div>

        <div className="metric-cell">
          <span className="metric-cell-label">7d tokens</span>
          <span className="metric-cell-val tabular">
            {formatCompact(account.usage.window_7d.total_tokens)}
          </span>
          <span className="metric-cell-sub tabular">
            {account.usage.window_7d.requests} reqs
          </span>
        </div>

        <div className="metric-cell">
          <span className="metric-cell-label">In / Out</span>
          <span className="metric-cell-val tabular">
            {formatCompact(account.usage.all_time.input_tokens)} /{" "}
            {formatCompact(account.usage.all_time.output_tokens)}
          </span>
          <span className="metric-cell-sub tabular">
            {formatCompact(account.usage.all_time.cached_tokens)} cached
          </span>
        </div>
      </div>

      {/* Column 3: Quiet Actions */}
      <div className="actions-col">
        {!account.is_active && account.plan_usage_enabled && (
          <button
            className="btn-icon"
            title="Pin as active account"
            aria-label={`Pin ${account.email} as active account`}
            disabled={busy}
            onClick={() => onSetActive(account.id)}
          >
            <CheckCircle2 size={16} strokeWidth={1.75} />
          </button>
        )}

        <button
          className="btn-icon"
          title="Refresh models & check session"
          aria-label={`Refresh models for ${account.email}`}
          disabled={busy}
          onClick={() => onRefreshModels(account.id)}
        >
          <RefreshCw size={15} strokeWidth={1.75} />
        </button>

        <button
          className="btn-icon"
          title="Re-authenticate account"
          aria-label={`Re-authenticate ${account.email}`}
          disabled={busy}
          onClick={() =>
            onReconnect(account.id, account.health === "no_plan_scope")
          }
        >
          <RotateCcw size={15} strokeWidth={1.75} />
        </button>

        <button
          className="btn-icon"
          title="Manage usage & limits in ChatGPT"
          aria-label="Open ChatGPT usage settings"
          onClick={onOpenUsage}
        >
          <ExternalLink size={15} strokeWidth={1.75} />
        </button>

        <button
          className="btn-icon btn-danger-quiet"
          title="Sign out & revoke token"
          aria-label={`Sign out ${account.email}`}
          disabled={busy}
          onClick={() => onSignOut(account.id)}
        >
          <LogOut size={15} strokeWidth={1.75} />
        </button>
      </div>

      {/* Conditional Recovery Row */}
      {(account.last_error || account.health === "no_plan_scope") && (
        <div className="account-error-note">
          <span>
            {account.health === "no_plan_scope"
              ? "ChatGPT plan usage scope was not granted. Re-authorize with plan usage enabled."
              : account.last_error}
          </span>
          {account.health === "no_plan_scope" || account.health === "revoked" ? (
            <button
              className="btn-quiet"
              onClick={() =>
                onReconnect(account.id, account.health === "no_plan_scope")
              }
            >
              {account.health === "no_plan_scope"
                ? "Enable plan usage"
                : "Sign in again"}
            </button>
          ) : (
            <button className="btn-quiet" onClick={onOpenUsage}>
              Manage usage
            </button>
          )}
        </div>
      )}
    </div>
  );
}
