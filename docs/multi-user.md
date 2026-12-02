# 多用户并发与 agent 绑定（现状）

Status: **现状记录（未改动代码）** · 记录于 2026-11-29 · 基线 `main` @ `47162c20`

本文回答一个问题：**一个 Syscity Gateway 能不能同时服务多个用户，并且每个用户只到自己的 agent？**

结论分两半：

- **并发多用户 + 每个用户绑定自己的 agent：支持。** 这是当前代码的既定形状，不是"勉强能用"。
- **真正的多租户（共享内核、按租户隔离）：不支持。** 一个网关仍是"一个运维者 + 若干被授权的使用者"，共享 agent 的工具、workspace、工作目录是共用的，全局计量也是共用的。真隔离仍要一租户一容器（[scale.md](scale.md) 路线 A）。

文中每个断言都标注了 `file:line`，文末有[证据索引](#证据索引)。全部结论来自代码阅读，**没有跑运行时实验**——需要实测的地方，文中明确标了"未实测"。

---

## 1. 支持的形状：并发 + 每用户绑定 agent

### 1.1 并发是按会话并发的，不是全局串行

- 路由后的消息按 **conversation id 分槽**：一个会话一个 `mpsc` 队列 + 一个 lane 任务，跨会话并发、会话内严格 FIFO（`src/gateway/dispatch.rs:270`、`:275`、`:357`、`:503`；引入于 `47162c20`）。单会话积压上限 64 条（`LANE_QUEUE_DEPTH`，`:309`），空闲 60 s 后 lane 自行退出（`LANE_IDLE`，`:315`）。
- 再往下，ACP 为每个会话起一个 actor，`SessionCommand` 走 per-session 队列，同一会话的 turn 串行、不同会话互不阻塞（`src/acp/session.rs:474`、`:507`）。
- turn 内部还有一道 per-conversation 信号量，防同一会话重入（`src/agent/engine/turn.rs:218`）。
- 会话语义的状态都已改成按会话 id 分键：执行控制器（pause/step/abort/steer）、tool-iteration 上限、会话级 model pin（`src/agent/mod.rs:240`、`:243`、`:269`；`src/agent/engine/controller.rs:74`、`:101`；`src/agent/agent_setup.rs:124`）。
- 连接级上限 `security.max_ws_connections`（默认 256，`src/gateway/ws/core.rs:318`）。

> 注意：`LANE_QUEUE_DEPTH` 满了会**反压**（阻塞投递），不是丢消息。
>
> 一处**例外**：OpenAI 兼容接口 `/v1/chat/completions` 不走 dispatch 的 lane，而是把 `AgentCommand::ProcessMessage` 发进该 agent 的命令循环（`src/gateway/handlers/openai.rs:353`、`src/gateway/agent_spawn.rs:369`），而这个循环是**一个 agent 一个任务、逐条处理**（`src/gateway/agent_spawn.rs:351`、`:385`）。所以同一 agent 上的多个 OpenAI 请求是串行的，跨 agent 才并发。WS / channel 流量不受这条限制。

### 1.2 身份：agent token 产生"真实 principal + 绑定的 agent"

WS 升级时凭据按固定顺序解析（`src/gateway/ws/core.rs:190`、`:212`、`:234`、`:261`）：

| 凭据 | principal（`user_id`） | `bound_agent` |
|---|---|---|
| 升级 ticket | ticket 里带的（由签发凭据决定） | ticket 里带的 |
| 会话 token（OAuth/登录） | 会话的真实用户 id | 无 |
| **agent token**（`[security.agent_tokens.<label>]`） | `entry.principal_or_label(label)` | `entry.agent_id` |
| shared token | 字面量 `"shared"` | 无 |
| tailscale / device / 匿名 | `"tailscale"` / device id / `"anonymous"` | 无 |

关键点：**agent token 让 `allowed_users` 在 WS 上第一次真正有意义**。`shared_token` 下所有调用者都塌缩成 `"shared"`，任何按人写的 `allowed_users` 都区分不出人；agent token 认证成真实 principal（`alice`），于是 `[agent_overrides.secretary] allowed_users = ["alice"]` 从第一轮起就生效（`src/gateway/config.rs:1668`、`:1717`、`:682`）。

token 也是**单向的**：客户端拿 agent token 无法"升格"为 shared token，ticket 携带 mint 凭据自己的绑定，不会更宽（`src/gateway/ws/tickets.rs:49`；`src/gateway/middleware.rs:488`、`:587`）。

### 1.3 谁能用哪个 agent：`allowed_users` 是唯一的用权限定

- 路由在**每一步**都问 `allows_principal(agent_id, caller)`：`@mention`、已有会话绑定、派生绑定键、channel 默认、workspace 默认、conversation resolver、全局 fallback（`src/inbound/router.rs:453`、`:471`、`:493`、`:512`、`:531`、`:551`、`:587`，定义在 `:779`）。`agent_principals` 在启动时由 `per_agent_allowed_users()` 播种，不是首条消息才懒加载（`src/gateway/init/pipelines.rs:65`）。
- 空列表/未设置 = 任何人可用；`"*"` 同义，在 `set_agent_principals` 里被直接删掉这条限制（`src/gateway/config.rs:669`；`src/inbound/router.rs:764`）。
- `owner` 是**描述性的**，不参与授权（`src/gateway/config.rs:696`）。"这个 agent 是谁的"看 `allowed_users`。
- 名字前缀智能路由（`"小王，xxx"`）也过同一道 `agent_usable` + `allows_principal`，且在写绑定之前就拒绝（`src/gateway/ws/chat.rs:147`、`:167`、`:211`）——避免"先绑定后拒绝"留下一条越权会话。

### 1.4 会话归属：`sessions.user_id` + 逐 handler 的归属检查

- 会话行有 owner：`sessions.create` 写 `ctx.user_id()`，`chat.send` 隐式建会话时补写（`src/gateway/ws/sessions.rs:219`、`:276`；`src/gateway/ws/chat.rs:60`）。`"shared"` / `"anonymous"` / `"ws-user"` 不记 owner（`src/memory/personality.rs:199`）。
- `sessions.list` 按 owner 过滤，再按"绑定 agent 是否可用"过滤（bound 连接额外只看自己 agent + 共享 agent）（`src/gateway/ws/sessions.rs:34`、`:58`、`:92`）。
- **列表不是承诺**：每个取 `session_id` / `session_ids` 的 handler 在分发前统一走 `deny_session_not_owned`（`src/gateway/ws/core.rs:973`、`:1013`、`:1032`；`src/gateway/ws/bound.rs:388`）。无 owner 的旧行对具名 principal 一律拒绝（fail closed）。
- 订阅也是：`sessions.subscribe` 到别人的会话会被拒，事件流按订阅过滤（`src/gateway/ws/core.rs:568`）。
- 会话内容事件（`AgentResponse` / `ContentDelta` / `ToolResult` / `Completed` …）都是会话级受众，只有订阅了该会话的连接能收到（`src/gateway/ws/core.rs:391`、`:396`–`:414`）。

### 1.5 bound 连接的第二个面：方法白名单

agent token 连接除 scope 外，还有一层**默认拒绝的封闭方法集**（`src/gateway/ws/bound.rs:59`）：只有 `chat.*`、`sessions.*`、`ask/approvals`、`agents.list/get/registry/get_config`、`workspace.list/read`、`models.*`、`ping/health` 等可用；`config.*`、`plugins.*`、`channels.*`、`acp.*`、`computer.*`、`memory.*`、`audit.*`、`cost.*`、`logs.*`、`commands.execute` 一律不可达，**与 scope 无关**。新增 WS 方法默认对 bound 连接不可见（`src/gateway/ws/core.rs:973`）。

注意这层是**"同类调用可不可以"**，具体碰哪个 agent/会话由 `check_params` + `session_usable` 再判一次（`src/gateway/ws/bound.rs:247`、`:204`）。

### 1.6 记忆是分人的

两层都分：

- **人格记忆文件**：`USER.md`、`MEMORY.md` 落到 `<base>/users/<user_id>/`；带日期的 `memory/*.md` 片段读取时先看 `<base>/users/<user_id>/memory/`，再补看共享的 `<base>/memory/`，同名片段以个人那份为准；`SOUL.md`、`IDENTITY.md`、`AGENTS.md` 等 agent 身份文件保持共用（`src/memory/personality.rs:484` 选目录、`:366`、`:369`、`:814`–`:820`；`src/agent/agent_setup.rs:643`）。分区只覆盖 `User`/`Memory` 两类，见 `scopes_type`（`:247`）。user id 经 `safe_path_component` 转义，`/`、`..`、前导 `.` 都处理过。
- **记忆检索**：系统提示在构建时把 `user_id` 传进人格层（`src/agent/agent_setup.rs:643`），随后 `MemoryManager::session_context` 也带 `user_id` 检索（`:652`）；FTS5 会话索引有 `user_id` 列并按它过滤（`src/memory/session_search.rs:70`；`src/memory/db.rs:1007`）；`memory` 工具走 `MemoryManager::retrieve` 并带上调用者（`src/tools/memory.rs:490`），其中的 SQLite 关键词回退支路显式 `for_user`（`:501`）。

**但向量/知识库那一支是共用的**：`vec_chunks` 虚拟表的列只有 `id`/`source_id`/`text`/`position`/`total_chunks`/`metadata`，没有 user 列（`src/rag/sqlite_vec_store.rs:82`–`:90`）；`search_similar` 在 `collection` 为 `None` 时走无 JOIN 的 KNN，对全表按距离取前 k（`src/rag/sqlite_vec_store.rs:206`、`:259`–`:265`），只有传了 collection 才 JOIN 出集合（`:227`–`:250`）；而混合检索的向量腿正是传 `None`（`src/memory/hybrid.rs:67` → `src/memory/vector.rs:186`、`:195`）。写进去的内容来自 `memory.add`（运维方法，不在 bound 方法面内，`src/gateway/ws/admin_ws/memory.rs:39`）和 RAG 入库。这符合"知识库本来就是共享的"的语义，但要知道：**共享 agent 上，一个人能检索到的事实在把 RAG 内容算进来之后不是严格按人隔离的**。

### 1.7 限流与成本是分人的（部分）

- HTTP 层：多档限流里 `per_user` 档按 `user_id.0` 分桶（`src/gateway/rate_limit.rs:366`），默认开启、100 次/60 s。
- WS 的 `acp.spawn` 用 `check_scoped_context(ctx, "acp:spawn")`，桶键是 `"acp:spawn:{user_id}"`（`src/gateway/ws/acp.rs:64`；`src/security/request_context.rs:209`）。
- 成本：`cost_guard` 有 per-agent 的 `daily_limit_cents` / `hourly_action_limit`，一次失控的循环只打爆那一个 agent 的额度，不拖垮全进程（`src/agent/cost_guard.rs:119`；`src/gateway/config.rs:2245`）。

---

## 2. 不支持 / 必须知道的坑

### 2.1 共享 agent 的一切资源是共用的

`AgentHandle.agent` 是 `Arc<Agent>`（`src/gateway/runtime.rs:24`、`:46`），一个 agent 只有一份：

- **workspace 目录按 agent 分，不按人分**：`resolve_workspace_dir` 只看 agent id（`src/agent/agent_config.rs:239`），`workspace.list/read` 解析出的根也如此（`src/gateway/ws/workspace.rs:35`、`:52`）。两个人共用 `secretary`，就共用它的 `workspace/`。
- **工具集、技能、插件、MCP 连接**同理，按 agent 一份。
- 工具权限可以按 agent 收窄（`allowed_tools`、`permissions`，`src/gateway/config.rs:639`、`:664`），但那是"这个 agent 能做什么"，不是"这个人能做哪些"。

要按人隔离，做法是**一人一个 agent**（各自 `allowed_users`、各自 workspace、各自 `allowed_tools`），而不是一个共享 agent 服务多人。channel 场景下 `bind_user` 会自动把 `(channel, user)` 钉到应答它的 agent 上，正是这个用法（`src/inbound/router.rs:523`、`:820`）。

### 2.2 按会话分键的 per-turn 参数：thinking 预算、model pin、执行控制器

dispatch 每次投递都会把本次的 thinking 预算写进 agent 上**按会话 id 分键**的槽：

```text
src/gateway/dispatch.rs:1174   agent_handle.agent.set_extra_params(session_id, extra).await;
src/gateway/agent_spawn.rs:888 agent.set_extra_params(session_id, extra).await;   // direct 路径
```

`extra_params` 是 `Arc<RwLock<HashMap<String, Value>>>`（`src/agent/mod.rs:260`；写于 `src/agent/agent_setup.rs:91`，每一轮 completion 用 `context.id()` 取一次，`src/agent/engine/completion.rs:252`，streaming 路径在 `:674`）。来源仍是全局的 `think.level` 运行时设置（`src/gateway/dispatch.rs:607` 读出，`:1164` 起换算成 `budget_tokens`；direct 路径 `src/gateway/agent_spawn.rs:867`–`:882`），所以同一时刻两个并发会话拿到的**值**相同——但槽是按会话分的：写 A 不会覆盖 B，clear A（`set_extra_params(.., None)`）也不影响 B。运维在一个会话跑到一半时改 `think.level`，只影响之后开始、且属于该会话的轮次，不会波及同一 agent 上其它在飞会话。

这个键是必要的，不是形式主义：`extra` 经 `CompletionParams.extra` 一路送到 provider（`src/model_router/router/mod.rs:89`，`routing.rs:106`/`:169` 两处 apply）。在此之前 `build_request` 硬写 `extra: None`，所以 gateway 走的 router 路径上 thinking 预算其实一直是**被丢掉的**——不只是跨会话串味。

同形状、都已按会话分键的是：执行控制器、tool-iteration 上限、session model pin（`src/agent/mod.rs:240`、`:243`、`:269`）。任何将来按会话区分的参数都应沿用这个键，而不是新加一个 agent 级单槽。

direct 路径（非 ACP）的 `model_override` 仍是单槽（`src/gateway/agent_spawn.rs:884`，用完在 `:899` 清掉）。它不出事的原因是这条路径本身在 per-agent 命令循环里串行（§1.1 的例外），所以同一 agent 上不会有两个 direct 轮次同时持有它。

### 2.3 全局计量是部署级的

`usage.tokens` / `usage.calls` 写在 `runtime_settings` 里，是**整个网关一份**的计数器（`src/gateway/dispatch.rs:1401`–`:1426`）。想按人算账，目前只有一个抓手：per-agent 的 `cost_guard` 花费（`agents_with_spend`，`src/agent/cost_guard.rs:283`，经 `cost.get` 读出）。没有"这个用户消耗了多少"的账；审计表的 `actor` 是自由字符串，没有 tenant 列（`src/security/persistent_audit.rs:59`）。

### 2.4 少数事件仍是广播的

- `agent.status`（`AgentStatus`）是 `Audience::All`（`src/gateway/ws/core.rs:443`、`:567` 直接放行），且状态**序列化成 `format!("{:?}", status)`**（`src/gateway/protocol.rs:819`），所以 processing 状态里带的 `session_id` 字符串会发给所有已握手连接，不看 scope、不看订阅。只暴露会话 id 与 agent 名，不含内容，但确实是"别人会话 id"的可见面。未实测。
- `computer.*` 帧、无会话的 approval、pairing 等都是设计上的运维级广播（`src/gateway/ws/core.rs:420`、`:424`、`:431`、`:442`）。
- `MessageReceived`（第三方渠道原文）只给 `write`/`admin` scope 的连接（`src/gateway/ws/core.rs:467`），不是会话过滤——bound 连接默认有 `write`，会看到渠道原文。这是"能不能操作渠道"的设计取舍，不是按人过滤。

### 2.5 存储与账户仍是单体的

- 单文件 SQLite，会话/记忆表有 `user_id` 列但没有 tenant 列；登录会话已持久化（`AuthStore` 写 `auth_sessions` / `auth_devices`，网关启动时 `with_persistence` 恢复，`src/gateway/init/security.rs:39`；`src/security/auth_store.rs:177`、`:193`），默认存储后端就是 `sqlite`（`src/gateway/config.rs:2002`），所以 `AuthManager` 的内存 HashMap（`src/security/mod.rs:77`、`:79`）只是写穿缓存。`scale.md` §4.3 说"重启即失"已被它自己的第 238 行标注为历史。
- 但**账户体系本身还是没有**：`AuthManager.users` 在运行时没有人写、也没有人读（`register_user` / `get_user` 在 `src/security/mod.rs` 之外无调用者），所以"谁是管理员、谁有哪个 scope"仍由配置里的 token/设备/`allowed_users` 决定，没有 account/org 表，也没有 OIDC。
- `scale.md` 的路线 B（共享多租户内核）所列的条件——tenant 化 schema、per-tenant home、拆进程级单例 secret、共享 session/cache 后端——**一条都还没做**（[scale.md](scale.md):16、:96–98）。会话与设备配对已落 SQLite，但那是单 `SYSCITY_HOME` 里的一个库文件，同样不带 tenant 列。
- 所以"多用户"的上限是：**一个运维者 + 一群被授权的使用者，共享一份数据目录**。要真多租户，仍是路线 A：一租户一容器、各自 `SYSCITY_HOME`。

---

## 3. 配置示例：一个人一个 agent

### 3.1 两个人的两个 agent（推荐）

```toml
[security]
auth_mode = "token"
shared_token = "…"          # 只给运维自己用；不要发给使用者

# 张三的 Desktop 用这条凭据连进来：认证成 zhangsan，只能到 agent-zhangsan
# token 本身建议走环境变量 SYSCITY_AGENT_TOKEN_ZHANGSAN
[security.agent_tokens.zhangsan]
agent_id = "agent-zhangsan"
# principal 留空 = 用表标签（zhangsan）
# scopes 默认 ["chat", "read", "write"]；write 是 sessions.create 需要的，
# 运维级写入由 ws/bound.rs 的封闭方法集挡掉，与 scope 无关

[security.agent_tokens.lisi]
agent_id = "agent-lisi"

# 用权限定：这两个 agent 各自只给一个人用（也是"个人 agent"的判据）
[agent_overrides."agent-zhangsan"]
allowed_users = ["zhangsan"]
owner = "zhangsan"          # 仅用于 UI 分组，不参与授权

[agent_overrides."agent-lisi"]
allowed_users = ["lisi"]
owner = "lisi"
```

每个 agent 自己的 workspace 在 `<SYSCITY_HOME>/agents/<id>/workspace`（`src/agent/agent_config.rs:239`），默认互不重叠；这也是"按人隔离文件"的落点。

### 3.2 一台共享的"团队秘书"

```toml
# 不写 allowed_users，也不被任何 agent token 指名 → 共享 agent
[agent_overrides.secretary]
owner = "team"

[security.agent_tokens.zhangsan]
agent_id = "agent-zhangsan"   # 仍是自己的 agent
```

共享 agent 是"没被任何 token 或 `allowed_users` 认领"的 agent（`src/gateway/ws/bound.rs:146` 判"个人 agent"，`:190` 放行其余）。bound 连接可以**访问**共享 agent，但 `sessions.list` 里只会看到自己开的那些会话——因为 owner 过滤仍然生效（`src/gateway/ws/sessions.rs:34`、`:58`）。"能访问"与"能看到别人用过什么"是两件事，这是刻意的。

> 注意"可达 vs 可见"的不对称：`agent_usable` 放行共享 agent，`deny_session_not_owned` 仍按 owner 拦会话。想确认某个连接到底能看什么，看 `sessions.list` 的结果，不要只看 `agents.list`。

### 3.3 channel（Telegram / Slack …）场景

`allowed_users` 里的 id 必须和 channel 报告的一模一样（Telegram 用 `msg.from.id` 的十进制字符串，`src/channels/telegram.rs:749`–`:753`；iMessage 用 handle 等）。channel 上不需要 agent token：每个 `(channel, user)` 的会话会被钉到应答它的 agent（`src/inbound/router.rs:523`）。
注意这条限定在 **channel 与 WS 之间不通用**：`shared_token` 只影响 WS 连接解析出的 principal（`"shared"`），渠道消息的 `user_id` 是渠道自己报的 id（`src/channels/telegram.rs:932`）。所以在同一个 gateway 上，WS 的 `shared` 客户端和 Telegram 的某人会是两个不同的 principal；按人写 `allowed_users` 时要想清楚是哪条入口在用它。

---

## 4. 怎么自己验一遍

| 想确认的 | 怎么看 |
|---|---|
| 两个会话确实并发 | `47162c20` 的测试 `routed_messages_for_two_conversations_reach_the_provider_together`（`src/gateway/dispatch.rs` 测试模块）会等两个 provider 调用同时到达，2 s 超时 |
| 会话内保序 | `lanes_dispatch_one_conversation_in_order` |
| bound 方法面是封闭的 | `src/gateway/ws/bound.rs` 的 `an_unnamed_method_is_refused` / `the_single_agent_surface_is_allowed` |
| 个人 agent 拒绝、共享 agent 放行 | `a_personal_agent_is_refused_even_when_the_caller_is_allowed_to_use_it`、`a_shared_agent_id_is_accepted` |
| 会话归属拦截 | `another_persons_session_is_refused`、`an_ownerless_row_is_refused_to_a_named_principal` |
| 订阅别人的会话被拒 | WS 方法面：`deny_session_not_owned` 同时覆盖 `session_id` 与 `session_ids`（`src/gateway/ws/core.rs:1013`、`:1032`，`sessions.subscribe` 走后者）。升级 URL 的 `?session_id=` 是另一条路径，由 `session_send_allowed` 管（`src/gateway/ws/core.rs:491`；测试 `the_upgrade_url_cannot_subscribe_to_an_owned_session`，`src/gateway/ws/bound.rs:822`） |
| 记忆按人分目录 | `src/memory/personality.rs` 的 `user_ids_sanitise_into_distinct_path_components` 等 |

跑法：`cargo test --lib gateway::` 与 `cargo test --lib memory::`（库测试，macOS 上无需显示器）。

---

## 5. 文档时效

- **[security-config.md](security-config.md) 的部署模型一节（第 46 行起）已于 2026-11-29 改正。** 旧文说"会话不在连接之间隔离、没有 owner 列、没有按对象授权、多个 principal 只是设计变更"，与现状不符（`sessions.user_id`、`deny_session_not_owned`、`sessions.list` 过滤、`ws/bound.rs` 方法面都已落地）。现在该节描述的是"已认证的多用户共享一个网关"：哪些按人隔离、哪些（共享 agent 资源、知识库、全局计量、账户体系）没有，以及真多租户仍要一租户一容器。本节 §1/§2 是它的展开。
- **[scale.md](scale.md) 的结论（路线 A 优先）仍然成立**，且本文 §2 把"共享 agent 服务多人"具体化：资源共用（§2.1）、agent 级单槽参数的形状（§2.2）、全局计量（§2.3）、少数广播事件（§2.4）、账户体系缺失（§2.5）。
- 本文只描述现状，不承诺路线；真多租户的改造清单以 `scale.md` §4 与 §5 路线 B 为准。

---

## 证据索引

身份与凭据

- `src/gateway/ws/core.rs:190` ticket 解析；`:212` 会话 token；`:234` agent token；`:261` shared token
- `src/gateway/ws/tickets.rs:49` ticket grant 带 `bound_agent`
- `src/gateway/config.rs:1668` `AgentTokenEntry`；`:1717` `principal_or_label`；`:1847` 默认 scopes；`:1911` 常量时间匹配
- `src/gateway/middleware.rs:488` `RestAuthContext`；`:587` agent token → REST 身份
- `src/gateway/ws/handshake.rs:208` shared；`:241`/`:265` device id；`:94` tailscale

用权限定

- `src/inbound/router.rs:453` mention 门；`:471` 绑定门；`:493`、`:512`、`:531`、`:551`、`:587` 其余各门；`:764` `"*"` 解除限制；`:779` `allows_principal`；`:795` `is_unrestricted`
- `src/gateway/init/pipelines.rs:65` 启动播种 `agent_principals`
- `src/gateway/config.rs:669` `allowed_users` 的语义；`:682` 字段；`:696` `owner`；`:2273` `per_agent_allowed_users`
- `src/gateway/ws/chat.rs:147`、`:167`、`:211` 智能路由的 `agent_usable` + `allows_principal`

会话归属

- `src/gateway/ws/sessions.rs:34`、`:58`、`:92` 列表过滤；`:219`、`:276` owner 写入
- `src/gateway/ws/bound.rs:388` `deny_session_not_owned`；`:204` `session_usable`
- `src/gateway/ws/core.rs:973` bound 门；`:1013`、`:1032` 归属门

bound 方法面

- `src/gateway/ws/bound.rs:59` `ALLOWED`；`:113` `method_allowed`；`:146` `is_personal_agent`；`:190` `agent_usable`；`:247` `check_params`
- `src/gateway/ws/workspace.rs:132` workspace 的 agent 校验；`:52` workspace 根按 agent 解析

并发

- `src/gateway/dispatch.rs:270`、`:275`、`:309`、`:315`、`:357`、`:503`
- `src/acp/session.rs:474`、`:507`；`src/acp/control_plane/mod.rs:296`
- `src/agent/mod.rs:240`、`:243`、`:269`；`src/agent/engine/controller.rs:74`、`:101`
- `src/agent/engine/turn.rs:218` 会话级信号量
- `src/gateway/ws/core.rs:318` 连接上限

记忆

- `src/memory/personality.rs:199` 共享身份；`:247` `scopes_type`；`:326` `for_user`；`:366`/`:369` 个人目录；`:484` `memory_path`
- `src/agent/agent_setup.rs:643` prompt 按 `user_id`；`:652` 记忆检索
- `src/memory/session_search.rs:70`；`src/memory/db.rs:1007`；`src/tools/memory.rs:490`、`:501`
- `src/rag/sqlite_vec_store.rs:82`–`:90` `vec_chunks` 无 user 列；`:206`、`:227`–`:265` KNN；`src/memory/hybrid.rs:67` 向量腿传 `None`；`src/gateway/ws/admin_ws/memory.rs:32` `memory.add`

事件可见性

- `src/gateway/ws/core.rs:391` `audience_of`；`:443` `AgentStatus` 广播；`:467` `MessageReceived`；`:568` 订阅过滤
- `src/gateway/protocol.rs:819` `agent.status` 的 Debug 序列化

共享资源与全局状态

- `src/gateway/runtime.rs:24`、`:46` `AgentHandle.agent: Arc<Agent>`
- `src/agent/agent_config.rs:239` workspace 按 agent
- `src/agent/mod.rs:260` `extra_params` 按会话分键；`src/agent/agent_setup.rs:91` 写、`:104` 读；`src/agent/engine/completion.rs:252`、`:674` 按 `context.id()` 取；经 `CompletionParams.extra` 到 provider（`src/model_router/router/routing.rs:106`、`:169`）；来源 `src/gateway/dispatch.rs:607`、`:1164`–`:1174`
- `src/gateway/dispatch.rs:1401`–`:1426` `usage.*` 全局计数
- `src/agent/cost_guard.rs:119`、`:283`；`src/gateway/config.rs:2245` per-agent 成本
- `src/gateway/rate_limit.rs:366` `per_user` 档；`src/gateway/ws/acp.rs:64` spawn 限流
- `src/security/persistent_audit.rs:59` `audit_log.actor`（无 tenant 列）
