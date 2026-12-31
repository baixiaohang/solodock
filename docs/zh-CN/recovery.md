# SoloDock 恢复

> [English](../recovery.md)（权威版本） · 简体中文

本文只描述控制面与受管状态的恢复。事实来源和 publication 边界见 [架构](architecture.md)，active/pending/actual 与 deployment 终态见 [部署与回滚](deployments.md)。

## 离线恢复

只支持服务停止后的离线恢复。installer 把 `/usr/local/bin/solodock-restore` 保留为受管 symlink，其默认 validator binary 位于同一个不可变 package generation。用它校验 archive 旁的 SHA-256 文件，并且只解包到新的私有 staging directory：

```bash
sudo systemctl stop solodock.service
sudo /usr/local/bin/solodock-restore \
  --archive /secure/solodock-control-plane.tar \
  --checksum /secure/solodock-control-plane.tar.sha256 \
  --output /secure/solodock-restored
```

helper 会在解包前拒绝绝对路径、`..`、hard link、特殊文件和非预期顶层，并在任何 owner/mode 修改前校验解出的全部 link：config 必须是非 symlink 的普通文件，整个 staging 中唯一允许的 symlink 是 SoloDock 自有的 canonical `apps/<app UUID>/{active,pending} -> releases/<release UUID>`。在修改 owner/mode 前，generation-bound Rust validator 还会要求解出的 config 声明官方 `/var/lib/solodock` state 与 `/run/solodock` runtime 路径；来自自定义路径源码部署的 archive 必须显式迁移，不会被部分发布。Helper 会解析已安装的 `solodock` 系统账户，在不跟随 symlink 的前提下把整个私有 staging tree 映射到该精确 UID/GID，再以服务身份运行版本绑定的 validator。validator 会把 canonical managed leaf 的 legacy `0400`/`0600` 规范化为 `0444`，并严格复核 owner/mode、link boundary、HMAC、config revision，以及 staging 中仍按安装路径身份生成的 canonical Compose。archive 的 owner 字段不会被信任或保留；意外的 `0644` mode、symlink 或特殊文件不会被自动修复。发布会锚定到已检查的父目录身份，并采用原子 no-replace 操作。不要在线覆盖现有 state。将当前 `/var/lib/solodock` 原子改名为可恢复备份，再把验证后的完整 state/config 切入：目录与普通控制面文件分别保持 `0700/0600`，`files/{public,secret}` direct leaf 保持 `0444`，最后启动并检查 journal、`/healthz` 和认证 system health。

binary、config 和 state 必须来自兼容的一组备份。SQLite migration 是 forward-only；迁移后仅回滚 binary 不安全。

## 更新失败

`solodock-update` 默认跟随当前版本绑定 `INSTALL_MANIFEST` 记录的 channel，只有管理员显式传入 `--channel` 才换轨。它会在 apply 前验证 stable Release identity 或 main CI identity、provenance attestation、source commit、package version、完整 package identity 与 checksum。随后由已验证的新 binary 在停服务或备份前校验已安装 packaged layout 并输出配置的 loopback probe URL；custom path 或畸形输出会保持服务与 package 不变。preflight 失败不会改变已安装 package、服务或 state，并会清理临时下载；之后 stable 与 main 共用同一个 apply 路径。package/helper 或 channel identity 变化但 binary bytes 相同时，只安装这些资产并检查 health，不停服务也不调用 binary；binary 变化时则共用停止服务、离线备份、安装、启动、`/healthz` 与 `/favicon.svg` 路径。即使 GitHub 的 Latest Release 事实意外回退，已安装 stable manifest 也会阻止低于当前 SemVer 的自动降级。

新 binary 被调用前发生错误时，installer transaction 会把先前的 binary、helper、unit 与 manifest 作为同一个 package generation 一起恢复并验收，只有通过后 updater 才能重启旧服务。package-only 与停服更新都通过 failure injection 覆盖每个 staged asset 和公开 link commit point；独立的 rollback-operation injection 还覆盖 binary commit marker、一个 helper 与 unit。回滚不完整时会返回可区分状态，保留 generation 与 transaction 现场，并保持服务停止和给出人工恢复指引；必须先确认四个公开入口、unit 与 manifest 同属一个已验证 generation，且 `systemctl daemon-reload` 成功，才能启动服务。新 binary 一旦被调用，SQLite forward-only migration 可能已经执行，因此明确禁止自动 binary rollback。保留 updater 输出、journal、离线 `solodock-before-<version>-<timestamp>.tar` 备份及 checksum、当前 generation、`INSTALL_MANIFEST` 和失败安装现场；先诊断兼容性与 health 再选择恢复方案，不要只手工重指向一个公开 symlink 或编辑 manifest。manifest 记录 stable Release SemVer 或 main 的 `main-<commit SHA prefix>` label，generation path 还绑定完整 package identity。

## Bind 目录与恢复

启动和运行期盘点验证已存储的 bind 策略及受管制品完整性。外部 bind 目录缺失时，应用及其 release 仍会显示在目录中，仍参与清理盘点和凭据保护。`validate-restore` 还要求被引用的 bind source 是允许根下可访问的目录，路径各级均须无符号链接。验证备份前应恢复所引用的目录。

## 故障分类

- SQLite 丢失：filesystem 可重建 app/release 查询事实，但管理员、session、audit、deployment history 不会被伪造，需要重新 bootstrap。
- filesystem degraded：停止 mutation，保留旧 redactor patterns；核对 owner/mode、缺失 revision 或 symlink boundary 后重启。启动恢复只会把 canonical managed leaf 的已知 legacy `0400`/`0600` 改为 `0444`；运行期 projection scan 严格只读，其他漂移需要管理员在离线备份后修复。不要递归把所有 state file 改成 `0600`，也不要手工编辑 HMAC release。
- Docker drift：用 exact project/service/full container ID 检查 unmanaged、stale 或 multiple candidate。网络 expectation 必须从实际 container release ID 对应的 active/pending immutable config revision 读取，不能拿当前 draft 覆盖；`NETWORK_ATTACHMENT_MISMATCH` 检查 network name 集，`NETWORK_ALIAS_MISMATCH` 检查期望 alias 是否为实际有效 DNS names 的子集。先备份业务数据，再明确选择人工修复；禁止通配 cleanup、`docker compose down -v`、`docker volume rm`。
- bridge drift：以应用详情投影的版本化 bridge 为期望，不能按 slug 猜测新应用的 token。核对 network ownership、driver 和 `Options.com.docker.network.bridge.name`；SoloDock 对不一致资源 fail closed 且不会自动删除。
- platform network drift：`solodock-services` 必须是 internal `bridge`、host bridge `sd-services` 并带精确 platform labels。同名 unmanaged 或漂移资源不会被接管；停止受影响发布并由管理员确认资源来源后再恢复。
- deployment `interrupted`/`needs_attention`：依据 pending/active/actual exact facts从 detail 重试或人工回滚；未知 effect 不猜测性删除。
- credential tombstone：startup/background finalizer 只在 ledger 已证明精确成功时清理；未知 marker fail closed。
- finalizer proof 缺失：不要手工移除 application/credential tombstone 或 webhook revision。周期性 idempotency cleanup 会保留完整 filesystem artifact inventory 所引用的 proof；inventory 失败时零删除。proof 缺失或格式错误仍属于 fail-closed 恢复状态。
- poll suppression：修复应用/health 后用人工 Deploy 或发布新 digest/config；不要直接改 SQLite。
- webhook degraded：保持 endpoint fail closed，修复 `webhook.toml`、immutable secret revision 的 owner/mode/HMAC 后重启；不要手工编辑 secret metadata。SQLite 丢失会丢失 nonce history/wake operational state，但不会伪造 webhook audit。

恢复后先重建所有 immutable active/pending revision 引用但 daemon 中缺失的 external network；平台网络由首次 deployment 在精确 identity 预检下重建。再逐项验证 active digest、容器 full ID、health、端口、volume/bind/network canary、platform slug DNS 与 external alias。SoloDock 的 release 回滚不回滚数据库或持久化数据。

旧 naming/config/release schema 保持可读和可回滚：旧应用继续使用原 bridge 且不会自动加入平台网络。旧 Compose schema 仍先验证 release HMAC 和它签名覆盖的精确文件 hash，再按对应 schema 校验 canonical 文档；serializer 引号表示变化不会把合法旧 release 误判为损坏，也不会放宽内容或结构校验。不要手工向历史 artifact 注入新字段；reader 会忽略旧签名域之外的控制值。SQLite global settings 备份必须与 filesystem state 同一恢复点，否则 bind roots revision 可能与应用引用不一致并使恢复 fail closed。

日常安装、备份和 health 检查入口见 [运维](operations.md)；资源保留与删除语义见 [应用模型](application-model.md)。

重试已有 pending 的部署时，普通镜像拉取失败会保留 pending 与 active，并以原拉取错误记录 `needs_attention`。首次部署中断、尚无 active 时也适用：先前尝试可能已经创建候选容器。新发布且尚无容器副作用的候选在拉取失败后仍可清除 pending 并记为 failed。不能仅因最近一次尝试在 Compose 前失败就删除保留的 pending 引用。

## 已完成的应用注销

`app_unregistrations` 在终态 replay GC 后继续保存应用 ID、操作 ID、来源、完成时间和 finalization 状态。API 重试、启动与后台恢复共用精确证明 finalizer。注销记录写入失败时保留 tombstone；最终 unlink/sync 失败时记录保持 pending 并保护重放证明，恢复补齐屏障后才能解除清理保护。`validate-restore` 校验这些生命周期事实和 pending proof。完成记录不能绕过异常或重新出现的应用目录/tombstone。

启动可保留仍有精确成功响应证明、且应用已不存在的历史注销事实，不会根据目录缺失自行推断注销。旧版人工迁移若已没有删除证明，必须单独核验精确应用、历史迁移证据、运行/停止容器及未完成 artifact，并做有审计的处置。`operator_repair` 记录要求存在应用 ID 和操作/request ID 均匹配的 `app_unregistration_repair` 成功审计。不要删除部署历史、将 `needs_attention` 改成成功状态，或批量把缺失应用登记为已注销。

## 清理恢复

`.cleanup-trash/<operation UUID>` 保存已持久化计划的签名 marker 及原子移出的 artifact。不要手工删除、重命名或编辑。Startup/background finalizer 只有在 integrity marker、已存 plan/items 与精确终态证明全部一致（手动清理使用成功 idempotency response，自动清理使用绑定的策略授权及结果）时才删除 payload。payload 部分删除后 marker 仍保留；payload 完全移除并同步父目录后，marker 才转移到精确的同级 `<operation UUID>.retired.toml`，直到空 operation 目录也完成持久删除。退休开始前先在数据库持久化退休意图，即使最后一份 marker 已可见地 unlink，精确终态 proof 仍受保护。只有最后的父目录同步成功后才能清除退休意图和 pending 健康状态。恢复时 marker 缺失会重新同步；若崩溃使 marker 再次出现，则重新验证并完成退休。没有退休意图的任意缺 marker 或未知 trash 仍然 fail closed。

中断的 operation 仍使用原 request/key 重放。resume 在同一组 guard 内复核当前保护集合，只排除自身已验证的 reservation；新获得引用的 artifact 在原计划中标为保留。busy 或 session 不匹配的重试不能终结已经发布计划的 operation。此前已可见的 rename 必须重新同步两个父目录后才记录进度。完整或部分失败响应均从精确 durable item state 重建。backup/restore 降权为服务身份后校验 cleanup ledger 与签名 tombstone。

## 中断的镜像清理

镜像删除使用独立持久 plan，item 状态为 `planned`、`started`、`removed` 和 `retained`。手动操作必须显式重试原 request/key；自动保留操作使用策略授权在后台恢复；继续前服务端重新验证 plan、preview 绑定、item ledger、当前 artifact 恢复 inventory 和 Docker 引用。`started` item 的 exact ID 已不存在时，无须重复 remove 即可确认；新增引用或冲突的镜像保留。Remove 响应丢失、删除后 inspect 失败、item/response commit 失败在重新核验完成前仍是结果未知。

Pending/interrupted idempotency record 不过期。终态 item ledger 可超出普通 24 小时 terminal replay 保留期，但不能用新 key 授权再次删除。公共只读 operation validator 用于 runtime startup、`validate-restore` 及新的清理 inventory；它不初始化 Docker 连接或执行恢复副作用。Backup helper 在归档前验证 packaged config，而非此 ledger。未完成镜像操作计入现有 storage-cleanup health 状态。不要编辑记录绕过验证。中断的浏览器重试继续使用原认证 session，其他 session 不能接管已发布操作。

自动保留在启动和周期轮次恢复已发布的精确计划，不依赖浏览器 session。应用/策略快照及计划 hash 必须与 `automatic_cleanup_authorizations` 一致，结果记录与 durable item 状态一致后才能 finalize。关闭策略会停止新选择并保留 canonical 项；已经 detach 或 remove 的项仍完成精确记账。备份须将 SQLite 策略/授权表与 filesystem state 一并保留。镜像 inventory 错误使镜像阶段受阻并可重试，不回退成功部署。
