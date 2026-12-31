# SoloDock 部署与回滚

> [English](../deployments.md)（权威版本） · 简体中文

SoloDock 的 manual deploy、poll auto-deploy 和 rollback 共用唯一的 `DeploymentScheduler` 与 deployment engine。外部 webhook 只生成 durable Registry recheck wake，不形成第二条 Registry、Docker 或 Compose mutation 路径。

应用页只读取最近 20 条 deployment，每个 deployment 以一整行展示显示时区下的创建时间、status/phase、trigger、镜像或 digest 和错误码，并通过明确链接进入详情；移动端只允许单项内部换行，不会把两条历史并排。

`UNCONFIGURED` 应用没有 draft revision，不能进入 scheduler、poller、webhook 或 lifecycle Docker effect。第一次保存完整 draft 后才具备 deploy 条件。开始 PostgreSQL 快速部署前，管理员必须分别明确确认命名卷数据不会随 deployment rollback 回退，以及生成的密码已保存到 SoloDock 之外。这些确认只记录管理员的 acknowledgement；SoloDock 无法证明密码是否真的已保存在其他位置。修改或重新生成密码会清除“密码已保存”确认。

PostgreSQL 快速部署的“创建 configured app”和“调度 deployment”是两个独立幂等阶段；第二阶段失败或结果无法确认时会保留应用与 revision，并在详情页提供继续部署。生成的密码不会再次显示，数据资源不会被删除，整体操作也不会被伪装成已回滚。

## Registry credential

Registry credential 以 filesystem-first 方式保存在 `registry-credentials/<credential-id>/`：metadata 与 immutable secret revision 分离并受完整性校验。API 只返回 registry、username 和 revision 等 metadata，不回显 token。

向 OCI Bearer token service 发送已保存的 username 或 token 前，SoloDock 会把 challenge realm 绑定到该 credential 的 Registry origin。自建 Registry 必须使用相同 scheme、精确 host 和 effective port；任何 cross-origin realm 都会在请求发出前被拒绝。Docker Hub 只有一个内置例外，即精确的 `https://auth.docker.io/token`；相似 host、其他 path、port 或 scheme 均不受信任。

创建、轮换和删除都使用幂等 ledger 与 operation-owned artifact。删除先保留 exact tombstone，在成功响应持久化后由 API、background reconciler 或 startup finalizer 精确清理。任何 draft、active/pending 或历史 release 仍引用 credential 时，删除 fail closed。

pull 只在 `/run/solodock/docker-config/<deployment-id>/config.json` 创建 operation-scoped Docker config。该目录和本项目持有的 credential buffer在所有退出路径清理/zeroize；清理不确定时 deployment 进入需要处理的安全故障，不用原 pull 错误掩盖。

## 从 tag 到不可变 release

1. 严格解析并 canonicalize discovery reference、logical registry、repository 和 tag；
2. 按 OCI Distribution Bearer challenge 获取精确 `repository:<repo>:pull` scope；
3. 校验响应 media type、header/body digest、manifest/index descriptor 和本机 canonical platform；
4. 记录 source descriptor、index/manifest digest 和 OS/architecture/variant；
5. 只执行 digest-pinned pull；Docker adapter 先把原始 `ImageInspect` 投影为 effective observation，其中 descriptor 的缺失平台字段只能由同一响应的顶层平台补齐，再用 canonical repository digest、config/manifest image identity、有效 manifest descriptor 和顶层 platform 复核结果；
6. 在任何 Docker effect 前写入 immutable release、canonical Compose 并设置 `pending`。

tag 在 resolve 之后移动不会改变已经调度的 candidate。SoloDock 当前不验证 Cosign/Sigstore 签名，因此可信 Registry 或账户被攻陷仍属于供应链风险。

## 调度与状态

deployment ledger 的终态为：

- `succeeded`：candidate 已通过健康门禁并成为 active；
- `no_op`：目标 release 与 exact active/pending/actual facts 已收敛，无 Docker effect；
- `failed`：Docker effect 前或已经证明无未知副作用的确定性失败；
- `rolled_back`：candidate 正常失败后，旧 active 已重新 apply 并通过健康门禁；
- `needs_attention`：自动恢复也失败，或安全清理/事实不确定，需要管理员判断；
- `interrupted`：shutdown、timeout、unknown Compose/Docker effect 或现场 drift，系统不猜测结果。

非终态 deployment 为 `queued` 或 `running`，并通过 resolving、preparing、pulling、applying、verifying、committing、rolling-back 等 phase 提供可观测进度。phase 是 ledger 进度，不是允许外部调用者绕过 fresh facts 直接续跑的命令入口。

同一个 app 同时只能有一个 mutation；全局 Compose/deployment effect 也受限。schedule transaction 持久化稳定的 `202 Accepted` receipt、expected active/pending/actual facts、deployment、transition 和 audit。`202` 只表示任务已 durable 接受，不代表部署成功。

## Candidate apply 与 active commit

每条 Compose effect 路径在 durable effect marker 后重新读取并验证：

- current app metadata、active/pending link 和 immutable release；
- HMAC、config revision、digest image 和 canonical Compose；
- daemon 实际 data-root、volume/network ownership 和 bind identity；
- service discovery 启用时，平台网络的 exact internal/bridge/label identity；
- Compose project/service 下的全部 container candidate 与精确 predecessor。

最后一个 Docker await 完成后调用固定 Compose action。替换已有容器时，先使用 predecessor release 自己固定的停机宽限完成 stop，确认旧 writer 已退出后才启动 candidate；candidate 的新宽限只约束其后续关闭。若 candidate 尚未创建就失败，系统会先恢复已停止的 predecessor，再按确定性或不确定性结果收敛。unmanaged、stale、replacement、multiple candidate 或 resource drift 都不会进入 runner。

Compose 后的首次 observation 是 ownership claim boundary：唯一非 predecessor full container ID 与全套 canonical project/service/app/schema/candidate-release labels 足以证明 owned candidate，并立即把 exact ID 作为 `post_container_id` 写入 ledger；configured digest reference、config/manifest image identity、可用的 manifest descriptor、platform、status 和 health 属于后续 release validity。首次 marker 前，即使 Docker daemon/root 主体复制全部 canonical labels 重建容器，当前信任模型仍会 claim 该唯一容器；这种具备 daemon 控制权的行为不在 threat model 内，系统不提供 Compose effect 因果 attestation。

上述 `ImageInspect` 补全只属于 pull 后的 adapter normalization；candidate、health、no-op、failed apply 和 rollback 读取的 `ContainerInspect.ImageManifestDescriptor` 不使用顶层 fallback，继续要求 descriptor 自身的 digest 与 canonical platform 完整匹配。

`post_container_id` 持久化后，该 exact full ID 成为补偿、health、commit/rollback 的 SSOT。后续观察到不同 full ID 才定义为 uncertain replacement：保留 pending 与现场，进入 `interrupted` 或 `needs_attention`，禁止 stop/remove。这样 deterministic semantic mismatch 不会丢失安全补偿句柄，同时 marker 后 replacement 不会被猜测性清理。

candidate 达到 health policy 后才把 `active` 原子切向该 release，并清理对应 `pending`。active rename、pending unlink、parent fsync 和 desired-state publication由可重放 finalizer收敛；不能因后续 metadata 失败倒退已经可见的 active。

部署健康验证与自动回滚共享按策略计算的期限。Running 为启动保留 300 秒，再加完整的配置稳定窗口及 10 秒观察余量。自定义 HTTP 检查期限取 300 秒与“启动宽限期 + 重试次数 ×（间隔 + 超时）+ 10 秒余量”中的较大值；其他策略保留有界的 300 秒等待。每次 inspect 受剩余期限约束，并可取消。

提交 active 或自动回滚清除 pending 前，会再次核对通过健康验证的容器 ID、启动时间、重启次数与策略条件：Healthy 要求 Running 且 Healthy，Running/Disabled 要求 Running，Completed 要求 Exited 且退出码为零。已知候选异常进入补偿；身份或观察不确定时保留恢复事实。最终检查不会重新等待稳定窗口，也不保证容器未来始终健康。

## 失败恢复与回滚

确定性 candidate identity/apply/health 失败且现场被证明属于该 candidate 时，系统进入同一补偿路径：有旧 active 时先用 candidate release 的宽限停止失败 candidate，再自动恢复并重新验证旧 release；没有旧 active 时先按 candidate 宽限显式 stop，再执行精确 `rm --force` 并复核 container 已不存在。rollback 重新执行旧 release 所需的 digest pull、resource/bind/data-root/candidate preflight、fixed Compose action、post-observation 和健康门禁，而不是直接信任历史 YAML 或旧 container。

启动、部署、重启和回滚的目标都要求 bind 目录存在。历史 release 的 bind 目录不可用时，回滚操作不可用。Worker 会在写入 pending 或拉取镜像前核验目标 release。存在前驱容器时，也会核验该容器的实际 release。轮询无法核验 active 或 pending release 时，会记录 `blocked_attention` 并按正常间隔安排下次检查。手动及轮询部署也必须核验 release，才能判定为 no-op。

每次替换、补偿恢复与手工 rollback 都具有 stop-to-start bind guard。SoloDock 会先确认 exact predecessor 或 candidate writer 已退出，再 fresh 解析不可变 target release 的 bind source，检查 allowlist、symlink、device/inode 事实并盘点其他 live application，之后才执行下一次 Compose start-like action。无容器或容器已退出的应用即使缺少 bind 目录，也不会阻塞其他应用部署。其他未退出的容器若有缺失或不安全的 bind 目录，启动类操作会以 `BIND_INVENTORY_INCOMPLETE` 拒绝。路径变化或 read-write ancestor 冲突会让 deployment 保持 interrupted 或 needs-attention；任何 candidate 或 predecessor 都不能绕过失败的 guard 启动。

首次部署没有旧 active 时，失败清理只针对已经 claim 并写入 `post_container_id` 的 exact candidate；remove 结果和最终 absence 必须确认。任何 unknown effect、ownership collision，或 marker 后不同 full ID 的 replacement 都保留 pending/现场并标记 `interrupted` 或 `needs_attention`。

终态不变量是：`failed` 表示 candidate side effect 已被证明不存在，`rolled_back` 表示旧 active 已重新 apply 并通过 fresh identity/health verification；补偿执行或复核失败只能进入 `needs_attention`/`interrupted` 并保留 pending 与 exact recovery facts，不能伪装成已清理的终态。所有补偿和 rollback 都保留 volume、bind 内容与 network，不传 volume 删除参数。

人工 rollback 同样创建新的 deployment，并绑定 fresh active/pending/actual facts。回滚只恢复 release 镜像与生成配置，不回滚数据库 migration、volume 或 bind 内容。

## Registry polling

每个启用 auto-deploy 的 app 具有 generation；它覆盖 draft/source、credential revision、开关和 interval。单一 `PollCoordinator` 维护有界 due heap，Registry resolve 最多并发 2：

- busy app 不排队，留待后续轮询；
-相同 generation/target 的 queued/running deployment合并；
-相同 digest 且 active/pending/actual 与配置均收敛时记录 no-op；
-digest 未变但 draft config 变化时标记 `config_pending_manual`；
-失败 target 按 generation/target durable suppression；
-Registry/transient/credential 错误使用分类 deadline、jitter 和有界退避；
-source/generation 变化清空旧 ETag 和 observed target，不能跨 Registry 复用 validator；
-exact-owned interrupted pending/actual 可由后续 poll 创建新的 durable convergence attempt；unknown ownership 仍 fail closed。

开关关闭只阻止未来 poll，不取消已经 durable claim 的 deployment。

## Webhook recheck

签名 webhook只表示“配置的 tag 可能变化”。有效请求原子写入 nonce claim、audit 和 per-app wake sequence；coalesced sequence 唤醒上述 PollCoordinator，并继续遵守 auto-deploy disabled、backoff、busy、suppression、drift 和健康门禁。

Webhook secret revision 在被精确删除前始终是 recovery artifact。其创建 proof、operation temp，以及存在 stale revision 时由签名 metadata 指定的最新 configure/rotate/revoke transition proof，不参与普通 24 小时 replay cleanup。startup/background finalizer 只有在该 transition 是成功 response，且其中 configured 状态、metadata revision、secret revision 与当前签名 metadata 精确一致时，才可删除 stale revision。这也兼容旧 current revision 的创建 proof 在升级前已过期的实例；transition proof 缺失或不匹配时继续 fail closed。

协议、Host 隔离和 WAF 约束见 [Webhook](webhooks.md)。应用资源模型见 [应用模型](application-model.md)，人工处置见 [运维](operations.md) 和 [恢复](recovery.md)。

管理员确认或应用策略授权的存储清理可以移除旧 release，同时永久保留其 deployment 历史。该详情返回 `safe_release_id: null`、不提供 rollback action，并带有 `ROLLBACK_ARTIFACT_CLEANED` warning。持久化的 cleaned-release 记录会把这种明确清理与普通 release 缺失或损坏区分开；直接回滚请求也会被拒绝。

## Artifact 清理后的镜像

Artifact 阶段不删除 Docker 镜像；自动保留在 artifact finalize 后执行单独的镜像阶段。独立镜像预览从已验证 artifact plan 与 detached item ledger 推导来源，仅在 artifact finalize 完成后才允许作为候选。新增的保留 release 或 container 引用会阻止镜像删除。Image apply 先取得 catalog guard、按 UUID 顺序取得全部当前 app guard 和共享 Compose guard，再 fresh recheck。回滚与部署历史语义不变：未启用的应用额外保留三个回滚 release；已启用应用保留 active 及最近成功的不同 release，达到配置总数，并额外保护 pending/恢复引用；已明确清理的 artifact 即使镜像仍存在，也不能回滚。
