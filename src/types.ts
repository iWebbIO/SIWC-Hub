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
}

export interface DashboardSnapshot {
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
}
