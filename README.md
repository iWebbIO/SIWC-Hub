# SIWC Hub

A local-first **Tauri v2** desktop application for **Sign in with ChatGPT OSS (SIWC-OSS)**. Connect ChatGPT accounts, monitor local token usage and account health, and use Claude Code or OpenAI clients through one local proxy with multi-account routing and failover.

> **Personal / local use only.** OpenAI's SIWC-OSS ChatGPT plan usage flow is intended for open-source and locally run tools on your own machine.

## Desktop controls

- **Accounts** opens first. Choose **Add account**, then sign in in your browser. **Cancel sign-in** or **Esc** stops an add or reconnect attempt. Close the browser tab yourself if it stays open.
- Expand an account to rename it locally, pin it, refresh models, reconnect, check plan limits or sign out. Clear the label to restore the profile name.
- **Usage** shows local totals and each account's share for the last five hours or seven days. **Clear metrics** deletes all local usage history so counting starts fresh; accounts and API settings are unchanged.
- **Local API** has the URL, key, client examples, routing strategy and failover switch. Rotating the key requires updating your clients.
- **Settings** has appearance, OAuth name and updates. The OAuth name is sent as `agent_name_hint` during new registrations. Reconnecting uses the previously issued client ID. Changing the hint does not rename an existing registration at OpenAI.

Use Ctrl (⌘ on macOS) with 1–4 to switch panes, or with comma to open Settings.

## Features

- **Full SIWC-OSS OAuth 2.0 + OIDC + PKCE (S256)** in Rust:
  - Persists one `ext_agent_host_id` (`urn:uuid:...`) per installation.
  - Uses `client_id=dynamic_agent_client` on first registration, saves the issued `oaiapp_...` client ID before code exchange, and reuses it on reauthorization (`id_token_hint` + `login_hint`).
  - Strictly uses RFC 8252 loopback callbacks on `http://127.0.0.1:<port>/auth/callback`.
  - Verifies RS256 ID tokens against `https://auth.openai.com/.well-known/jwks.json` (`iss`, `aud`, `exp`, `nonce`, `sub`).
  - Checks for `chatgpt.tokens.use.direct` before allowing inference.
  - Single-flight per-account token refresh with atomic persistence of rotating 30-day refresh tokens.
  - Revokes refresh tokens via `https://auth.openai.com/api/accounts/oauth/revoke` on sign-out.
- **Multi-Account Pool & Usage Dashboard**:
  - Sign in to multiple ChatGPT accounts or workspaces simultaneously.
  - Tracks per-account local usage (`input_tokens`, `output_tokens`, `cached_tokens`, `reasoning_tokens`, requests, 429 rate-limit hits) across **5-hour**, **7-day**, and **all-time** windows.
  - Direct **Manage Usage** button per account opening `https://chatgpt.com/settings/usage` (since OpenAI does not currently expose a remaining-quota percentage API for SIWC-OSS tokens; see `openai/codex#54219`).
- **Local proxy (`http://127.0.0.1:8787/v1`)**:
  - `GET /v1/models` — translates SIWC's `/v1/models` catalog (`visibility == "list"`) to standard OpenAI model list format.
  - `POST /v1/responses` — proxies to `https://api.openai.com/v1/responses`, automatically enforcing `store: false`, `stream: true` upstream, stripping unsupported preview fields, and buffering when a local caller requests `stream: false`.
  - `POST /v1/chat/completions` — translates Chat Completions (`messages`, `tools`, `stream`) into SIWC Responses API calls, keeping system messages in the developer history for cache reuse.
  - `POST /v1/messages` — serves Claude Code's Anthropic Messages format, including SSE, images, client tools and tool results.
  - Routing strategies: **Pinned (Active Account)**, **Round-Robin**, and **Least Used (5h window)** with optional **Auto-Failover** on HTTP 429 (`subscription_sharing_usage_limit_exceeded`).

## Quick Start

### Prerequisites

- **Rust** 1.80+ (`rustup`)
- **Node.js** 18+ and `npm`
- Tauri v2 platform prerequisites (Xcode Command Line Tools on macOS, WebView2 on Windows, `libwebkit2gtk-4.1-dev` on Linux)

### Run in Development

```bash
npm install
npm run tauri dev
```

### Build Production Binary

```bash
npm run tauri build
```

## Claude Code

1. Start SIWC Hub and connect an account with plan usage enabled. If CC Switch manages Claude Code, turn off its proxy takeover and remove conflicting `ANTHROPIC_*` overrides first.
2. In **Local API → Connect → Claude Code**, copy the snippet. Merge its `env` entries into `~/.claude/settings.json` (`%USERPROFILE%\.claude\settings.json` on Windows). Keep existing unrelated settings. The snippet contains your private local key.
3. Restart `claude` and use `/model` to select an available GPT model. Check **Usage** in SIWC Hub after a turn.

The base URL for this client is the **origin without `/v1`**. Example:

```json
{
  "env": {
    "ANTHROPIC_BASE_URL": "http://127.0.0.1:8787",
    "ANTHROPIC_AUTH_TOKEN": "siwc-local-...",
    "ANTHROPIC_MODEL": "gpt-6.2-sol",
    "CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY": "1",
    "ENABLE_TOOL_SEARCH": "false"
  }
}
```

Use `ANTHROPIC_API_KEY` instead of `ANTHROPIC_AUTH_TOKEN` for `claude --bare`, which skips user settings. GPT IDs pass through. Claude aliases such as `sonnet` select an available GPT model on the routed account, preferring `gpt-6.2-sol`, then `gpt-6.3-astra`, then `gpt-6.1-sol`, then the first listed model. SIWC Hub records the actual upstream model.

This is a Messages adapter for ChatGPT models. Claude Code executes client tools locally. Anthropic-hosted tools, signed thinking blocks and exact `/v1/messages/count_tokens` counts are unavailable; the CLI can estimate context size. The [SIWC preview](https://developers.openai.com/siwc/token-sharing-open-source/preview-limitations/) does not accept an output token cap. Anthropic `max_tokens`, sampling controls, stop sequences and cache TTLs do not carry over to this route.

## Understanding cache usage

OpenAI reports reads and writes as subsets of input. SIWC Hub counts input plus output once. For example, 12,000 input tokens with 4,000 reads and 7,000 writes become 1,000 ordinary input, 4,000 cache reads and 7,000 cache creation tokens in Claude Code. Unknown counters are omitted; a reported zero is preserved. The Usage pane measures reuse over input with reported reads and flags partial coverage, including ambiguous zeroes in older journals.

The Messages adapter keeps developer instructions in the prompt prefix and uses OpenAI’s automatic caching. It does not convert Anthropic `cache_control` hints into explicit breakpoints, which some SIWC models reject. Claude Code session IDs are hashed into stable cache keys. **Cache affinity** optionally keeps keyed requests on the same ready account in round-robin mode. Pinned routing already prefers a single account. Cache hits depend on matching prefixes and upstream availability.

## Using the Local OpenAI-Compatible Endpoint

Point any OpenAI SDK or coding agent at the endpoint shown in **Local API** (default `http://127.0.0.1:8787/v1`) with the local API key generated on first launch (stored in `~/.config/siwc-hub/config.json`, never sent to OpenAI):

```python
from openai import OpenAI

client = OpenAI(
    base_url="http://127.0.0.1:8787/v1",
    api_key="siwc-local-...",  # copy from Local API
)

# Chat Completions (translated to SIWC Responses API)
resp = client.chat.completions.create(
    model="gpt-6.2-sol",
    messages=[{"role": "user", "content": "Hello from SIWC Hub!"}],
)
print(resp.choices[0].message.content)

# Or native Responses API
r = client.responses.create(
    model="gpt-6.2-sol",
    input=[{"role": "user", "content": "Hello via Responses API!"}],
)
print(r.output_text)
```

## Updates

Desktop builds check for a newer signed release on launch and every two hours (toggleable in Settings → Software) and install it on one click when asked. Nightly installs follow the rolling nightly prerelease; stable installs follow tagged releases. The mechanism, channels and signing keys are documented in [docs/updating.md](docs/updating.md).

## Security Notes

- Credentials are saved atomically with `0600` owner-only permissions under `~/.config/siwc-hub/accounts.json`.
- Tokens are never sent to the WebView frontend or printed in logs.
- The local proxy binds strictly to `127.0.0.1` and requires the local key via `Authorization: Bearer …` or `x-api-key` on `/v1/*` routes.
