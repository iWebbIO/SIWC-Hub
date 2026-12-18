import { useCallback, useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { getVersion } from "@tauri-apps/api/app";
import {
  AlertCircle,
  Check,
  Code2,
  Copy,
  ExternalLink,
  Info,
  KeyRound,
  Layers,
  Loader2,
  Plus,
  RefreshCw,
} from "lucide-react";
import type { DashboardSnapshot, RoutingStrategy } from "./types";
import { AccountRow } from "./components/AccountRow";
import { ConnectModal } from "./components/ConnectModal";
import { UpdateBadgeButton, UpdateDialog, UpdatesRow } from "./components/UpdateUI";
import { startUpdateChecks } from "./updates";

function formatCompact(n: number): string {
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(2)}M`;
  if (n >= 1_000) return `${(n / 1_000).toFixed(1)}k`;
  return String(n);
}

export function App() {
  const [data, setData] = useState<DashboardSnapshot | null>(null);
  const [signingIn, setSigningIn] = useState(false);
  const [busyId, setBusyId] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [copiedUrl, setCopiedUrl] = useState(false);
  const [copiedKey, setCopiedKey] = useState(false);
  const [showConnect, setShowConnect] = useState(false);
  const [showUpdate, setShowUpdate] = useState(false);
  const [appVersion, setAppVersion] = useState<string | null>(null);

  const loadDashboard = useCallback(async () => {
    try {
      const snap = await invoke<DashboardSnapshot>("get_dashboard");
      setData(snap);
    } catch (e) {
      setError(String(e));
    }
  }, []);

  useEffect(() => {
    loadDashboard();
    const timer = setInterval(loadDashboard, 5000);
    return () => clearInterval(timer);
  }, [loadDashboard]);

  // Updates: one look shortly after launch, then every two hours (unless the
  // user turned automatic checks off in the Updates row). Installing always
  // waits for a click in the dialog.
  useEffect(() => startUpdateChecks(), []);

  useEffect(() => {
    getVersion()
      .then(setAppVersion)
      .catch(() => setAppVersion(null));
  }, []);

  const handleAddAccount = async () => {
    setError(null);
    setSigningIn(true);
    try {
      const snap = await invoke<DashboardSnapshot>("add_account");
      setData(snap);
    } catch (e) {
      setError(String(e));
    } finally {
      setSigningIn(false);
    }
  };

  const handleReconnect = async (accountId: string, forceConsent: boolean) => {
    setError(null);
    setBusyId(accountId);
    try {
      const snap = await invoke<DashboardSnapshot>("reconnect_account", {
        accountId,
        forceConsent,
      });
      setData(snap);
    } catch (e) {
      setError(String(e));
    } finally {
      setBusyId(null);
    }
  };

  const handleSignOut = async (accountId: string) => {
    setError(null);
    setBusyId(accountId);
    try {
      const snap = await invoke<DashboardSnapshot>("sign_out_account", {
        accountId,
      });
      setData(snap);
    } catch (e) {
      setError(String(e));
    } finally {
      setBusyId(null);
    }
  };

  const handleSetActive = async (accountId: string) => {
    if (!data) return;
    setData({
      ...data,
      active_account_id: accountId,
      accounts: data.accounts.map((a) => ({
        ...a,
        is_active: a.id === accountId,
      })),
    });
    try {
      const snap = await invoke<DashboardSnapshot>("set_active_account", {
        accountId,
      });
      setData(snap);
    } catch (e) {
      setError(String(e));
      loadDashboard();
    }
  };

  const handleRefreshModels = async (accountId: string) => {
    setError(null);
    setBusyId(accountId);
    try {
      const snap = await invoke<DashboardSnapshot>("refresh_account_models", {
        accountId,
      });
      setData(snap);
    } catch (e) {
      setError(String(e));
    } finally {
      setBusyId(null);
    }
  };

  const handleRoutingChange = async (
    strategy: RoutingStrategy,
    autoFailover: boolean
  ) => {
    if (!data) return;
    setData({ ...data, routing_strategy: strategy, auto_failover: autoFailover });
    try {
      const snap = await invoke<DashboardSnapshot>("update_routing", {
        strategy,
        autoFailover,
      });
      setData(snap);
    } catch (e) {
      setError(String(e));
      loadDashboard();
    }
  };

  const handleRegenerateKey = async () => {
    try {
      const snap = await invoke<DashboardSnapshot>("regenerate_proxy_key");
      setData(snap);
    } catch (e) {
      setError(String(e));
    }
  };

  const handleOpenUsage = async () => {
    try {
      await invoke("open_usage_settings");
    } catch (e) {
      setError(String(e));
    }
  };

  const copyText = async (value: string, which: "url" | "key") => {
    await navigator.clipboard.writeText(value);
    if (which === "url") {
      setCopiedUrl(true);
      setTimeout(() => setCopiedUrl(false), 1400);
    } else {
      setCopiedKey(true);
      setTimeout(() => setCopiedKey(false), 1400);
    }
  };

  const readyCount =
    data?.accounts.filter((a) => a.health === "ready" && a.plan_usage_enabled)
      .length ?? 0;
  const totalCount = data?.accounts.length ?? 0;
  const defaultModel =
    data?.accounts.flatMap((a) => a.models)[0]?.slug ?? "gpt-6.2-sol";

  return (
    <main className="shell">
      {/* Header — One Primary Action */}
      <header className="header">
        <div className="brand">
          <div className="brand-mark" aria-hidden="true">
            <Layers size={18} strokeWidth={1.75} />
          </div>
          <div>
            <h1 className="brand-title">SIWC Hub</h1>
            <p className="brand-sub">
              Multi-account Sign in with ChatGPT pool &amp; local OpenAI API
            </p>
          </div>
        </div>

        <div className="header-actions">
          {/* Reserved slot: the badge appears here without shifting Connect
              or the primary action. */}
          <div className="update-slot">
            <UpdateBadgeButton onOpen={() => setShowUpdate(true)} />
          </div>

          <button
            className="btn-quiet"
            onClick={() => setShowConnect(true)}
            disabled={!data}
          >
            <Code2 size={15} strokeWidth={1.75} />
            Connect
          </button>

          <button
            className="btn-primary"
            onClick={handleAddAccount}
            disabled={signingIn}
          >
            {signingIn ? (
              <Loader2 size={15} strokeWidth={2} className="spin" />
            ) : (
              <Plus size={15} strokeWidth={2} />
            )}
            {signingIn ? "Waiting for browser…" : "Continue with ChatGPT"}
          </button>
        </div>
      </header>

      {/* Error Banner */}
      {error && (
        <div className="banner banner-error" role="alert">
          <div className="banner-left">
            <AlertCircle size={16} strokeWidth={1.75} />
            <span>{error}</span>
          </div>
          <button className="btn-quiet" onClick={() => setError(null)}>
            Dismiss
          </button>
        </div>
      )}

      {/* Local API Endpoint & Routing Surface */}
      {data && (
        <section className="card endpoint-bar" aria-label="Local API endpoint">
          <div className="endpoint-top">
            <div className="endpoint-pill">
              <span
                className={`dot ${data.proxy_running ? "dot-live" : "dot-off"}`}
                aria-label={data.proxy_running ? "Proxy running" : "Proxy stopped"}
              />
              <span className="endpoint-url mono">{data.proxy_base_url}</span>
              <button
                className="btn-icon"
                title="Copy base URL"
                aria-label="Copy local API base URL"
                onClick={() => copyText(data.proxy_base_url, "url")}
              >
                {copiedUrl ? (
                  <Check size={14} strokeWidth={1.75} />
                ) : (
                  <Copy size={14} strokeWidth={1.75} />
                )}
              </button>
            </div>

            <div className="endpoint-controls">
              <button
                className="btn-quiet"
                onClick={() => copyText(data.proxy_api_key, "key")}
                title="Copy local Bearer key (never sent to OpenAI)"
              >
                {copiedKey ? (
                  <Check size={14} strokeWidth={1.75} />
                ) : (
                  <KeyRound size={14} strokeWidth={1.75} />
                )}
                {copiedKey ? "Key copied" : "Copy API key"}
              </button>

              <button
                className="btn-icon"
                title="Rotate local API key"
                aria-label="Rotate local API key"
                onClick={handleRegenerateKey}
              >
                <RefreshCw size={14} strokeWidth={1.75} />
              </button>
            </div>
          </div>

          <hr className="divider" />

          <div className="routing-row">
            <div style={{ display: "flex", alignItems: "center", gap: 10 }}>
              <span style={{ fontSize: 12, color: "var(--text-muted)" }}>
                Routing
              </span>
              <div className="segmented" role="radiogroup" aria-label="Routing strategy">
                {(
                  [
                    ["round_robin", "Round-robin"],
                    ["least_used", "Least used"],
                    ["pinned", "Pinned"],
                  ] as [RoutingStrategy, string][]
                ).map(([value, label]) => (
                  <button
                    key={value}
                    role="radio"
                    aria-checked={data.routing_strategy === value}
                    className={`seg-btn ${data.routing_strategy === value ? "active" : ""}`}
                    onClick={() => handleRoutingChange(value, data.auto_failover)}
                  >
                    {label}
                  </button>
                ))}
              </div>
            </div>

            <button
              type="button"
              role="switch"
              aria-checked={data.auto_failover}
              className="toggle-label"
              onClick={() =>
                handleRoutingChange(data.routing_strategy, !data.auto_failover)
              }
            >
              <span>Auto-failover on 429</span>
              <span className={`switch ${data.auto_failover ? "on" : ""}`}>
                <span className="switch-knob" />
              </span>
            </button>
          </div>
        </section>
      )}

      {/* Overview KPI Strip */}
      {data && (
        <section className="kpi-grid" aria-label="Pool usage summary">
          <div className="card kpi">
            <span className="kpi-label">Ready accounts</span>
            <span className="kpi-value tabular">
              {readyCount} / {totalCount}
            </span>
            <span className="kpi-sub">Using ChatGPT plan</span>
          </div>

          <div className="card kpi">
            <span className="kpi-label">5-hour window</span>
            <span className="kpi-value tabular">
              {formatCompact(data.total_usage_5h.total_tokens)}
            </span>
            <span className="kpi-sub tabular">
              {data.total_usage_5h.requests} requests
            </span>
          </div>

          <div className="card kpi">
            <span className="kpi-label">7-day window</span>
            <span className="kpi-value tabular">
              {formatCompact(data.total_usage_7d.total_tokens)}
            </span>
            <span className="kpi-sub tabular">
              {data.total_usage_7d.requests} requests
            </span>
          </div>

          <div className="card kpi">
            <span className="kpi-label">Cached tokens (7d)</span>
            <span className="kpi-value tabular">
              {formatCompact(data.total_usage_7d.cached_tokens)}
            </span>
            <span className="kpi-sub tabular">
              {data.total_usage_7d.rate_limit_hits} rate-limit hits
            </span>
          </div>
        </section>
      )}

      {/* Accounts Section */}
      <div className="section-head">
        <h2 className="section-title">Connected Accounts</h2>
        <span className="section-hint">
          Host ID:{" "}
          <span className="mono">
            {data ? `${data.host_id.slice(0, 22)}…` : "—"}
          </span>
        </span>
      </div>

      {data && data.accounts.length === 0 ? (
        <section className="card empty-state">
          <h3 className="empty-title">No ChatGPT accounts connected yet</h3>
          <p className="empty-desc">
            Sign in with one or more ChatGPT Plus or Pro accounts using OpenAI&rsquo;s
            official SIWC-OSS flow. SIWC Hub stores credentials locally with
            owner-only permissions and pools them behind one local OpenAI-compatible
            endpoint.
          </p>
          <button
            className="btn-primary"
            onClick={handleAddAccount}
            disabled={signingIn}
            style={{ marginTop: 6 }}
          >
            <Plus size={15} strokeWidth={2} />
            Continue with ChatGPT
          </button>
        </section>
      ) : (
        <section className="account-list" aria-label="Connected accounts">
          {data?.accounts.map((account) => (
            <AccountRow
              key={account.id}
              account={account}
              busy={busyId === account.id || signingIn}
              onSetActive={handleSetActive}
              onRefreshModels={handleRefreshModels}
              onReconnect={handleReconnect}
              onOpenUsage={handleOpenUsage}
              onSignOut={handleSignOut}
            />
          ))}
        </section>
      )}

      {/* Updates: running version, last look, manual check, auto-check switch */}
      <UpdatesRow version={appVersion} onOpen={() => setShowUpdate(true)} />

      {/* Transparent OpenAI SIWC-OSS Quota Note */}
      <div className="banner banner-info">
        <div className="banner-left">
          <Info size={15} strokeWidth={1.75} style={{ flexShrink: 0 }} />
          <span>
            Token counts above are tracked locally from every completed{" "}
            <code className="mono">/v1/responses</code> and{" "}
            <code className="mono">/v1/chat/completions</code> call. OpenAI does not
            currently expose a remaining-percentage API for SIWC-OSS tokens; use{" "}
            <strong>Manage usage</strong> to check official plan caps and reset timers.
          </span>
        </div>
        <button
          className="btn-quiet"
          onClick={handleOpenUsage}
          style={{ flexShrink: 0 }}
        >
          <ExternalLink size={14} strokeWidth={1.75} />
          Manage usage
        </button>
      </div>

      {showUpdate && <UpdateDialog onClose={() => setShowUpdate(false)} />}

      {showConnect && data && (
        <ConnectModal
          baseUrl={data.proxy_base_url}
          apiKey={data.proxy_api_key}
          defaultModel={defaultModel}
          onClose={() => setShowConnect(false)}
        />
      )}
    </main>
  );
}
