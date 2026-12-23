export type RoutingStrategy = "pinned" | "round_robin" | "least_used";

export type AccountHealth =
  | "ready"
  | "no_plan_scope"
  | "rate_limited"
  | "not_eligible"
  | "revoked"
  | "refresh_error";

export interface ModelInfo {
  slug: string;
  display_name: string;
}

export interface WindowUsage {
  requests: number;
  input_tokens: number;
  output_tokens: number;
  cached_tokens: number;
  cache_read_input_tokens: number;
  cache_write_tokens: number;
  cache_write_input_tokens: number;
  missing_usage: number;
  reasoning_tokens: number;
  total_tokens: number;
  rate_limit_hits: number;
  errors: number;
}

export interface AccountUsageSummary {
  window_5h: WindowUsage;
  window_7d: WindowUsage;
  all_time: WindowUsage;
  by_model: Record<string, number>;
  last_request_at: string | null;
}

export interface PublicAccount {
  label: string | null;
  id: string;
  client_id: string;
  email: string;
  name: string | null;
  picture: string | null;
  expires_at: string;
  scopes: string[];
  plan_usage_enabled: boolean;
  health: AccountHealth;
  last_error: string | null;
  cooldown_until: string | null;
  models: ModelInfo[];
  is_active: boolean;
  usage: AccountUsageSummary;
  updated_at: string;
  availability: Availability;
}

export type Availability = "ready" | "waiting" | "sign_in_required" | "unavailable";

export interface PoolStatus {
  status: "ready" | "limited" | "unavailable" | "empty";
  retry_at: string | null;
}

export interface DashboardSnapshot {
  cache_affinity: boolean;
  oauth_name: string;
  proxy_base_url: string;
  proxy_api_key: string;
  proxy_running: boolean;
  host_id: string;
  routing_strategy: RoutingStrategy;
  auto_failover: boolean;
  active_account_id: string | null;
  accounts: PublicAccount[];
  total_usage_5h: WindowUsage;
  total_usage_7d: WindowUsage;
  usage_settings_url: string;
  proxy_port: number;
  proxy_error: string | null;
  storage_error: string | null;
  notice: string | null;
  active_requests: number;
  run_in_background: boolean;
  pool: PoolStatus;
}

export type RunCommand = (command: string, args?: Record<string, unknown>) => Promise<boolean>;
export const accountName = (account: PublicAccount) =>
  account.label || account.name || account.email.split("@")[0];
export const compact = (n: number) =>
  n.toLocaleString(undefined, { notation: "compact", maximumFractionDigits: 1 });

export function cacheStats(u: WindowUsage) {
  const reads = u.cache_read_input_tokens;
  const writes = u.cache_write_input_tokens;
  const partial = reads < u.input_tokens || u.missing_usage > 0;
  const rate = reads
    ? (u.cached_tokens / reads).toLocaleString(undefined, { style: "percent", maximumFractionDigits: 2 })
    : "—";
  return {
    read: reads ? compact(u.cached_tokens) : "—",
    written: writes ? compact(u.cache_write_tokens) : "—",
    rate,
    partial,
    coverage: `Cache reads reported for ${reads.toLocaleString()} of ${u.input_tokens.toLocaleString()} input tokens. Writes reported for ${writes.toLocaleString()}.`,
  };
}
