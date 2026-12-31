# SoloDock API 与实时流

> [English](../api-and-streams.md)（权威版本） · 简体中文

SoloDock 的管理 API 与嵌入式 UI 使用 `public_origin` 的 canonical HTTPS authority。生产进程只监听 loopback，由外部 Tunnel/WAF/TLS 提供公网入口；reverse proxy 必须保留该外部 `Host`，`Forwarded`、`X-Forwarded-Host` 等 header 不会授权路由。应用自身仍执行 authority、认证、Origin、CSRF、请求大小和权限检查。

## 认证边界

- 首次启动生成一次性 `bootstrap.token`，管理员凭据只能通过 bootstrap endpoint 初始化；
- 密码使用 Argon2id，只有一个管理员账户；
- 登录建立 Secure、HttpOnly、SameSite=Strict session cookie；
- authenticated mutation 同时要求与 `public_origin` 精确匹配的 `Origin` 和 double-submit `X-CSRF-Token`；
- session 有期限，可 logout 或 revoke-all；SSE heartbeat 也会重新验证；
- 已认证管理员只有在证明当前密码后才能轮换密码；成功轮换会撤销包括调用者在内的全部 session，并使两个浏览器 cookie 过期；
- 登录限速、成功/失败及敏感管理动作写入审计，但不记录密码、cookie 或 secret。

认证协议 endpoint 不使用业务 `Idempotency-Key`。它们依靠 singleton credential、一次性 token 或随机 session 建立自己的重放边界。

## 管理 API 契约

Management authority 可访问 management API、认证、SSE、UI/assets、`/healthz` 与 `/favicon.svg`，但不能访问 `/hooks/**`。可选 webhook authority 只接受精确的 `POST /hooks/v1/apps/<canonical-lowercase-UUID>/registry`。当 loopback listen authority 与 management 不同时，它永久仅接受精确的 `GET /healthz` 与 `GET /favicon.svg`，以兼容本地 updater；其他所有 authority/path/method 组合都返回 body-minimal 且带 `Cache-Control: no-store` 的 `404`，不会透露已配置 authority。

所有 `/api/v1/**` 响应使用 `Cache-Control: no-store`，并返回 allowlist DTO，不直接序列化 Docker、Registry 或内部存储 model。错误保持稳定的 code、脱敏 message 和 `request_id`。配置校验错误还可带向后兼容的 `issues`；每项只含字段路径、稳定 code 和安全说明，不回显输入值、Secret、credential 或宿主路径：

```json
{
  "code": "APP_BUSY",
  "message": "The application already has an active mutation",
  "request_id": "...",
  "issues": [
    {
      "path": "health.http.retries",
      "code": "HEALTH_RETRIES_OUT_OF_RANGE",
      "message": "重试次数超出允许范围"
    }
  ]
}
```

Web client 会在解析 response body 前先处理 HTTP `401`，因此即使 Tunnel 或 WAF 替换为 HTML、空 body 或畸形 JSON，过期或已撤销的 session 仍会返回认证界面。其他非成功响应只在 media type 为 `application/json` 或 `+json`，且稳定错误 envelope 的 runtime shape 符合预期时才按 API 错误解析；否则保留真实 HTTP status，但使用本地 `HTTP_ERROR` 消息，绝不显示 response body。经过长度和字符约束的安全 `X-Request-ID` header 优先于有效 JSON `request_id`；不安全标识会被丢弃。

logout 与全局 session revoke 仅在服务器确认成功后才改变浏览器的 authenticated 状态；`401` 仍走统一 unauthorized 路径。network、CSRF/WAF、throttling 或服务端失败会保留当前 authenticated view，并显示可重试的脱敏错误；transport failure 明确保持“结果未知”，不会伪报成功。

`PUT /api/v1/me/password` 要求 authenticated session、精确 Origin、double-submit CSRF，以及只包含 `current_password` 与 `new_password` 的 JSON object。新密码复用 bootstrap 的 14–128 个 Unicode scalar、最多 512 bytes 规则。当前密码错误返回 HTTP 403 `CURRENT_PASSWORD_INVALID`；共享认证 cooldown 返回 HTTP 429 `AUTH_COOLDOWN`。该 endpoint 不使用也不要求 `Idempotency-Key`。成功时在单一事务中更新 Argon2id hash、删除全部 session、清空共享 throttle、追加脱敏的 `auth.password_change` audit event，使两个受管 cookie 过期并返回 204。任一事务失败都会保留旧 hash、session、throttle 和 audit 状态，且不使 cookie 过期。

Web Settings 的安全表单只在 component memory 中保存密码值，confirmation 只用于 client-side 检查。确认收到 204 后才返回登录页。确定性 JSON 错误仍停留在 authenticated shell；无法确认的 network 或 proxy 结果不会自动重试，并提示管理员刷新后先尝试新密码，再决定是否重试。

持久业务 mutation 必须携带 16–128 字节安全 ASCII `Idempotency-Key`。SQLite 保存 request fingerprint/HMAC、operation 状态和脱敏响应；相同 key 与相同 request 可 replay，换 body/route/method 会冲突。Registry credential 与 webhook secret 在前端 retry identity 中只保留 hash，并在后端 API 的受管 parsed buffer 中使用 zeroizing wrapper。

Web 客户端仅在 mutation 结果未知时保留幂等键供人工重试：network reject 或 abort、未通过运行时校验的 edge/proxy 错误响应、意外 success status，以及任意 HTTP 5xx。通过运行时校验的 backend JSON 4xx 能证明 mutation 已被拒绝、未应用，因此下一次人工提交会使用新 key；确认成功也会清除 key。分类只在共享 API boundary 完成，原始 response body 和 write-only secret 都不会进入用户可见错误。

terminal replay record 通常在 24 小时后过期，但清理是低频 service operation，不再作为无关 mutation claim 的隐藏副作用。每个有界清理批次开始前，SoloDock 都会盘点所有由 finalizer 管理的 filesystem artifact，并保留其引用的 exact operation proof。任一 application、credential 或 webhook artifact inventory 不完整或无效时，本轮清理零删除。pending 与 interrupted record 永不按时间回收。

接口按稳定资源分组：

- app catalog、detail、draft、validate、lifecycle 和 deletion；
- 内置 app preset 与只读 OCI image config 建议；
- Registry credential；
- deployment schedule、history、detail 和 rollback；
- per-app webhook status/configure/revoke；
- 全局显示设置 `GET/PUT /api/v1/settings`；
- system health、drift 和 installation identity；
- events、logs 和 stats SSE。

具体 route、body limit 和字段以 `src/api/mod.rs`、DTO 与生成的前端类型为准。文档不复制容易漂移的完整 route 表。

`POST /api/v1/apps` 只接受 1–20 字符的不可变 `slug` 并返回 `UNCONFIGURED` 应用。首次 draft mutation 接受 `expected_revision: null`，以后必须提交精确 UUID；两种路径共享 revision/idempotency guard。Draft 输入包含 `1..=600` 的 `stop_grace_period_seconds`（缺失默认 `10`）、新 revision 默认启用的 `owned_default_network`/`service_discovery_enabled` 和结构化 external attachment。Compose 预检返回最终停机宽限、network mode、attachment、platform DNS alias、warning 与版本化资源 identity。

草稿编辑器在保存期间继续允许输入。确认成功后，当前编辑会话使用响应中的 `app.config_revision` 推进基准，并同步已保存 Secret/文件基准，保留等待期间新增的输入。只有仍与提交值匹配的敏感输入才会清空，后续保存相对已确认 revision 生成 keep/replace/delete。后续读取失败时仍保留 revision 和输入，并标明应用事实尚未刷新；读取到外部修改产生的其他 revision 仍需处理冲突，结果未知的请求不会推进基准。普通环境变量批量原文（包括非法行）、编辑模式和校验错误在同一编辑会话内切换页签后保留。预检成功与错误响应仅作用于发起该请求且输入未变化的编辑会话。保存和预检校验当前原文；显式重新载入草稿或开始新编辑会话会重置原文。

草稿请求支持可选的 `environment.order` 数组，必须将所有有效普通变量和 Secret 的 key 各列一次，不包含已删除的 Secret。存在时，草稿响应通过 `environment_order` 返回该顺序。顺序持久化到配置元数据并受配置完整性哈希保护；顺序变化会创建新的配置 revision。省略顺序时沿用旧版规范排序。已有 revision 无需迁移，保留原哈希。

`GET /api/v1/app-presets` 只返回版本化公开 descriptor；`POST /api/v1/apps/from-preset` 以 write-only 变量生成正常 revision。PostgreSQL v1 支持 major 18/17，分别挂载 `/var/lib/postgresql` 与 `/var/lib/postgresql/data`，不使用 `latest`，且 response 不回显密码。Web 随后以独立稳定幂等键调用现有 deployment mutation；创建成功而部署失败时保留可恢复应用。

pgAdmin v1 使用 `preset_id: "pgadmin"`、`preset_schema_version: 1` 和 `variables: {"email": "admin@example.com", "password": "<16–256 字节>", "host_port": 5050}`。公开 descriptor 包含 `image` 和 `default_host_port`；PostgreSQL 专用默认字段仍仅出现在 PostgreSQL descriptor 中。模板固定使用 `dpage/pgadmin4:9.17`，仅发布 `127.0.0.1:<host_port>:5050/tcp`，并启用服务发现。密码沿用现有受管 secret 流程，绝不回显。未知变量、无效邮箱/端口/密码和不支持的模板/schema 组合均被拒绝。

`POST /api/v1/images/inspect-config` 复用 Registry credential 与 manifest resolver，验证 config blob digest/大小/media type，只投影 exposed ports、volume targets、healthcheck presence、user 和 stop signal。Web 通过统一的 JSON/CSRF mutation helper 发起这个只读 POST，并原样提交当前选择的 credential reference；它不需要 durable idempotency ledger。API 不返回 image Env、labels、entrypoint/command，不写 revision；用户明确采用建议后仍走正常 draft mutation。

应用详情返回版本化 naming helper 基于不可变 slug 和 UUID 生成的 resource name，并把依据实际 release identity 选择的 immutable expected network plan、expected owned identity、Docker actual driver/bridge 和 container attachment 分开展示。实际 attachment name 集不相等时报告 `NETWORK_ATTACHMENT_MISMATCH`；driver 或显式 bridge option 不一致时报告 `NETWORK_BRIDGE_IDENTITY_MISMATCH`；external attachment 缺少任一期望 alias 时报告 `NETWORK_ALIAS_MISMATCH`。不完整 inspect 不伪造 mismatch，而使 observation 保持 incomplete。

`GET /healthz` 只返回最小进程存活信息。认证后的 system health 才展示 Docker capability、filesystem recovery、projection、deployment、poll、webhook、主机 `MemAvailable`、disk、credential 和 stream 状态。`GET /api/v1/system/installation` 同样要求认证，只返回经过规范校验的 `stable`、`main`、`development` 或 `unknown` channel 以及 canonical version/source/package identity 字段。它在每次请求时读取固定的 `/usr/local/bin/solodock` 受管 symlink 与所选身份限定 generation 的 `INSTALL_MANIFEST`，且 generation name 必须绑定 manifest 的 version 与 package identity；它不接受 request path，也不反射未校验文件内容。正常源码运行且没有受管安装时返回 `development`；受管 manifest 缺失、不安全、损坏或不一致时返回 `unknown`，两种情况都不阻断控制台其他能力。Docker 不可用时认证控制面仍可启动；catalog 保留 filesystem 事实，无法完整观察的 drift 明确标记为 incomplete。

Package helper 通过无副作用的 `solodock inspect-packaged-config /etc/solodock/config.toml` 命令取得 probe URL，而不是使用 HTTP endpoint 或 shell TOML parser。其固定、带版本的行记录只包含规范化 local health URL/authority 与 management authority。Updater 会在已配置的 IPv4 或带方括号 IPv6 loopback authority 上探测精确 `/healthz` 与 `/favicon.svg`，不存在另一套 `--health-url` override。

`GET /api/v1/settings` 返回 revision、显示时区、IANA 列表、动态 `allowed_bind_roots`、`slug_max_length`、支持的 mount 类型，以及由 Rust domain 定义的 `configuration_limits.health`。Web 只使用这份 capability 设置健康字段的 min/max/default；缺少 capability 时禁止保存配置。`PUT` 原子更新时区与 bind roots；删除被 draft、active、pending 或磁盘上保留的任一历史 release 配置引用的 root 会返回 `BIND_ROOT_IN_USE`。扫描或制品读取失败也会拒绝该操作。设置 mutation要求 `expected_revision`、`Idempotency-Key`、精确 Origin、session 与 CSRF。显示设置只影响 Web formatter，所有 API/SSE timestamp 继续返回 RFC3339 UTC。

## 两阶段删除

删除不能只依赖 UI 当前显示。preview 在协调锁内从 fresh filesystem、verified active/pending config、webhook artifact 和 Docker observation生成 canonical facts，并签发短期 confirmation token。

DELETE 提交 token、slug 和是否移除 container；系统在 token consume 前及 filesystem tombstone前重算完整 facts hash。Network facts 包含 mode 所决定的 owned/external kind、aliases、active/pending/draft scope 和存在性，因此 attachment mode 或 alias 变化会使 token 失效。Bind facts 包含安全逐级探测得到的存在状态，对确认缺失的目录返回 `exists: false`。执行前发现 bind 存在状态、容器身份或已验证的 Compose 发生变化时，预览失效并拒绝删除。如果容器移除后事实发生变化，最终复验仍可阻止文件系统 tombstone。默认只 unregister，显式 remove 只作用于 token 绑定的 active release 精确容器，并保留所有 volume、bind 内容和 network。只有 pending release 的容器可在注销时保留，不能通过该端点移除。执行 stop 和 remove 前会重新验证规范 Compose。

成功 tombstone 必须先从 catalog 发布移除，再精确 finalize；projection 或 fsync 不确定时保留 tombstone并由 reconciler/startup继续收敛。删除 app 会永久删除其受管 config/secret 与 webhook secret，因此 locked preview 必须明确提示。

应用详情在页面可见时约每 10 秒刷新应用事实和部署历史，页面重新可见时立即刷新；资源指标继续使用 SSE。新刷新、变更操作或页面卸载会取消旧读取，并忽略被取代的响应。刷新失败保留上次成功数据并提供重试；首次加载、应用不存在和可重试失败都有明确状态。凭据、设置、Webhook 与历史接口独立降级，不阻止应用主体显示；配置能力不可用时禁止保存。

后台刷新保留编辑表单及其原 revision。远端 draft 改变时提示冲突，并提供会丢弃本地编辑的明确重新载入入口。保存使用表单原 revision，Deploy 使用刷新后的实际事实。确定的冲突会刷新事实，等待用户再次操作；部署结果未知时，刷新后重试仍保留原请求体和幂等 key。

## SSE 共同边界

events、logs 和 stats 都是 server-to-client 的 SSE，不提供 WebSocket、terminal、shell 或 exec。

StreamGate 当前限制：

| 范围 | 上限 |
| --- | ---: |
| 全局连接 | 24 |
| 单 session | 8 |
| events 全局 / 单 app | 16 / 4 |
| logs 全局 / 单 app | 8 / 2 |
| stats 全局 / 单 app | 8 / 2 |

建立流之前会重新验证 session、app catalog 和精确 full container ID ownership；响应 headers 发出前发现 Docker unavailable 或 ownership异常时返回稳定错误。15 秒 heartbeat重新验证 session，过期或 revoke-all 会关闭连接。

app deletion 先阻断新流并等待 subscriber、logs/stats producer 退出。tombstone前失败会回滚 stream generation，使仍注册的 app 可以再次订阅；commit后才永久封闭。

## Events

Docker events 只投影匹配 SoloDock ownership 的 allowlist字段。每进程 boot UUID 与单调 sequence构成 cursor，有限 ring支持同一进程内 replay；无法 replay 时发送 reset，而不是伪造连续历史。慢消费者超过有界 queue 会收到 `SLOW_CONSUMER` 并断开。

## Logs

logs 支持有限 tail/since cursor，不接受任意 Docker 参数。framer 先重组 logical line，再按 byte对 SoloDock 已知 secret做单遍有界脱敏，跨 Docker chunk 的 pattern仍能覆盖。

- 原始行超过 64 KiB 时整行省略；
-正常 message 上限 16 KiB；
-移除 NUL 和终端控制序列；
-输出只包含 stream、timestamp、message 等 allowlist字段。

控制面从未持有的应用自生成 secret 无法可靠识别，不在脱敏保证内。

## Stats

stats 只在有 subscriber 时创建 Docker producer，并只保留最新 sample，不累计无界历史。最后一个 subscriber 离开后取消 producer；独立 producer registry保证 deletion/shutdown 能 cancel并 join 所有 generation。

静态资源、SPA fallback 和安全 header 由 embedded asset handler提供；`/api/**` 和 `/hooks/**` 不进入 SPA fallback。公开 webhook 的独立 Host 与签名协议见 [Webhook](webhooks.md)。

## 存储清理

`POST /api/v1/system/storage-cleanup/preview` 接受 `{}`，返回绑定 session、有效期五分钟的确认 token 与精确 artifact plan。`POST /api/v1/system/storage-cleanup/apply` 只接受该 write-only token 和 `acknowledge_rollback_loss: true`，并要求 `Idempotency-Key`。两者都是 management authority mutation，受 exact Origin、CSRF、session、16 KiB body limit、no-store response 和标准安全错误 envelope 保护。

Apply 会取得 catalog 与按序的 application guard、重建 fresh facts；inventory 无效、过期、stale、busy 或不完整时都不会 rename。已确认的 partial result 要求重新 preview。无法确定的 5xx/transport 结果只能以完全相同的 body 与 key 查询；raw token 和 filesystem path 永远不会进入 ledger 或 response item。

### 容器安全策略选择

Draft 输入和响应增加可选 `security_profile: string | null`。省略/null 使用 Docker 默认策略；非空名称选择[运维文档](operations.md#按应用选择容器安全策略)中的预装策略对。该字段属于配置身份、Compose 预览及不可变 revision。名称无效时返回 `security_profile` 字段错误。客户端编辑现有 draft 时应保留该字段，除非有意清空。历史 schema 1–3 revision 仍可读取并采用 Docker 默认配置；向未签入该字段的历史 schema 注入安全策略值会被拒绝。

两类清理预览在部署恢复所需引用缺失时返回 `409 CLEANUP_RECOVERY_REFERENCE_MISSING`。标准错误 envelope 包含 request ID，对应脱敏日志包含应用和部署 ID；其他不完整清单仍使用 `CLEANUP_INVENTORY_INCOMPLETE`。被拒绝的预览不发放确认 token，也不执行清理。

## Docker 镜像清理

`POST /api/v1/system/image-cleanup/preview` 只接受 `{}`，返回 canonical image ID、manifest/platform、Docker 报告字节数、受保护数量，以及绑定 session、五分钟过期的 write-only 确认 token。`POST /api/v1/system/image-cleanup/apply` 要求 `Idempotency-Key`，且只接受 `confirmation_token`、预览内非空且排序去重的 `image_ids` 子集（最多 100 个）及 `acknowledge_image_removal: true`。两条 route 保持 management authority、session、exact Origin、CSRF、16 KiB body、安全错误和 no-store 边界。不接受 tag、path、prune option 或任意 Docker 参数。

Fresh facts 与预览不同会在 token consume 或任何 remove 前返回 `CLEANUP_PREVIEW_STALE`。发布前的 invalid/expired preview、app/Compose busy 和 inventory 不完整同样零副作用。Token consume、精确选择的 plan/items 和安全 audit 在一个 SQLite transaction 中发布。只有 exact HTTP 200 且 per-image 终态响应校验通过才确认完成。`completed_with_failures` 报告保留项并要求重新预览。transport/daemon/SQLite 结果未知时保留同 body/key；已发布操作不会因 busy 或其他 session 重试被错误终结为已知拒绝。

## 应用保留策略

`GET /api/v1/apps/{id}/retention` 返回 `enabled`、`keep_versions`、`revision` 及最近一轮的 `last_checked_at`、`last_status`、`last_error_code`。缺少策略时默认关闭、保留三版本、nil revision。同一路径 `PUT` 要求 `expected_revision`、`enabled`、`keep_versions`（1–100）及 `Idempotency-Key`，沿用 management session、exact Origin、CSRF、no-store 和 16 KiB body 边界。revision 过期返回 `409 RETENTION_REVISION_STALE`，应用忙返回 `409 APP_BUSY`。未知结果用相同 body/key 重试。策略、审计和精确成功重放响应原子提交后才唤醒后台清理，不等待或承诺删除成功。

轮次状态为 `pending`、`completed`、`partially_retained` 或 `blocked`；错误区分 `APP_BUSY`、`ARTIFACT_CLEANUP_BLOCKED` 和 `IMAGE_CLEANUP_INVENTORY_INCOMPLETE`。这些结果不修改部署状态。原手动预览、确认接口及其幂等语义继续保留。
