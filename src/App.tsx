import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { getVersion } from "@tauri-apps/api/app";
import {
  ChartNoAxesColumn,
  CodeXml,
  ExternalLink,
  LoaderCircle,
  Plus,
  Settings2,
  Trash2,
  Unplug,
  UsersRound,
  X,
} from "lucide-react";
import { accountName, type DashboardSnapshot, type PublicAccount, type RunCommand } from "./types";
import { Accounts } from "./components/Accounts";
import { ConnectModal } from "./components/ConnectModal";
import { Dialog } from "./components/Dialog";
import { LocalApi, Settings, Usage } from "./components/Panes";
import { UpdateBadgeButton, UpdateDialog } from "./components/UpdateUI";
import { startUpdateChecks } from "./updates";

const sections = {
  Accounts: UsersRound,
  Usage: ChartNoAxesColumn,
  "Local API": Unplug,
  Settings: Settings2,
};
type Section = keyof typeof sections;
const pages = Object.keys(sections) as Section[];
type Panel =
  | { kind: "login"; requestId: string; account?: PublicAccount }
  | { kind: "rename" | "remove"; account: PublicAccount }
  | { kind: "rotate" | "connect" | "update" | "clear" };

export function App() {
  const [page, setPage] = useState<Section>("Accounts");
  const [data, setData] = useState<DashboardSnapshot | null>(null);
  const [panel, setPanel] = useState<Panel | null>(null);
  const [busy, setBusy] = useState(false);
  const [cancelling, setCancelling] = useState(false);
  const [error, setError] = useState("");
  const [version, setVersion] = useState<string | null>(null);
  const [theme, setTheme] = useState(() => localStorage.getItem("theme") || "system");
  const sequence = useRef(0);
  const writing = useRef(false);

  const refresh = useCallback(async () => {
    if (writing.current) return;
    const id = ++sequence.current;
    try {
      const snapshot = await invoke<DashboardSnapshot>("get_dashboard");
      if (id === sequence.current) setData(snapshot);
    } catch (e) {
      if (id === sequence.current) setError(String(e));
    }
  }, []);

  useEffect(() => {
    void refresh();
    const timer = window.setInterval(refresh, 5000);
    void getVersion()
      .then(setVersion)
      .catch(() => {});
    const stop = startUpdateChecks();
    return () => {
      clearInterval(timer);
      stop();
    };
  }, [refresh]);

  useLayoutEffect(() => {
    const system = window.matchMedia("(prefers-color-scheme: dark)");
    const apply = () => {
      document.documentElement.dataset.theme =
        theme === "system" ? (system.matches ? "dark" : "light") : theme;
    };
    apply();
    localStorage.setItem("theme", theme);
    system.addEventListener("change", apply);
    return () => system.removeEventListener("change", apply);
  }, [theme]);

  useEffect(() => {
    function navigate(event: KeyboardEvent) {
      if (panel || !(event.ctrlKey || event.metaKey)) return;
      const target = event.key === "," ? "Settings" : pages[Number(event.key) - 1];
      if (target) {
        event.preventDefault();
        setPage(target);
      }
    }
    window.addEventListener("keydown", navigate);
    return () => window.removeEventListener("keydown", navigate);
  }, [panel]);

  // Ignore a poll that started before a write. Never let it put an old
  // account list or an old proxy key back on screen.
  const run: RunCommand = async (command, args) => {
    if (writing.current) return false;
    writing.current = true;
    sequence.current++;
    setBusy(true);
    setError("");
    try {
      setData(await invoke<DashboardSnapshot>(command, args));
      return true;
    } catch (e) {
      setError(String(e));
      return false;
    } finally {
      writing.current = false;
      setBusy(false);
    }
  };

  const signIn = async (account?: PublicAccount) => {
    if (writing.current) return;
    const requestId = crypto.getRandomValues(new Uint32Array(4)).join("-");
    setPanel({ kind: "login", requestId, account });
    await run("sign_in", {
      requestId,
      accountId: account?.id ?? null,
      forceConsent: account?.health === "no_plan_scope",
    });
    setPanel(null);
    setCancelling(false);
  };

  const cancel = async () => {
    if (panel?.kind !== "login" || cancelling) return;
    setCancelling(true);
    try {
      // The sign_in promise closes the dialog once Rust has dropped the listener.
      if (!(await invoke<boolean>("cancel_sign_in", { requestId: panel.requestId })))
        setCancelling(false);
    } catch (e) {
      setError(String(e));
      setCancelling(false);
    }
  };

  const close = () => setPanel(null);
  const updates = () => setPanel({ kind: "update" });
  const openUsage = () => invoke("open_usage_settings").catch((e) => setError(String(e)));
  const add = (
    <button className="primary" disabled={busy} onClick={() => signIn()}>
      <Plus size={16} />
      Add account
    </button>
  );
  const alert = error && (
    <div className="error" role="alert">
      <span>{error}</span>
      <button className="icon" onClick={() => setError("")} aria-label="Dismiss">
        <X size={15} />
      </button>
    </div>
  );
  const endpoint = data?.proxy_base_url.replace(/^https?:\/\//, "").replace(/\/v1$/, "");
  const hasMetrics =
    !!data &&
    (data.total_usage_5h.requests > 0 ||
      data.total_usage_7d.requests > 0 ||
      data.accounts.some((a) => a.usage.all_time.requests > 0));

  const feedback = <div className="feedback">{error && <div role="alert">{error}</div>}</div>;
  return (
    <div className="shell">
      <aside>
        <div className="brand">
          <svg viewBox="0 0 32 32" width="25" height="25" aria-hidden="true">
            {[0, 8, 16].map((y) => (
              <path key={y} transform={`translate(0 ${y})`} d="M1 6 16 1 31 6 16 11Z" />
            ))}
          </svg>
          SIWC Hub
        </div>
        <nav aria-label="Main">
          {pages.map((name, i) => {
            const Icon = sections[name];
            return (
              <button
                key={name}
                aria-current={page === name ? "page" : undefined}
                title={`${name}  ·  Ctrl / ⌘ ${i + 1}`}
                onClick={() => setPage(name)}
              >
                <Icon size={17} />
                {name}
              </button>
            );
          })}
        </nav>
        <UpdateBadgeButton onOpen={updates} />
        <button className="status" onClick={() => setPage("Local API")} title="View local API">
          <i className={data?.proxy_running ? "dot live" : "dot"} />
          <span>
            {!data ? "Starting…" : data.proxy_running ? "API running" : "API stopped"}
            <small>{endpoint || "—"}</small>
          </span>
        </button>
      </aside>
      <main>
        <header>
          <h1>{page}</h1>
          {busy && !panel && <LoaderCircle size={15} className="spin" aria-label="Working" />}
          <div className="tools">
            {page === "Accounts" && !!data?.accounts.length && add}
            {page === "Usage" && (
              <>
                <button
                  disabled={busy || !hasMetrics}
                  onClick={() => setPanel({ kind: "clear" })}
                  title={hasMetrics ? "Delete all local usage metrics" : "No local metrics to clear"}
                >
                  <Trash2 size={14} />
                  Clear metrics
                </button>
                <button onClick={openUsage}>
                  ChatGPT limits
                  <ExternalLink size={14} />
                </button>
              </>
            )}
            {page === "Local API" && (
              <button disabled={!data} onClick={() => setPanel({ kind: "connect" })}>
                <CodeXml size={16} />
                Connect
              </button>
            )}
          </div>
        </header>
        <div className="pane" key={page}>
          {!data ? (
            <div className="center">
              {error ? <button onClick={refresh}>Retry</button> : <LoaderCircle className="spin" />}
            </div>
          ) : page === "Accounts" ? (
            <Accounts
              data={data}
              busy={busy}
              add={add}
              run={run}
              signIn={signIn}
              rename={(account) => setPanel({ kind: "rename", account })}
              remove={(account) => setPanel({ kind: "remove", account })}
              openUsage={openUsage}
            />
          ) : page === "Usage" ? (
            <Usage data={data} />
          ) : page === "Local API" ? (
            <LocalApi
              data={data}
              run={run}
              busy={busy}
              rotate={() => setPanel({ kind: "rotate" })}
            />
          ) : (
            <Settings
              data={data}
              theme={theme}
              setTheme={setTheme}
              version={version}
              updates={updates}
              run={run}
              busy={busy}
            />
          )}
        </div>
        {!panel && alert}
      </main>

      {panel?.kind === "login" && (
        <Dialog
          title={panel.account ? "Reconnect account" : "Add account"}
          onClose={cancel}
          locked={cancelling}
        >
          <div className="login">
            <LoaderCircle className="spin" size={25} />
            <h3>Waiting for your browser</h3>
            <p>
              {panel.account
                ? `Sign in again as ${panel.account.email}.`
                : `Sign in with ChatGPT to authorize ${data?.oauth_name}.`}
            </p>
          </div>
          {feedback}
          <button className="cancel-login" onClick={cancel} disabled={cancelling}>
            {cancelling ? "Cancelling…" : "Cancel sign-in"}
          </button>
        </Dialog>
      )}
      {panel?.kind === "rename" && (
        <Dialog title="Rename account" onClose={close} locked={busy}>
          <form
            onSubmit={async (event) => {
              event.preventDefault();
              const name = new FormData(event.currentTarget).get("name");
              if (await run("rename_account", { accountId: panel.account.id, name })) close();
            }}
          >
            <label>
              Account label
              <input
                name="name"
                maxLength={64}
                placeholder={accountName({ ...panel.account, label: null })}
                defaultValue={panel.account.label || ""}
              />
            </label>
            <p>Only shown on this device. Clear the label to use the original name.</p>
            {feedback}
            <div className="actions">
              <button type="button" disabled={busy} onClick={close}>
                Cancel
              </button>
              <button className="primary" disabled={busy}>
                Save
              </button>
            </div>
          </form>
        </Dialog>
      )}
      {(panel?.kind === "remove" || panel?.kind === "rotate" || panel?.kind === "clear") && (
        <Dialog
          title={
            panel.kind === "remove"
              ? "Sign out of this account?"
              : panel.kind === "clear"
                ? "Clear metrics?"
                : "Rotate API key?"
          }
          onClose={close}
          locked={busy}
        >
          <p>
            {panel.kind === "remove"
              ? `${panel.account.email} will be removed from this device and SIWC Hub will request token revocation.`
              : panel.kind === "clear"
                ? "All locally tracked requests, tokens, cache counts, errors and per-account history will be deleted. Accounts, ChatGPT plan limits and API settings will not change."
                : "The current key will stop working. Update each connected client with the new key."}
          </p>
          {feedback}
          <div className="actions">
            <button disabled={busy} onClick={close}>
              Cancel
            </button>
            <button
              className="destructive"
              disabled={busy}
              onClick={async () => {
                const ok =
                  panel.kind === "remove"
                    ? await run("sign_out_account", { accountId: panel.account.id })
                    : panel.kind === "clear"
                      ? await run("clear_usage_metrics")
                      : await run("regenerate_proxy_key");
                if (ok) close();
              }}
            >
              {busy
                ? "Working…"
                : panel.kind === "remove"
                  ? "Sign out"
                  : panel.kind === "clear"
                    ? "Clear metrics"
                    : "Rotate key"}
            </button>
          </div>
        </Dialog>
      )}
      {panel?.kind === "update" && <UpdateDialog onClose={close} />}
      {panel?.kind === "connect" && data && (
        <ConnectModal
          baseUrl={data.proxy_base_url}
          apiKey={data.proxy_api_key}
          defaultModel={data.accounts.flatMap((a) => a.models)[0]?.slug ?? "gpt-6.2-sol"}
          onClose={close}
        />
      )}
    </div>
  );
}
