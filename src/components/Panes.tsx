import { useState } from "react";
import { Check, Copy, Eye, EyeOff, FolderOpen, RefreshCw } from "lucide-react";
import {
  accountName,
  cacheStats,
  compact,
  type DashboardSnapshot,
  type RoutingStrategy,
  type RunCommand,
} from "../types";
import { UpdatesRow } from "./UpdateUI";

type Editable = { data: DashboardSnapshot; run: RunCommand; busy: boolean };

function CopyButton({ value, name }: { value: string; name: string }) {
  const [status, setStatus] = useState("");
  async function copy() {
    try {
      await navigator.clipboard.writeText(value);
      setStatus("Copied");
    } catch {
      setStatus("Copy failed");
    }
    window.setTimeout(() => setStatus(""), 1800);
  }
  return (
    <button className="icon" title={`Copy ${name}`} aria-label={`Copy ${name}`} onClick={copy}>
      {status === "Copied" ? <Check size={15} /> : <Copy size={15} />}
      {status && (
        <span className="tip" role="status">
          {status}
        </span>
      )}
    </button>
  );
}

const strategies = {
  round_robin: ["Round-robin", "Cycle through ready accounts."],
  least_used: ["Least used", "Prefer the lowest token count in the last 5 hours."],
  pinned: ["Pinned", "Prefer the pinned account when it’s ready."],
};

export function LocalApi({ data, run, busy, rotate }: Editable & { rotate: () => void }) {
  const [show, setShow] = useState(false);
  const strategy = data.routing_strategy;
  const failover = data.auto_failover;
  return (
    <>
      <h2 className="section">Connection</h2>
      <div className="group">
        <div className="line">
          <div className="grow">
            <strong>Base URL</strong>
            <code>{data.proxy_base_url}</code>
          </div>
          <CopyButton value={data.proxy_base_url} name="base URL" />
        </div>
        <div className="line">
          <div className="grow">
            <strong>API key</strong>
            <code>{show ? data.proxy_api_key : "••••••••••••••••••••"}</code>
          </div>
          <button
            className="icon"
            aria-label={show ? "Hide key" : "Show key"}
            onClick={() => setShow(!show)}
          >
            {show ? <EyeOff size={15} /> : <Eye size={15} />}
          </button>
          <CopyButton value={data.proxy_api_key} name="API key" />
        </div>
        <div className="line">
          <div className="grow">
            <strong>Rotate API key</strong>
            <p>Replaces the key used by local clients.</p>
          </div>
          <button disabled={busy} onClick={rotate}>
            <RefreshCw size={13} />
            Rotate key
          </button>
        </div>
      </div>
      <h2 className="section">Routing</h2>
      <div className="group">
        <div className="line">
          <div className="grow">
            <strong>Strategy</strong>
            <p>{strategies[strategy][1]}</p>
          </div>
          <select
            aria-label="Routing strategy"
            disabled={busy}
            value={strategy}
            onChange={(e) =>
              run("update_routing", {
                strategy: e.target.value as RoutingStrategy,
                autoFailover: failover,
              })
            }
          >
            {Object.entries(strategies).map(([key, [name]]) => (
              <option key={key} value={key}>
                {name}
              </option>
            ))}
          </select>
        </div>
        <div className="line">
          <div className="grow">
            <strong>Automatic failover</strong>
            <p>Try another account when a request hits a rate limit.</p>
          </div>
          <button
            role="switch"
            aria-label="Automatic failover"
            aria-checked={failover}
            disabled={busy}
            onClick={() => run("update_routing", { strategy, autoFailover: !failover })}
          >
            <span className="switch" />
          </button>
        </div>
        <div className="line">
          <div className="grow">
            <strong>Cache affinity</strong>
            <p>In round-robin, keep the same cache key or Claude Code session on one ready account.</p>
          </div>
          <button
            role="switch"
            aria-label="Cache affinity"
            aria-checked={data.cache_affinity}
            disabled={busy || strategy !== "round_robin"}
            onClick={() => run("update_routing", {
              strategy, autoFailover: failover, cacheAffinity: !data.cache_affinity,
            })}
          >
            <span className="switch" />
          </button>
        </div>
      </div>
    </>
  );
}

export function Settings({
  data,
  run,
  busy,
  theme,
  setTheme,
  version,
  updates,
  openLogs,
}: Editable & {
  theme: string;
  setTheme: (theme: string) => void;
  version: string | null;
  updates: () => void;
  openLogs: () => void;
}) {
  const [portDraft, setPortDraft] = useState<string | null>(null);
  const port = portDraft ?? String(data.proxy_port);
  const portValid = /^\d+$/.test(port) && Number(port) >= 1024 && Number(port) <= 65535;
  const [draft, setDraft] = useState<string | null>(null);
  const name = draft ?? data.oauth_name;
  return (
    <>
      <h2 className="section">General</h2>
      <div className="group">
        <div className="line">
          <strong className="grow">Appearance</strong>
          <div className="segmented" role="group" aria-label="Appearance">
            {["System", "Light", "Dark"].map((label) => (
              <button
                key={label}
                aria-pressed={theme === label.toLowerCase()}
                onClick={() => setTheme(label.toLowerCase())}
              >
                {label}
              </button>
            ))}
          </div>
        </div>
        <div className="line">
          <div className="grow">
            <strong>Keep running when the window is closed</strong>
            <p>The local API stays available from the tray.</p>
          </div>
          <button
            role="switch"
            aria-label="Keep running when the window is closed"
            aria-checked={data.run_in_background}
            disabled={busy}
            onClick={() => run("set_run_in_background", { enabled: !data.run_in_background })}
          >
            <span className="switch" />
          </button>
        </div>
        <form
          className="field"
          noValidate
          onSubmit={async (e) => {
            e.preventDefault();
            if (portValid && (await run("set_proxy_port", { port: Number(port) })))
              setPortDraft(null);
          }}
        >
          <label htmlFor="port">Proxy port</label>
          <p>1024 to 65535. After a change, update the base URL in each client.</p>
          <div className="editor">
            <input
              id="port"
              inputMode="numeric"
              value={port}
              maxLength={5}
              aria-invalid={!portValid}
              disabled={busy}
              onChange={(e) => setPortDraft(e.target.value)}
            />
            <button disabled={!portValid || Number(port) === data.proxy_port || busy}>Save</button>
          </div>
        </form>
        <form
          className="field"
          onSubmit={async (e) => {
            e.preventDefault();
            if (await run("set_oauth_name", { name: name.trim() })) setDraft(null);
          }}
        >
          <label htmlFor="oauth">OAuth name</label>
          <p>
            Sent to ChatGPT for new registrations. Existing connections keep their registered name.
          </p>
          <div className="editor">
            <input
              id="oauth"
              value={name}
              maxLength={64}
              required
              disabled={busy}
              onChange={(e) => setDraft(e.target.value)}
            />
            <button disabled={!name.trim() || name.trim() === data.oauth_name || busy}>Save</button>
          </div>
        </form>
        <div className="line">
          <div className="grow">
            <strong>Host ID</strong>
            <code>{data.host_id}</code>
          </div>
          <CopyButton name="host ID" value={data.host_id} />
        </div>
        <div className="line">
          <div className="grow">
            <strong>Logs</strong>
            <p>The last seven days, on this device.</p>
          </div>
          <button onClick={openLogs}>
            <FolderOpen size={13} />
            Open logs
          </button>
        </div>
      </div>
      <h2 className="section">Software</h2>
      <UpdatesRow version={version} onOpen={updates} />
    </>
  );
}

export function Usage({ data }: { data: DashboardSnapshot }) {
  const [week, setWeek] = useState(false);
  const total = week ? data.total_usage_7d : data.total_usage_5h;
  const cache = cacheStats(total);
  return (
    <>
      <div className="usage-top">
        <div>
          <p>Total tokens</p>
          <h2>{total.total_tokens.toLocaleString()}</h2>
        </div>
        <div className="segmented">
          <button aria-pressed={!week} onClick={() => setWeek(false)}>
            5 hours
          </button>
          <button aria-pressed={week} onClick={() => setWeek(true)}>
            7 days
          </button>
        </div>
      </div>
      <dl className="metrics">
        {Object.entries({
          Requests: total.requests,
          Input: total.input_tokens,
          Output: total.output_tokens,
          Reasoning: total.reasoning_tokens,
          Errors: total.errors,
          "Rate limits": total.rate_limit_hits,
          "No usage data": total.missing_usage,
        }).map(([key, n]) => (
          <div key={key}>
            <dt>{key}</dt>
            <dd title={n.toLocaleString()}>{compact(n)}</dd>
          </div>
        ))}
        <div>
          <dt>Cache reads</dt>
          <dd title={total.cache_read_input_tokens ? total.cached_tokens.toLocaleString() : "Unreported"}>
            {cache.read}
          </dd>
        </div>
        <div>
          <dt>Cache writes</dt>
          <dd title={total.cache_write_input_tokens ? total.cache_write_tokens.toLocaleString() : "Unreported"}>
            {cache.written}
          </dd>
        </div>
        <div>
          <dt>Reuse{cache.partial && " (partial)"}</dt>
          <dd title={cache.coverage}>{cache.rate}</dd>
        </div>
      </dl>
      <p className="cache-note" title={cache.coverage}>
        Reads and writes are included in input. Reuse is based on {compact(total.cache_read_input_tokens)}
        {" "}of {compact(total.input_tokens)} input tokens with known reads. A dash means unreported.
      </p>
      <h2 className="section">By account</h2>
      <div className="group">
        {!data.accounts.length && <p className="line">No connected accounts</p>}
        {data.accounts.map((a) => {
          const u = week ? a.usage.window_7d : a.usage.window_5h;
          return (
            <div key={a.id} className="line">
              <div className="grow">
                <div className="usage-row">
                  <strong className="truncate" title={a.email}>
                    {accountName(a)}
                  </strong>
                  <span>{u.requests.toLocaleString()} requests</span>
                  <strong>{u.total_tokens.toLocaleString()} tokens</strong>
                </div>
                <div className="track">
                  <div
                    style={{ width: `${(100 * u.total_tokens) / (total.total_tokens || 1)}%` }}
                  />
                </div>
              </div>
            </div>
          );
        })}
      </div>
      <p className="footnote">
        Bars show each account’s share of local traffic. Check ChatGPT limits for remaining plan
        usage.
      </p>
    </>
  );
}
