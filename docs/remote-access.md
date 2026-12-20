# 远程访问（Remote Gateway Access）

本文说明如何让 Syscity Gateway 监听远程客户端，以及客户端如何连接远程 Gateway。

## 场景

- 在办公室/家里的机器上跑 Gateway，人在外面用 Desktop / Mobile / 浏览器连过来。
- 多个设备共享同一个 Gateway（同一份会话、配置、渠道），而不是各跑一个。

## 一、开启远程监听（Gateway 侧）

### 1. 绑定所有网卡 + 强制 TLS（HTTPS / WSS）

Gateway 默认只监听 `127.0.0.1`。要接受远程连接，绑定 `0.0.0.0`，并且**必须同时配置 TLS**：
非回环绑定没有 TLS 时 Gateway 会在启动时直接拒绝，不会开放明文控制面。两种部署方式任选其一：

**A. Gateway 原生 TLS 监听**（推荐给直接连接，或前置 L4/TCP 转发）：

```toml
[security.tls]
cert_path = "/etc/syscity/cert.pem"   # PEM 证书链（含中间证书）
key_path = "/etc/syscity/key.pem"     # PEM 私钥

[security]
auth_mode = "token"
shared_token = "<你的token>"
```

```bash
syscity start --host 0.0.0.0
```

Gateway 会用该证书在同一个端口同时提供 HTTPS 与 WSS（仅 HTTP/1.1）。证书和私钥必须成对配置，
缺失、只配一半、或 PEM 无法解析都会在监听前报错并指明路径。客户端应使用 `https://host:port`
/ `wss://host:port`。

**B. 反向代理终止 TLS**（Caddy / nginx / Cloudflare Tunnel 等）：

```toml
[security.tls]
behind_tls_proxy = true

[security]
auth_mode = "token"
shared_token = "<你的token>"
```

此时 Gateway **只能**绑定回环地址（`127.0.0.1`，`syscity start` 默认值即可）；如果绑定非回环地址，
启动校验会拒绝。反向代理必须把 `X-Forwarded-Proto: https` 传给 Gateway；除 `/live`、`/ready`、
`/health`、`/metrics` 探针外，没有该头（或值不是 `https`）的请求会被 `426 Upgrade Required`
直接拒绝，包括直连 `http://host:port` 的 WebSocket 升级。`behind_tls_proxy` 与原生
`cert_path`/`key_path` 互斥。

> ⚠️ `config.toml` 里的 `host` 会被 `syscity start` 的 `--host` **覆盖**：CLI 参数带有
> 默认值（`127.0.0.1`），因此不加 `--host 0.0.0.0` 时无论文件里写了什么，都只监听回环。
> （配置文件本身是会被解析的——顶层的 `host`/`port` 由 CLI 覆盖，其余字段以文件为准。）
>
> 现有 `client.toml`：远程模式下必须勾选 **Use TLS**，否则保存与启动都会被明确拒绝；
> 旧的未带 TLS 的远程配置解析成功但不会发起任何明文连接，也不会把 token 暴露给前端。

### 2. 开启鉴权（必须）

远程监听默认 `auth_mode = "none"`，**裸奔**。在 `config.toml` 的 `[security]` 里启用：

```toml
[security]
auth_mode = "token"
shared_token = "<你的token>"
```

`[security]` 段会被正常解析；也可以用同名环境变量覆盖（`credential_precedence` 决定谁优先）：

```bash
SYSCITY_SECURITY_AUTH_MODE=token \
SYSCITY_SECURITY_SHARED_TOKEN=<你的token> \
syscity start --host 0.0.0.0
```

- `SYSCITY_SECURITY_AUTH_MODE`：`none` | `token` | `device` | `tailscale`
- `SYSCITY_SECURITY_SHARED_TOKEN`：客户端需要出示的共享令牌
- TLS 证书路径目前只从 `config.toml` 的 `[security.tls]` 读取（没有对应的环境变量覆盖）

### 2b. 让某个客户端只连一个 agent（Agent Token）

想让别人用自己的电脑连接这台 Gateway，但**只能使用某一个 agent**，就为该 agent 发一个
agent token，而不必给他共享令牌（共享令牌能看到所有 agent）：

```toml
[security]
auth_mode = "token"

[security.agent_tokens.alice]
# token 建议走环境变量：SYSCITY_AGENT_TOKEN_ALICE=...
agent_id = "secretary"
# principal 留空 = 使用表标签（alice），对应 [agent_overrides.secretary] allowed_users
# scopes 默认 ["chat", "read", "write"]——write 是 sessions.create 需要的；运维级写入
# 由下面那条"单 agent 方法集"挡掉，跟 scope 无关
```

要点：

- **必须** `auth_mode = "token"`（或 `device`）。`auth_mode = "none"` 下不检查任何凭据，
  `agent_tokens` 会让启动直接报错，而不是看起来"限制了"。token 为空、`agent_id` 为空
  同样报错；两个条目用同一个 token 也会报错——匹配时会保留最后一个命中项，而
  `HashMap` 的遍历顺序每次启动都不同，那样同一个 Desktop 重启后可能连到不同的 agent。
- token 放在环境变量 `SYSCITY_AGENT_TOKEN_<LABEL>`（标签大写、`_` 可代 `-`），
  不要写进会被备份 / `git add -A` 的文件。
- 连接建立后 Gateway 在 `connect` 握手里返回 `bound_agent`，客户端据此隐藏 agent 切换器。
- 被绑定的连接能调用的是"单 agent"方法集（聊天、会话、审批、模型选择等），
  `config.set` / `agents.update` / `computer.run` 等运维方法一律 `FORBIDDEN`；
  请求里出现**别人的私有** `agent_id` / `session_id`（即带 `allowed_users` 限制、
  且不是自己那个的）也会被拒绝。
- 既没有 `allowed_users` 限制、也没有 agent token 指向的 agent 是"共享 agent"，被绑定的连接同样可以连它
  （比如团队公用的秘书 agent），也能在 `sessions.list` 里看到自己跟它的会话；
  `agents.registry` 里这类条目会带 `read_only: true`，客户端据此不显示改名/删除菜单。

> 更多鉴权模式（Device 配对、Tailscale）见 `docs/security-config.md`。

### 3. 防火墙

确保机器防火墙放行 `18080`（或你配置的端口），并且该端口对目标网络可达。

### 4. 验证

```bash
# 原生 TLS（把 cert 换成你的证书；自签证书加 -k 仅用于本地验证）:
curl --noproxy "*" https://127.0.0.1:18080/live   # 200
# 反向代理模式（代理传 X-Forwarded-Proto: https）:
curl --noproxy "*" http://127.0.0.1:18080/live    # 200（探针豁免）
curl --noproxy "*" -i http://127.0.0.1:18080/v1/models \
  -H "Authorization: Bearer <token>"             # 无 X-Forwarded-Proto → 426
# WS 握手（wss://）：
#   无 token → 401
#   带 Authorization: Bearer <token> → 101
```

## 二、客户端连接远程 Gateway

客户端启动时选择「连远程 Gateway」或「本地运行」。远程模式需要填：地址（host:port）+ token，
并**必须启用 TLS** 走 `https://` / `wss://`。token 可以是共享令牌，也可以是某个 agent 的令牌
（见 2b），填 agent 令牌时客户端只会列出并使用那个 agent。

| 客户端 | 状态 |
|---|---|
| **Desktop** | 首次启动即可连远程（欢迎页「选择网关」，或启动页的「检查连接设置」）；设置页「Connection」同样可选本地/远程（`~/.syscity/client.toml`）；远程模式强制 TLS + token，支持 agent token |
| **Mobile** | 与 Desktop 相同（首次启动与设置页 Connection，配置存应用沙盒）；本地模式用内嵌 gateway + per-install token |
| **Web（浏览器）** | 两种方式：直接打开远程 Gateway 的 UI（同源），或「Connection」设置里填远程 base URL + token（存 localStorage）作为独立客户端；非回环 base URL 必须是 `https://` |

首次启动时连远程，走的是同一个 Connection 表单，几点区别值得知道：

- **保存后需要重启**。连接（地址、凭据、端口）在启动时确定，改完表单点「保存并重启」；
  只保存不重启，下一次启动才生效。
- **远程模式不会回退到本地 gateway**。地址填错、TLS 未启用或网关没起来，界面会停在启动页
  （远程配置被拒绝时会收到 `gateway-down` 及明确原因）——启动页在等待超过 6 秒后会给出
  「检查连接设置」入口。表单本身不依赖网关（数据来自 `get_connection` 命令），网关连不上也能改。
  无法连接或降级的配置（空 host、把 `http://` 粘进 host 字段、端口为 0、**未勾选 Use TLS**）
  在保存时就被拒绝，不会写进 `client.toml`；旧版留下的明文远程配置启动时也会被拒绝，
  不会发起明文连接，也不会把 token 交给前端。
- **Web 客户端**：非回环 `http://` base URL 在保存时直接被拒绝；即使 localStorage 里已有旧的
  不安全地址，客户端在发 WebSocket / 带 Bearer 的 HTTP 请求前也会拒绝连接。回环
  `http://127.0.0.1` / `http://localhost` 仅用于本地开发。

Desktop / Web 的 TLS 开关（Tauri 表单为 **Use TLS**）现在既支持直连 Gateway 的原生 TLS
监听，也支持前置反向代理（Caddy / nginx / Cloudflare Tunnel 等）终止 TLS 后转发；
Gateway 本身不会再以明文服务非回环地址。

### 安全建议

- 远程访问（包括局域网和 tailnet）一律使用 `https://` / `wss://`；不要再使用明文 `http://`。
- 直连时把证书放在 Gateway 的 `security.tls.cert_path` / `key_path`；用反代时在 Gateway 上设置
  `behind_tls_proxy = true` 且只监听 `127.0.0.1`，并确保代理覆盖（而非透传/保留伪造的）
  `X-Forwarded-Proto`。
- 远程模式下客户端填写的 token 要么是 Gateway 的 shared token，要么是某个
  `[security.agent_tokens.<label>]` 里的 agent token；由 Gateway 判断是哪种，
  客户端无法把 agent token "升格"为共享令牌。

## 三、已知问题

- **`--host` 会覆盖 `config.toml` 的 `host`**：`syscity start` 的 `--host`/`--port`
  带有默认值，且无条件写入生效配置，因此只改文件里的 `host` 不会改变监听地址。
  其余字段（含整个 `[security]` 段）以文件为准。
