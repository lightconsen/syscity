# Security Configuration

This guide covers how to configure Syscity's security: authentication modes,
rate limiting, CORS/CSP headers, device pairing, and trusted proxies.

All settings live under the `[security]` table in `~/.syscity/syscity.toml`.
The implementation lives in `src/gateway/config.rs` (`SecurityConfig`) and
`src/security/`. For the module-level design, see
[modules/security.md](modules/security.md).

> **Defaults are open for local development.** Out of the box `auth_required =
> false` and `auth_mode = "none"`, so anyone who can reach the port can connect.
> Before exposing Syscity beyond `127.0.0.1`, enable authentication.

## Quick reference

```toml
[security]
enabled = true            # master switch: auth + rate limiting + security headers
auth_required = true      # reject unauthenticated HTTP/WS upgrades
auth_mode = "token"       # none | token | device | tailscale
shared_token = "…"        # required for auth_mode = "token"
pairing_required = false  # require device pairing for new users
security_headers = true   # emit CSP / security headers
```

Apply with the CLI (then `syscity reload`):

```bash
syscity config set security.enabled=true
syscity config set security.auth_required=true
syscity config set security.auth_mode=token
syscity reload
```

> **Secrets are masked on remote read surfaces.** Anything that returns
> config content to a client — REST `GET /api/v1/config`, the agent-facing
> `config.get` / `config.schema.lookup` gateway tools, `models.list` — runs
> through the canonical masking walker (`src/secrets/mask.rs`), so
> `shared_token`, provider `api_key`s, and channel `credentials` come back as
> `abc••••wxyz`. The local CLI (`syscity config get`) reads the file directly
> and is unmasked. Over WebSocket, `config.get` returns only a SHA-256
> `revision`; `config.set` accepts an optional `base_revision` and rejects
> stale writes with `REVISION_CONFLICT` (compare-and-swap).

## Deployment model: authenticated users share one gateway

The gateway can serve several people at once, each authenticated as their own
principal. Execution is concurrent per conversation (not globally serial), and a
session belongs to the person whose history it carries. That ownership is
enforced, not just a listing convention:

- `sessions.user_id` is recorded when a session is created — by
  `sessions.create`, and implicitly by `chat.send` for a conversation that has
  no row yet.
- `sessions.list` narrows to the caller's own rows; a bound client further to
  its agent's rows plus any shared agent's.
- Every handler that accepts a `session_id` / `session_ids` — `chat.history`,
  rename, delete, undo, export and subscribe included — refuses one it does not
  own, in one place before dispatch
  (`src/gateway/ws/bound.rs::deny_session_not_owned`). An unowned legacy row is
  refused to a named principal (fail closed): "never had an owner" cannot be
  told apart from "the owner was lost", and serving it would be a leak.

Three identities are exempt because they *are* the single-identity deployment:
`shared` (a `shared_token` connection), `anonymous` (`auth_mode = "none"`) and
`ws-user` (the local client). They record no owner and see every session, which
is what a single operator expects. To give people distinct identities, use
[agent access tokens](#agent-access-tokens), device mode, or Tailscale.

What sharing does **not** isolate (details in
[multi-user.md](multi-user.md) §2):

- **A shared agent's resources.** Workspace directory, tool set, plugins and
  MCP connections belong to the agent, not the caller. Give each person their
  own agent rather than serving several people from one shared agent.
- **The vector store / knowledge base.** Retrieval is not partitioned by user.
  Memory *files* are (`users/<user_id>/`), the knowledge base is shared on
  purpose.
- **Global counters.** `usage.tokens` / `usage.calls` are per deployment; only
  `cost_guard` spend is tracked per agent.
- **Accounts.** There is no account, org, or admin table — "who may do what"
  comes from the tokens, devices and `allowed_users` in the config.

So multi-user concurrency with per-user agent binding is supported;
**multi-tenancy is not**: one gateway shares one `SYSCITY_HOME`, with no tenant
column in its tables. Real isolation is still one gateway (or one container)
per tenant, each with its own `SYSCITY_HOME` — see [scale.md](scale.md), route A.

Treat `/ws` reachability as the security boundary. The `auth_mode` guards, the
Origin/Host check on the upgrade, and the connection cap all exist to keep that
boundary meaningful — see [modules/tui.md](modules/tui.md) for the client side.

## Authentication modes

`auth_mode` (enum in `src/gateway/protocol.rs`) selects the strategy:

| Mode | Value | Use case |
|------|-------|----------|
| **None** | `"none"` | Local dev only — anonymous access (default) |
| **Token** | `"token"` | A single shared secret for trusted clients |
| **Device** | `"device"` | Per-device pairing with approval |
| **Tailscale** | `"tailscale"` | Identity from the Tailscale tailnet |

`auth_required` gates the HTTP/WebSocket upgrade middleware. When `auth_mode`
is not `none`, the connection is rejected with **401** unless a valid credential
is presented.

### Token mode

The simplest authenticated setup. Define a shared secret:

```toml
[security]
enabled = true
auth_required = true
auth_mode = "token"
shared_token = "<generated below>"
```

Generate a strong secret instead of hand-picking one:

```bash
syscity config set security.shared_token="$(openssl rand -hex 32)"
```

Clients present the token in any of these ways (any one suffices):

- **Bearer header:** `Authorization: Bearer <token>`
- **Upgrade ticket** (preferred for browser WebSocket, where headers can't be
  set): `POST /api/v1/ws-ticket` with the token as a Bearer header returns
  `{"ticket": "...", "expires_in": 30}`, and the connection then uses
  `ws://host:18080/ws?ticket=<ticket>`. A ticket is single-use and short-lived,
  so a URL that leaks — devtools, a proxy log, a copy-paste — is worthless
  within seconds. What the ticket is worth is what the minting credential was
  worth; minting never widens access.
- **Query parameter** (kept for a client that cannot fetch a ticket first):
  `ws://host:18080/ws?token=<token>`. The token therefore still appears in URLs
  for those clients — prefer the ticket — and the gateway redacts credential
  parameters from its own log lines (`gateway/middleware.rs::redact_uri`).

  The web client reaches for this fallback only when the gateway has no
  exchange at all (a 404/405/501 from `/api/v1/ws-ticket`). A *refused*
  exchange — a rejected credential, a network fault — refuses the connection
  and retries on the normal backoff instead, because falling back would put
  the token in a URL at exactly the moment it is already being declined.
- **ACP `connect` handshake:** `params.auth.token = "<token>"`

The TUI client passes it directly:

```bash
syscity tui --host <host> --port 18080 --token <token>
```

Notes:
- A connection authenticated by `shared_token` gets `user_id = "shared"` and the
  default scopes (`chat`, `read`). All shared-token clients share one identity —
  use device or Tailscale mode if you need to distinguish users.
- Token mode **also** accepts already-issued session tokens (e.g. from OAuth
  login), validated via the session store.
- Token mode **also** accepts agent access tokens — see below.

### Agent access tokens

A `[security.agent_tokens.<label>]` entry is one credential bound to one
`(principal, agent_id)`. It authenticates as a real user id rather than
`"shared"`, and the connection is confined to that one agent:

```toml
[security]
auth_mode = "token"

[security.agent_tokens.alice]
agent_id = "secretary"
principal = ""          # empty = the table label ("alice")
# scopes default to ["chat", "read", "write"]

[agent_overrides.secretary]
allowed_users = ["alice"]
```

- The token itself is best supplied as `SYSCITY_AGENT_TOKEN_ALICE` (the label,
  upper-cased; `_` may stand for `-`) so it never lands in a file. A `token`
  key works too.
- `auth_mode = "none"` with `agent_tokens` present is a startup error: nothing
  checks a token there, so the table would restrict nobody. An entry with an
  empty token or `agent_id` is refused for the same reason. Two entries that
  share a token are refused as well: the matcher compares every entry and
  keeps the last match, so the binding such a token produces would depend on
  `HashMap` order — which changes between runs — and the same Desktop would
  reach a different agent after a restart.
- The default scopes are `chat`, `read` and `write`. `write` is what
  `sessions.create` needs, so without it a token holder could not open a
  session at all; it is safe on this credential because `agent_id` is
  mandatory and the closed method surface below refuses every deployment-wide
  write (`config.set`, `agents.update`, `plugins.*`, `computer.run`) before a
  scope is consulted. Narrow it with `scopes = ["chat", "read"]` if you want
  a read-and-talk-only token.
- Enforcement is two-layered: a **closed** method allow-list
  (`src/gateway/ws/bound.rs`) — a method not listed is refused, so a newly
  added WS method does not silently become reachable — and a parameter check
  refusing any `agent_id` / `id` / `session_id` / `session_ids` that names a
  *personal* agent (one with `allowed_users`) other than its own, or a
  personal agent's conversation.
- **Shared agents are reachable.** A *shared* agent is one that neither
  `allowed_users` nor an agent token claims. Such an agent is open to every
  bound connection, the same way it is open to everyone else:
  a team member's Desktop may talk to the shared secretary, open a session
  with it, and see that session in its list. This is deliberately narrower
  than "any agent the principal may use" — an agent restricted to
  `["alice"]` is alice's personal agent, not a shared one, and stays out of
  a bound connection's sidebar even when its principal is in the list.
  `agents.list`, `agents.registry`, `workspace.*` and `sessions.list` are
  narrowed to the bound agent **plus the shared agents** rather than refused,
  since a client serving one agent still has a use for "its" entries and the
  ones it may visit. Registry entries other than its own carry
  `read_only: true`; the shared agent cannot be reconfigured from this
  connection.
- `shared_token` remains the operator credential: it sees and drives every
  agent, and its `default` agent may also use any tokenless agent. An agent
  token is what you hand somebody whose Desktop should only use their own
  agent (and the shared ones).
- Over WebSocket the `connect` handshake answers `bound_agent`, and the ticket
  exchange (`/api/v1/ws-ticket`) carries the binding, so a ticket is never
  wider than the token that minted it. The OpenAI-compatible
  `/v1/chat/completions` (agent mode) likewise answers with the bound agent
  instead of `default`.

### Device mode

Each device must be paired and approved before it can connect.

```toml
[security]
enabled = true
auth_required = true
auth_mode = "device"
pairing_required = true
```

Pairing workflow (CLI):

```bash
syscity device list              # list pending / paired devices
syscity device approve <code>    # approve a pairing code
syscity device reject <code>
syscity device revoke <id>
syscity device qr <code>         # render a QR / setup URL for the device
```

Pairing codes are 8-character unambiguous strings and can be delivered as a QR
code or a `syscity://pair/{code}` URI (`src/security/device_pairing.rs`).

### Tailscale mode

Derives identity from the Tailscale tailnet via `tailscale whois` (cached).

```toml
[security]
enabled = true
auth_required = true
auth_mode = "tailscale"
allowed_tailnets = ["example.ts.net"]   # empty = any tailnet allowed
tailscale_auth_ttl_secs = 300           # whois cache TTL
```

Requires the host to be on a tailnet.

## Scopes

Sessions carry scopes that gate WebSocket RPC methods
(`src/gateway/protocol.rs`):

| Scope | Grants |
|-------|--------|
| `chat` | `chat.send`, `chat.abort` |
| `read` | read-only queries, `acp.list/status/tree` |
| `write` | task mutation, config writes |
| `acp` | sub-agent execution |
| `pairing` | receives `device.pair.requested` — the event carrying a pairing code. It gates no RPC method of its own. |
| `admin` | admin/control-plane operations |

Granted scopes come from the credential, never from the request: a client may
ask for *less* than it is entitled to, never more (`resolve_scopes`). The
defaults are `chat`+`read`+`write`+`pairing` for anonymous local clients
(`local_scopes`) and `chat`+`read`+`pairing` for a `shared_token`
(`shared_token_scopes`) — all configurable. Narrowing a client's scopes is also
how pairing codes are kept away from it. Admin commands require `admin`.

## Rate limiting

`[security.rate_limit]` supports a legacy token bucket and a multi-tier
sliding-window limiter.

```toml
[security.rate_limit]
enabled = true
multi_tier = true       # use the sliding-window tiers below
loopback_exempt = true  # skip limits for 127.0.0.1 / ::1

# Each tier: enabled / capacity (requests) / window_secs
[security.rate_limit.global]
enabled = true
capacity = 100
window_secs = 60

[security.rate_limit.per_user]
capacity = 100
window_secs = 60

[security.rate_limit.per_ip]
capacity = 100
window_secs = 60
```

Available tiers: `global`, `per_user`, `per_ip`, `per_endpoint`,
`shared_secret`, `device_token`, `hook_auth`, `control_plane_write`. A
`[security.rate_limit.lockout]` section configures lockout after repeated
failures. If `multi_tier = false`, the legacy `capacity` / `refill_rate`
token-bucket fields apply instead.

## Security headers (CORS / CSP)

Enabled by `security_headers = true`.

```toml
[security.cors]
enabled = true
allowed_origins = ["*"]          # tighten to your UI origin in production
allow_credentials = false        # must stay false while allowed_origins is "*"
max_age_secs = 3600

[security.csp]
enabled = true
use_nonce = true                 # nonce inline scripts
# policy = "default-src 'self'; …"  # override the default policy if needed
```

`allowed_origins = ["*"]` and `allow_credentials = true` are refused together,
and the gateway **refuses to start** on the pair rather than quietly dropping
one half of it. A wildcard origin with credentials tells every browser that any
site may make credentialed requests, which turns "allow anything" from a
convenience into a cross-origin read. To send credentials across origins, list
the origins you trust instead of the wildcard:

```toml
[security.cors]
allowed_origins = ["https://your-ui.example"]
allow_credentials = true
```

Nothing in Syscity asks for `allow_credentials`: cookies are not a credential
here — a client presents a bearer token or a single-use WebSocket upgrade
ticket — and the flag only decides whether a *browser* is permitted to attach
cookies it may already hold.

The default CSP restricts scripts/styles to `'self'`, allows `ws:`/`wss:` for
the WebSocket connection, and sets `frame-ancestors 'none'`. In production,
narrow `cors.allowed_origins` to your actual UI origin rather than `*`.

## Trusted proxy

When Syscity runs behind a reverse proxy, configure trusted-proxy handling so
client IPs and forwarded identities are honored only from known proxies.

```toml
trusted_proxies = ["10.0.0.1"]   # IPs allowed to set X-Forwarded-For

[security.trusted_proxy]
# IP whitelist/CIDR, required headers, user extraction, allowUsers whitelist
```

Never trust forwarding headers from arbitrary clients — only list proxies you
control.

## Credentials from the environment

Secrets can come from environment variables instead of the config file. The
`credential_precedence` setting controls who wins:

```toml
[security]
credential_precedence = "env_first"   # env_first | config_first
```

- `env_first` — the env var always overrides the config value.
- `config_first` — env var is used only when the config value is empty.

Relevant variables (applied in `src/daemon.rs`):

| Variable | Sets |
|----------|------|
| `SYSCITY_SECURITY_SHARED_TOKEN` | `security.shared_token` |
| `SYSCITY_AGENT_TOKEN_<LABEL>` | `security.agent_tokens.<label>.token` — one variable per entry, so no agent credential needs to live in the file |
| `SYSCITY_API_KEY` + `SYSCITY_BASE_URL` | LLM provider credentials |

For other secrets, config values support `SecretRef` resolution via `env`,
`file`, and `exec` providers (`src/security/`).

## Recommended production baseline

```toml
[security]
enabled = true
auth_required = true
auth_mode = "token"            # or "device" / "tailscale"
shared_token = "…"             # via SYSCITY_SECURITY_SHARED_TOKEN in prod
security_headers = true
credential_precedence = "env_first"

[security.rate_limit]
enabled = true
multi_tier = true
loopback_exempt = true

[security.cors]
allowed_origins = ["https://your-ui.example.com"]
```

Then keep the secret out of the file:

```bash
export SYSCITY_SECURITY_SHARED_TOKEN="$(openssl rand -hex 32)"
syscity start
```

## See also

- [Getting Started](getting-started.md)
- [Security module design](modules/security.md)
- [Gateway](modules/gateway.md)
- [Protocol](protocol.md)
