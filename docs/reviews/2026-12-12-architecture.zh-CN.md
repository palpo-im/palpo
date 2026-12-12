# Palpo 子项目架构审查与精简建议

2026-12-12 · `chris/ci-release-checks` · `b513b39a0` · Rust workspace 0.6.0

## 结论与优先级

**先修复可能重复发布、写错房间状态和丢失媒体的路径，再收敛重复实现。** 三件事可以独立落地。把普通消息接到已有的带事务标识的发布入口，把房间状态的“没有记录”和“读取失败”分开，把部署卷挂到实际存储根目录。优先级按后果、恢复难度和影响面排列。

| 顺序 | 发现 | 触发条件与后果 | 首个可独立验收的改动 |
|---|---|---|---|
| 1 | [S01](#s01) | 已发消息的回执写入失败或多实例并发，同一事务可能产出两个事件 | 两实例同一事务只看到一条时间线记录 |
| 2 | [S02](#s02) | 旧状态帧读取瞬时失败，新状态可能丢失父帧 | 已有房间读失败时不允许推进状态 |
| 3 | [P01](#p01) | 按默认配置重建容器，媒体对象可能随旧容器消失 | 重新创建服务后用原 MXC 地址读回相同内容 |
| 4 | [S03](#s03)、[D01](#d01)、[D02](#d02) | 一次业务操作拆成多次提交，中途失败留下半完成结果 | 统一发布、会话签发和设备撤销各自的事务边界 |
| 5 | [O01](#o01)、[O02](#o02) | 审批历史占满队列，长期失败的申请反复占用名额 | 5,000 个终态后继续受理，永久失败能收尾 |

**取舍。** 允许改变公开 Rust API、配置键、内部表结构、旧流程和实验性端点。保留的约束是目标协议行为、已有数据的完整性和可以验证的故障恢复语义。无兼容负担时优先删除旧入口，涉及持久数据的变更采用一次性迁移并核对结果。

**证据。** “实测”指本次执行得到的结果，“静态”指可追踪的源码、配置或依赖关系。下述故障窗口均按静态证据推演，未在生产或真实多节点环境制造故障。P1 表示可能影响持久正确性或持续可用性，P2 表示限制扩展、恢复或可验证性，P3 表示可独立清理的冗余。每条用主要维度归类，其他关联影响不重复计数。

**共 43 项，其中 8 项 P1、28 项 P2、7 项 P3。** 可先阅读[精简清单与落地顺序](#simplify)和[核验记录](#verification)。下方总表的编号可直接跳转到各项证据。

## 审查范围与维度

按 Cargo 元数据确认全部 7 个成员。另审查构建及部署、4 套桥接示例、测试与发布流程。审查沿入口、状态改变、失败恢复和测试取样，未逐行证明所有协议分支。规模按 Git 跟踪的 `.rs` 物理行统计，含测试、注释与未挂载文件。

| 子项目 | 文件 / 行 | A 语义与不变量 | B 职责与依赖 | C 资源与伸缩 | D 失败与恢复 | E 精简与验证 |
|---|---:|---|---|---|---|---|
| palpo / server | 373 / 156,786 | [S01](#s01)、[S02](#s02)、[S04](#s04) | [S06](#s06) | [S05](#s05) | [S03](#s03) | [S07](#s07) |
| palpo-data | 47 / 17,289 | [D01](#d01) | [D03](#d03) | [D04](#d04) | [D02](#d02) | [D05](#d05) |
| palpo-operations | 10 / 3,129 | [O02](#o02) | [O04](#o04) | [O01](#o01)、[O03](#o03) | [O05](#o05) | [O06](#o06) |
| palpo-core | 428 / 101,763 | [C01](#c01) | [C02](#c02)、[C03](#c03) | [C02](#c02) 的依赖成本 | — | [C04](#c04) |
| palpo-identifiers-validation | 18 / 645 | [I01](#i01)、[I02](#i02) | — | [I03](#i03) | — | [I04](#i04) |
| palpo-core-macros | 31 / 8,011 | [M02](#m02) | [M01](#m01) | — | [M03](#m03) | [M04](#m04) |
| palpo-server-macros | 7 / 765 | [G01](#g01) | [G02](#g02) | — | [G03](#g03) | [G04](#g04) |
| 构建、部署与示例 | — | [P02](#p02) | [P03](#p03) | [P04](#p04) | [P01](#p01) | [P05](#p05) |
| 测试与 CI | — | [T01](#t01) | [T02](#t02) | — | [T03](#t03) | [T04](#t04) |

A 检查成功结果的含义，B 检查谁有权决定该结果，C 检查工作量随数据规模如何增长，D 检查中断后怎样收敛，E 检查哪些机制能删、怎样证明删对了。破折号表示该维度未单列独立发现。

<a id="server"></a>

## 1. palpo / server

<a id="s01"></a>

### S01 · P1 · A · 普通消息的幂等检查和发布分离

**证据。** [server/routing/client/room/message.rs:398–447](../../crates/server/src/routing/client/room/message.rs#L398-L447) 先查回执，再调用普通追加，最后写回执。[server/room.rs:57–62](../../crates/server/src/room.rs#L57-L62) 的互斥表在进程内。[server/room/timeline.rs:1061–1076](../../crates/server/src/room/timeline.rs#L1061-L1076) 将事务参数传为 `None`，因而 [server/room/timeline.rs:1123–1168](../../crates/server/src/room/timeline.rs#L1123-L1168) 不执行锁内复查和已发布事件恢复。即使构造器已填写 `transaction_endpoint`，也不能启用这段逻辑。[data/room/transaction_id.rs:21–41](../../crates/data/src/room/transaction_id.rs#L21-L41) 单独插入回执。

**故障窗口。** 实例甲、乙都先查到空值。数据库锁能让两次追加串行，但乙取得锁后仍可再追加。单实例中，若首次发布后联邦入队或回执落库失败，再发同一 PUT 也会走到追加。[crates/data/migrations/2026-10-30-000014_client_transaction_scopes/up.sql:18–19](../../crates/data/migrations/2026-10-30-000014_client_transaction_scopes/up.sql#L18-L19) 的唯一索引只能约束回执行，无法撤回先前发布的事件。

**改法与验收。** 先复用撤回事件的调用方式 [server/routing/client/room/event.rs:395–410](../../crates/server/src/routing/client/room/event.rs#L395-L410)，移除路由层的先查后写。把用户、设备、房间、端点及事务号封装成一个有类型的键，派生内部元数据和回执。最终回执和事件同事务提交。借用 [server/routing/client/room/event.rs:860–894](../../crates/server/src/routing/client/room/event.rs#L860-L894) 的故障注入思路，测两个进程同键提交、回执失败后重试、同事务号不同端点。前两组应只有一个事件和相同返回 ID，第三组应互不干扰。

<a id="s02"></a>

### S02 · P1 · A · 读取旧状态失败可能产生无父帧的新状态

**证据。** [data/room.rs:1032–1055](../../crates/data/src/room.rs#L1032-L1055) 本已返回 `Result<Option<i64>>`。[server/room/state/frame.rs:156–160](../../crates/server/src/room/state/frame.rs#L156-L160) 将缺失转为错误，[server/room/state.rs:287–307](../../crates/server/src/room/state.rs#L287-L307) 又用 `.await.ok()` 抹掉全部错误。父帧为空时，状态事件仍可按 [server/room/state.rs:310–351](../../crates/server/src/room/state.rs#L310-L351) 构造只包含本次变更的增量。[server/room/state/diff.rs:193–205](../../crates/server/src/room/state/diff.rs#L193-L205) 将空父链保存为 `parent_id: None`。

**故障窗口。** 已有房间上，只有读取当前帧的那次查询超时，后续 SQL 恢复成功，就可能将单个状态字段当成新的根状态。非状态事件在第 353 行另有缺失检查，风险集中在状态事件。[server/room/state.rs:239–246](../../crates/server/src/room/state.rs#L239-L246) 也把查询失败与未命中混合处理。

**改法与验收。** 写路径保留 `Result<Option<_>>` 到业务分支，只在明确创建房间时允许没有父帧。快照缺失与数据库故障分别处理。用包含创建、成员、权限和名称的房间，令当前帧读取单次失败，断言返回错误且当前帧未变。重试只改名称，其他字段逐一比对。新建房间仍能创建首帧。

另一个需同时封住的分支是 [server/room/state.rs:91–103](../../crates/server/src/room/state.rs#L91-L103)。强制应用状态时，拆分事件或加载 PDU 失败会跳过该条，[server/room/state.rs:183–186](../../crates/server/src/room/state.rs#L183-L186) 仍可用未完整收集的成员变更推进帧。将缺少必要事件或查询失败作为整次操作的错误，测试中让一条成员事件读取失败，核对成员表与帧指针均未推进。

<a id="s03"></a>

### S03 · P1 · D · 发布之后的派生任务没有统一的恢复凭据

**证据。** [server/room/timeline.rs:409–424](../../crates/server/src/room/timeline.rs#L409-L424) 先更新事件图末端，[server/room/state.rs:528–551](../../crates/server/src/room/state.rs#L528-L551) 使用自己的事务。[server/room/timeline.rs:621–667](../../crates/server/src/room/timeline.rs#L621-L667) 再单独提交事件 JSON 和发布帧，随后写边、搜索和当前状态指针。写边失败只记日志，搜索失败则提前返回。推送和应用服务入队在 [server/room/timeline.rs:807–839](../../crates/server/src/room/timeline.rs#L807-L839)。外层 [server/room/timeline.rs:1210–1235](../../crates/server/src/room/timeline.rs#L1210-L1235) 的协调锁并不回滚这些独立提交。

**影响。** 追加失败可能已改变事件图，也可能已经对读者可见。已有事务恢复会找回事件 ID，且 [server/room/timeline.rs:1366–1374](../../crates/server/src/room/timeline.rs#L1366-L1374) 会重试参与服务器的联邦入队。该路径不会重新执行遗漏的搜索、推送和应用服务步骤。未确认其他维护流程能修复全部缺口。

**改法与验收。** 在一个短事务中更新图边、末端、事件可见性、当前帧和回执，同时持久化可异步完成的工作。复用现有出站队列表，按事件、任务类型、目的地去重。大房间可只落一条带不可变帧引用的分发任务，在后台展开收件人并保留投递时复查。分别在发布前、发布后、逐目的地入队中断，重启后核对图、当前帧、索引和每个收件人的逻辑任务。外部发送仍按可重试语义设计。

<a id="s04"></a>

### S04 · P2 · A · v5 列表排序与响应游标使用不同时间基准

[server/sync_v5.rs:1229–1248](../../crates/server/src/sync_v5.rs#L1229-L1248) 先捕获同步边界，[server/sync_v5.rs:112–135](../../crates/server/src/sync_v5.rs#L112-L135) 随后按各房间最大 `event_sn` 排序，查询没有发布上界，也没有要求已发布。[server/sync_v5.rs:1821–1835](../../crates/server/src/sync_v5.rs#L1821-L1835) 在每个列表中重新查询。边界之后的新写入可能改变当前页成员，两个重叠列表也可能看见不同顺序。

将本次已发布活动序号按房间一次批量读取，带同一同步上界，按活动与房间 ID 稳定排序。可参考 [server/routing/client/sync_v4.rs:203–213](../../crates/server/src/routing/client/sync_v4.rs#L203-L213) 对发布序号的约束，另保留邀请等特殊可见性规则。验收时在捕获游标后发布新事件，当前响应的两个重叠窗口都不应提前重排，下一响应再变化。

<a id="s05"></a>

### S05 · P2 · C · 连接缓存为判断是否变更而重复序列化

[server/sync_v5.rs:721–766](../../crates/server/src/sync_v5.rs#L721-L766) 与 [server/sync_v5.rs:771–830](../../crates/server/src/sync_v5.rs#L771-L830) 各自实现乐观写入和冲突重试。后一条路径对已有缓存先后转两次 JSON，连未变化时也克隆完整快照。有变化时 [server/sync_v5.rs:662–707](../../crates/server/src/sync_v5.rs#L662-L707) 再转一次 JSON 并写整行。重试耗尽后可以丢弃更新却仍返回闭包计算结果，调用方无法区分已持久化和仅计算成功。

合并写循环，变更函数显式返回变更范围和结果，按请求批量提交一次。区分可重算提示与必须持久化的确认信息。关键确认冲突耗尽应重试请求或重置连接。验收用 10、1,000 个房间比较空轮询的序列化次数、分配字节和 SQL 次数，空变更不序列化整份缓存，双实例冲突不得伪报持久化成功。

<a id="s06"></a>

### S06 · P2 · B · 嵌入实例没有持有其资源

[server/lib.rs:716–748](../../crates/server/src/lib.rs#L716-L748) 的 `MatrixServer` 只有空字段，配置和池分别由 [server/config.rs:80–93](../../crates/server/src/config.rs#L80-L93)、[data/lib.rs:37–40](../../crates/data/src/lib.rs#L37-L40) 全局持有。[server/lib.rs:845–880](../../crates/server/src/lib.rs#L845-L880) 既有受监督任务，也有直接启动的任务。这与现有嵌入文档的单实例限制一致，但使宿主无法在同一运行时独立卸载、重建实例，测试也依赖进程隔离。

让实例持有配置、数据库、对象存储和任务组。先把已存在的 `PreparedResources` 转成实例持有的资源，路由注入共享引用。CLI 独占信号处理，实例提供可等待的关闭操作。验收在同一 Tokio 运行时启动两套不同数据库和域名的实例，关闭一套后另一套仍能服务，前一套任务全部退出。

<a id="s07"></a>

### S07 · P2 · E · 两套滑动同步各自维护连接与确认逻辑

[crates/server/Cargo.toml:14](../../crates/server/Cargo.toml#L14) 的可选 v4 在 [server/routing/client/sync_v4.rs:58–111](../../crates/server/src/routing/client/sync_v4.rs#L58-L111) 使用进程内快照，[server/routing/client/sync_v4.rs:132–145](../../crates/server/src/routing/client/sync_v4.rs#L132-L145) 拒绝扩展。v5 的连接版本、过期、确认分别见 [server/sync_v5.rs:373–381](../../crates/server/src/sync_v5.rs#L373-L381)、[server/sync_v5.rs:593–618](../../crates/server/src/sync_v5.rs#L593-L618)、[server/sync_v5.rs:1009–1036](../../crates/server/src/sync_v5.rs#L1009-L1036)。增加房间可见性或分页规则时需兼顾两条管线。

无保留旧实验端点的要求时，先将 v4 独有的边界测试迁至共用房间选择逻辑，删除 v4 路由、专用缓存、DTO 和特性开关。需要保留的协议能力由单一选择器实现。验收检查能力声明和实际路由一致，邀请确认、丢响应重放、窗口变化与惰性成员测试继续通过。v3 仍承担独立的同步契约，保留其响应模型。

<a id="data"></a>

## 2. palpo-data

<a id="d01"></a>

### D01 · P1 · A · 一次登录拆成多次独立写入

[server/routing/client/session.rs:333–365](../../crates/server/src/routing/client/session.rs#L333-L365) 先设置或删除刷新凭据，再查询设备是否存在，随后更新凭据或新建设备。[data/user/device.rs:201–227](../../crates/data/src/user/device.rs#L201-L227) 用两次独立的 `db()` 写设备与访问凭据，新建时先传入空关联。最后 [server/routing/client/session.rs:378–389](../../crates/server/src/routing/client/session.rs#L378-L389) 再按用户和设备补写到期时间和关联。第二次写入失败可能留下空设备，并发登录也可能交错覆盖关联。

将这组命令下沉为单个 `issue_session` 事务，按用户和设备串行决定创建或更新，一次写入完整关联和到期时间。保留独立的纯元数据创建语义。验收覆盖同设备并发登录和每步写失败，事务失败后原会话状态不变，成功的访问凭据与对应刷新记录一致。

<a id="d02"></a>

### D02 · P1 · D · 同一设备删除业务有两种提交语义

[server/routing/client/device.rs:228–229](../../crates/server/src/routing/client/device.rs#L228-L229)、[server/routing/client/device.rs:281–285](../../crates/server/src/routing/client/device.rs#L281-L285) 对单设备和客户端批量请求走逐个删除。[server/user.rs:694–698](../../crates/server/src/user.rs#L694-L698) 在删除提交后再写变更标记、发送更新。[server/user/key.rs:891–920](../../crates/server/src/user/key.rs#L891-L920) 构造普通更新，[core/device.rs:73–81](../../crates/core/src/device.rs#L73-L81) 的 `deleted` 默认缺省。相反，管理批量路径 [server/user.rs:700–716](../../crates/server/src/user.rs#L700-L716) 使用 [data/user/device.rs:445–519](../../crates/data/src/user/device.rs#L445-L519)，在同一事务里删除、记录变更并保存带 `deleted=true` 的通知。

若第二台设备或首次通知失败，客户端可能看到部分撤销或已撤销却缺少通知。统一为按目标集合撤销，单设备传长度为一的集合。保留端点各自的权限检查，并明确只有密钥而无设备元数据时的处理。将队列唤醒视为提交后的提示。验收比较客户端、管理端和单设备登出的本地标记与联邦通知，强制第二条写入失败时整组回滚，丢失唤醒后扫描器可恢复。

<a id="d03"></a>

### D03 · P2 · B · 数据层决定 HTTP 和交互认证响应

[data/error.rs:95–166](../../crates/data/src/error.rs#L95-L166) 按 HTTP 方法解释 Diesel 错误、写 UIAA 响应并注册 OpenAPI。[server/error.rs:181–199](../../crates/server/src/error.rs#L181-L199)、[server/error.rs:234–265](../../crates/server/src/error.rs#L234-L265) 又维护一份相近映射。[data/user/key_backup.rs:57](../../crates/data/src/user/key_backup.rs#L57) 直接设置 HTTP 状态。相同数据库结果经不同转换路径可能得到不同的文案或分类，非 HTTP 消费者也必须依赖 Salvo。

让存储错误只表达缺失、冲突、过载、后端故障等事实，业务层决定缺失是否合理，统一由服务端生成响应。先迁移密钥备份，在两条原路径上对同类错误做表驱动测试，核对状态码、错误码和响应体，再删数据层的 `Writer`、OpenAPI 实现及直接 Salvo 依赖。

<a id="d04"></a>

### D04 · P2 · C · 批量撤销仍按房间和设备逐行往返

[data/user/device.rs:457–481](../../crates/data/src/user/device.rs#L457-L481) 对每个房间和用户全局项先查 ID、再删除、再插入。[data/user/device.rs:482–516](../../crates/data/src/user/device.rs#L482-L516) 在设备与远端服务器的双重循环里逐条执行入队。仅这一段的入队语句数就随设备数 × 目的地数增长，且位于写事务中。

按集合删除旧标记，批量插入新标记和出站记录，按参数上限分块。保持每个设备独立的流序号与同一事务。验收对 20 台设备、100 个目的地核对 2,000 条逻辑任务，SQL 往返次数随块数增长，并记录锁持有时间。先统一 D02，再优化唯一写路径。

<a id="d05"></a>

### D05 · P3 · E · 合并重复的状态字段获取和数据库配置

- [data/room.rs:976–1029](../../crates/data/src/room.rs#L976-L1029) 两次实现冲突时回读。返回整个字段的路径插入成功后还要再查一次。[server/room/state.rs:310–313](../../crates/server/src/room/state.rs#L310-L313) 只取 `.id`，但 [server/room/state/field.rs:121–131](../../crates/server/src/room/state/field.rs#L121-L131) 的整行路径还会预热缓存。需要预热时直接 `RETURNING` 整行并填充缓存，其他调用使用 ID 路径。验收新字段一次 SQL，竞争创建仍返回同一 ID。
- [server/config/db.rs:8–102](../../crates/server/src/config/db.rs#L8-L102) 与 [data/config.rs:20–71](../../crates/data/src/config.rs#L20-L71) 重复七个配置字段和默认值。[data/config.rs:1–12](../../crates/data/src/config.rs#L1-L12) 仍描述副本和离线模式，[data/lib.rs:39](../../crates/data/src/lib.rs#L39) 的副本池没有安装路径，实际只创建查询和协调两池，见 [data/lib.rs:66–111](../../crates/data/src/lib.rs#L66-L111)。合并为一份类型和默认值，环境覆盖留在入口。删除未使用副本池与旧说明。验收默认值、显式池预算及配置示例往返一致。

<a id="operations"></a>

## 3. palpo-operations

<a id="o01"></a>

### O01 · P1 · C · 历史总量成为永久拒收条件

[operations/accounts.rs:279–301](../../crates/operations/src/accounts.rs#L279-L301) 对新申请同时检查总行数 5,000 和非终态 200。[operations/accounts.rs:178–209](../../crates/operations/src/accounts.rs#L178-L209) 的结束与过期操作移除密码并保留申请。当前源码未找到终态归档或移出请求集合的路径。因此即使待处理为零，第 5,001 个不同申请仍返回 `429 account_queue_full`。这与瞬时限流不同，等待不会释放历史容量。

把活动队列与历史、审计分开。只按在途数控制受理，已完成请求保留有期限的最小回执及去重记录，审计单独按策略保留。验收预置 5,000 个终态后继续受理，200 个活跃时拒绝第 201 个，释放一个后可继续，重复 ID 在约定窗口内仍返回原结果。

<a id="o02"></a>

### O02 · P1 · A · 已批准申请缺乏失败终态

[operations/accounts.rs:193–209](../../crates/operations/src/accounts.rs#L193-L209) 只过期等待通知或决策的申请。[operations/accounts/worker.rs:399–409](../../crates/operations/src/accounts/worker.rs#L399-L409)、[operations/accounts/worker.rs:431–446](../../crates/operations/src/accounts/worker.rs#L431-L446) 可能因批准人资格变化或不支持的注册流程而失败。[operations/accounts/worker.rs:537–557](../../crates/operations/src/accounts/worker.rs#L537-L557) 只将两种名字错误转为终态，其他错误持续重试，退避上限 60 秒。长期失败仍占用户名和活跃名额，且未经过 `finish` 清理申请秘密。

用枚举明确等待审批、待执行、结果未知、需要人工处理和终态。资格变化停止当前执行，配置问题转阻塞，临时网络错误设重试预算。注册结果未知先按 [operations/accounts/worker.rs:365–398](../../crates/operations/src/accounts/worker.rs#L365-L398) 的既有核对逻辑确认再收尾。验收覆盖资格撤回、持续不支持的流程和注册成功但响应丢失，不重复创建账号，终态无密码，工作队列有界。

<a id="o03"></a>

### O03 · P2 · C · 后台网络往返阻塞本地状态查询

[operations/accounts/worker.rs:483–508](../../crates/operations/src/accounts/worker.rs#L483-L508) 在整轮处理期间持有 `app.mutation`，一轮可选 25 个申请，随后还读取房间消息，见 [operations/accounts/worker.rs:508–575](../../crates/operations/src/accounts/worker.rs#L508-L575)。[operations/accounts/api.rs:130–151](../../crates/operations/src/accounts/api.rs#L130-L151) 的状态查询和提交、[operations/accounts/api.rs:161–166](../../crates/operations/src/accounts/api.rs#L161-L166) 的管理读取都等待同一把锁。[operations/matrix.rs:50](../../crates/operations/src/matrix.rs#L50) 的 8 秒是单次请求超时，整轮可能包含多次请求。

在短事务内认领任务，释放锁后调用外部服务，按申请 ID、版本和预期状态条件提交结果。状态读取走只读查询，过期由定时任务或条件更新处理。验收用可控的模拟服务暂停一个注册请求，此时无关申请的回执查询仍应完成，同一申请不能被两个执行者重复认领。

<a id="o04"></a>

### O04 · P2 · B · SQLite 只存一份大 JSON，约束落在字符串下标上

[operations/store.rs:118–169](../../crates/operations/src/store.rs#L118-L169) 将全部状态放在 `id=1` 的文本列。[operations/accounts/worker.rs:524–557](../../crates/operations/src/accounts/worker.rs#L524-L557) 每处理一项至少有前后两次全量读取和一次重试状态事务。[operations/accounts/api.rs:179–198](../../crates/operations/src/accounts/api.rs#L179-L198) 管理列表也一次性收集全部历史。一次小修改的解析、复制和写入成本随总历史增长，且同步 SQLite 操作在异步任务中执行。

保留 SQLite，改为申请、审计、工作进度和服务绑定表。用状态约束、活跃用户名唯一约束及到期索引替代全表检查。将同步连接放到专用阻塞执行线程，列表按稳定游标分页。验收比较百条与万条历史下单条状态变更的读取行数、写入字节和请求延迟，核对迁移前后申请、审计、游标及回执总量。

<a id="o05"></a>

### O05 · P2 · D · 崩溃后锁文件残留，运行中就绪状态也可能陈旧

[operations/store.rs:11–20](../../crates/operations/src/store.rs#L11-L20)、[operations/store.rs:60–78](../../crates/operations/src/store.rs#L60-L78) 靠新建文件抢占所有权，只在析构时删除。异常终止后同一路径可持续报“使用中”。[operations/accounts/worker.rs:9–17](../../crates/operations/src/accounts/worker.rs#L9-L17) 定时任务忽略返回值，[operations/main.rs:55–58](../../crates/operations/src/main.rs#L55-L58) 只在 HTTP 结束后等待任务。[operations/accounts/api.rs:29–31](../../crates/operations/src/accounts/api.rs#L29-L31) 读取持久化的就绪布尔值。若任务在置位后异常退出，服务仍可能报告可受理。普通返回错误已有清除逻辑，见 [operations/accounts/worker.rs:489–495](../../crates/operations/src/accounts/worker.rs#L489-L495)。

单写者继续使用操作系统持有的排他锁，让进程退出自动释放。就绪由当前进程的任务存活和最近成功时间共同决定，超过阈值停止受理。验收同时打开第二实例应失败，异常终止旧实例后可重启，暂停或终止 worker 后就绪应在阈值内失效。进程存活探针仍独立。

<a id="o06"></a>

### O06 · P3 · E · 从常驻服务移除历史迁移和未接线通知代码

[operations/lib.rs:1–5](../../crates/operations/src/lib.rs#L1-L5) 未声明通知模块，[operations/notifications/room_api.rs:28–34](../../crates/operations/src/notifications/room_api.rs#L28-L34) 引用了当前 [operations/api.rs:30–41](../../crates/operations/src/api.rs#L30-L41) 不存在的通知状态。[operations/store.rs:108–117](../../crates/operations/src/store.rs#L108-L117) 为旧写入触发器注册连接函数，[operations/accounts/worker.rs:170–227](../../crates/operations/src/accounts/worker.rs#L170-L227) 在常规初始化路径维护历史房间升级。

先删未挂载文件。把旧库读取、旧触发器核验、历史通知重发清单放进一次性导入工具，导入完成后运行时只支持当前结构。禁止仅移除函数却继续打开依赖它的旧表。验收用已有历史夹具导入，核对待审批项与已发送消息的对应关系，第二次启动不再重发。

<a id="core"></a>

## 4. palpo-core

<a id="c01"></a>

### C01 · P2 · A · 同一用户 ID 由不同构造入口得到不同结论

[core/identifiers/user_id.rs:52–63](../../crates/core/src/identifiers/user_id.rs#L52-L63) 对完整字符串调用 `Self::parse`，对本地名先做字符检查，再拼接并调用未检查构造函数。[identifiers-validation/lib.rs:25–46](../../crates/identifiers-validation/src/lib.rs#L25-L46) 对整个 ID 的字节上限只在第一条路径生效。[core/identifiers/user_id.rs:80–98](../../crates/core/src/identifiers/user_id.rs#L80-L98) 的后续严格检查可能拒绝刚构造出的对象。

拼接后复用完整解析器，将未检查构造限制在已证明合法的内部转换。验收比较完整与分段输入，在拼接长度 254、255、256 字节和多字节本地名下得到相同结果。后续严格注册策略仍可独立拒绝历史格式。

<a id="c02"></a>

### C02 · P2 · B · 轻量标识符消费者被迫引入 PostgreSQL 栈

[operations/matrix.rs:3–25](../../crates/operations/src/matrix.rs#L3-L25)、[operations/accounts.rs:5](../../crates/operations/src/accounts.rs#L5) 只从 core 引用服务器名和用户 ID，但 [crates/core/Cargo.toml:129](../../crates/core/Cargo.toml#L129) 与 [crates/core/Cargo.toml:160](../../crates/core/Cargo.toml#L160) 将 Diesel 和 Salvo 设为普通依赖。**实测** `cargo tree --locked --offline -p palpo-operations -i pq-sys` 得到 `operations → core → diesel → pq-sys`。这是编译依赖，不代表审批服务需要连接 PostgreSQL。

先让标识符类型和校验共享一个轻量入口，审批服务仅依赖它。SQL 映射由数据层本地包装类型实现，HTTP/OpenAPI 由边界 DTO 实现，避免给外部类型直接实现外部 trait。类型抽离与 M01 同步。验收审批服务依赖树不含 `pq-sys`，标识符序列化与字面量测试仍通过。无需为此先搬走所有协议类型。

<a id="c03"></a>

### C03 · P2 · B · 协议模型公开了具体同步算法的工作状态

[core/client/sync_events/v5.rs:32–63](../../crates/core/src/client/sync_events/v5.rs#L32-L63) 的 `SyncInfo`、`KnownRooms`、`TodoRoom(s)` 包含内部序号、待计算集合和房间选择策略。实际组装在 [server/sync_v5.rs:1422–1433](../../crates/server/src/sync_v5.rs#L1422-L1433)，消费在 [server/sync_v5.rs:1806–1835](../../crates/server/src/sync_v5.rs#L1806-L1835)。更换选择算法需要修改共享协议包。

将工作状态移入服务端同步模块。core 只保留线上请求、响应、值对象和不依赖存储的规则。验收复制既有 JSON 用例比较序列化结果，调整房间计划字段只触及服务端。

<a id="c04"></a>

### C04 · P3 · E · 功能开关和已退出编译的旧实现仍占公共表面

Cargo 元数据列出 core 的 88 个 feature。核对仓库 Rust 源码，[crates/core/Cargo.toml:16](../../crates/core/Cargo.toml#L16)、[crates/core/Cargo.toml:41–53](../../crates/core/Cargo.toml#L41-L53)、[crates/core/Cargo.toml:116](../../crates/core/Cargo.toml#L116) 的 `html-matrix`、`unstable-msc2965`、`unstable-msc3061`、`unstable-msc3266`、`unstable-pdu` 都是空依赖列表，且未找到 Rust 源码引用。[crates/server/Cargo.toml:100–163](../../crates/server/Cargo.toml#L100-L163) 仍显式启用这五个开关。[core/lib.rs:39](../../crates/core/src/lib.rs#L39) 和 [core/events.rs:152](../../crates/core/src/events.rs#L152) 注释掉的模块另保留了 1,193 行源码。

删除这五个空开关及调用端声明，清理两个未挂载文件和 [core/error.rs:287](../../crates/core/src/error.rs#L287) 的旧文档引用。仅用于转发依赖或组合其他开关的 feature 应另行判断。验收比较删除前后的活跃依赖、默认及完整构建和事件 JSON 样例。

<a id="identifiers"></a>

## 5. palpo-identifiers-validation

以下实测使用工作区测试构建产生的校验库，以独立 Rust 程序直接调用公开函数。判据来自仓库内的类型契约和相邻实现，没有将探针结果外推为外部协议合规结论。

| 本次默认构建的输入 | 实际结果 | 对照 |
|---|---|---|
| `user_id::validate("@a\0b:example.org")` | `Ok(())` | 同一本地名传给 `localpart_is_backwards_compatible` 返回 `InvalidCharacters` |
| 256 个 ASCII 字母组成的主机名 | `Ok(())` | 源码注释的主机上限是 255 字节 |
| `x:000001`、`x:+80` | 均为 `Ok(())` | 数值可解析与字符形式符合约束是两件事 |
| `$` 后接 256 个 x | `Ok(())` | 末尾再接 `:x` 返回 `MaximumLengthExceeded` |

<a id="i01"></a>

### I01 · P2 · A · 两个历史用户 ID 判定器不一致

[identifiers-validation/lib.rs:63–75](../../crates/identifiers-validation/src/lib.rs#L63-L75) 明确拒绝 NUL，[identifiers-validation/user_id.rs:20–46](../../crates/identifiers-validation/src/user_id.rs#L20-L46) 实际只拒绝冒号。[core/identifiers/user_id.rs:115–118](../../crates/core/src/identifiers/user_id.rs#L115-L118) 的历史校验又复用后者。让一个函数返回“严格、历史、无效”三类结果，完整解析、历史检查与宏共享它。验收对同一组本地名跑所有入口，NUL 一律拒绝，历史格式仍可与严格格式区分。

<a id="i02"></a>

### I02 · P2 · A · 总长检查无法代替主机和端口各自的语法

[identifiers-validation/server_name.rs:6–51](../../crates/identifiers-validation/src/server_name.rs#L6-L51) 只限制整个字符串为 261 字节，端口交给 `u16` 解析。[identifiers-validation/server_name.rs:60–68](../../crates/identifiers-validation/src/server_name.rs#L60-L68) 的超长主机用例加了五位端口，命中的是总长限制。分别检查主机长度，要求端口由 1 至 5 个 ASCII 数字组成，再检查数值范围。验收交叉测试 255/256 字节主机与无端口、1 位、5 位、6 位和带符号端口，保留带括号 IPv6 路径。

<a id="i03"></a>

### I03 · P2 · C · 无冒号事件 ID 绕过统一长度预算

[identifiers-validation/event_id.rs:3–11](../../crates/identifiers-validation/src/event_id.rs#L3-L11) 有冒号时调用通用检查，无冒号只校验前缀。[identifiers-validation/lib.rs:25–39](../../crates/identifiers-validation/src/lib.rs#L25-L39) 定义的长度预算因此取决于字符串形态。先执行统一前缀和字节上限检查，再按形态处理后缀。若目标格式确有不同上限，则为该类型显式命名并测试。验收两种格式分别构造总长度恰为 255 和 256 的样本。

<a id="i04"></a>

### I04 · P3 · E · 声明的兼容开关没有对应分支

[crates/identifiers-validation/Cargo.toml:19–24](../../crates/identifiers-validation/Cargo.toml#L19-L24) 声明 `compat-key-id` 和 `compat-user-id`，[identifiers-validation/key_id.rs:3–9](../../crates/identifiers-validation/src/key_id.rs#L3-L9) 始终校验后缀，[identifiers-validation/user_id.rs:28–40](../../crates/identifiers-validation/src/user_id.rs#L28-L40) 的条件编译已注释。删除两项空开关和停用的旧分支。实际生效的任意长度开关也应先明确目标边界，再决定移除。验收用一份正反例表驱动默认构建与保留特性，功能清单不再暗示不存在的模式。

<a id="core-macros"></a>

## 6. palpo-core-macros

<a id="m01"></a>

### M01 · P2 · B · 标识符派生宏隐式要求数据库与 Web 框架

[core-macros/identifiers/id_dst.rs:494–501](../../crates/core-macros/src/identifiers/id_dst.rs#L494-L501)、[core-macros/identifiers/id_dst.rs:683–705](../../crates/core-macros/src/identifiers/id_dst.rs#L683-L705)、[core-macros/identifiers/id_dst.rs:820–835](../../crates/core-macros/src/identifiers/id_dst.rs#L820-L835) 直接生成 `diesel::`、`salvo::` 路径。[core-macros/util.rs:9–31](../../crates/core-macros/src/util.rs#L9-L31) 对 Serde 已有统一路径解析，两种框架仍要求调用方可按固定名字解析。仅新增一个标识符也会受两套适配 API 影响。

让基础派生只生成字符串、所有权、校验及序列化实现。把数据库和接口模式代码移到使用方的本地类型或显式适配派生中。用不声明 Diesel、Salvo 的最小消费 crate 编译一个标识符，再独立跑数据库往返和 OpenAPI 快照测试。

<a id="m02"></a>

### M02 · P2 · A · 事件类型转 Rust 名称混用了字符与字节

[core-macros/util.rs:48–66](../../crates/core-macros/src/util.rs#L48-L66) 按点和下划线分段，取首字符时 `unwrap`，其余部分按字节位置 1 切片。空段没有首字符，多字节首字符的第一个字节之后也不一定可切。[core-macros/events/common.rs:400–415](../../crates/core-macros/src/events/common.rs#L400-L415) 又用 `expect` 假定稳定前缀足以保证转换成功。

明确允许的事件名语法。对空段或无法映射的名称返回带原始 span 的 `syn::Error`，允许 Unicode 时用字符迭代器的剩余切片。验收连续分隔符、多字节开头、通配符和正常名称，非法输入得到可定位的编译错误，不出现宏 panic。

<a id="m03"></a>

### M03 · P2 · D · 字面量宏丢掉校验原因，又在运行时解包

[core-macros/identifiers/constructor.rs:38–63](../../crates/core-macros/src/identifiers/constructor.rs#L38-L63) 先用 `assert!(...is_ok())`，再生成 `TryFrom(...).unwrap()`。[core-macros/lib.rs:488–556](../../crates/core-macros/src/lib.rs#L488-L556) 的多种字面量共用该实现。当前错误只说类型无效，调用者看不到具体失败原因。两阶段使用不同配置时也缺少一致性保证。

返回 `syn::Result<TokenStream>` 并保留原错误与字面量位置。保持安全构造，先消除配置差异，再评估是否值得去掉第二次检查。验收用编译成功和编译失败样例分别覆盖主机名、用户 ID 和事件 ID，断言错误位置与分类，以及宏和运行时解析的一致性。

<a id="m04"></a>

### M04 · P3 · E · 所有权策略文档与实际生成代码相反

[core-macros/lib.rs:441–447](../../crates/core-macros/src/lib.rs#L441-L447) 和 [core-macros/identifiers/id_dst.rs:489–513](../../crates/core-macros/src/identifiers/id_dst.rs#L489-L513) 仍说明默认 Box、可选 Arc，实际字段和 `to_owned` 固定使用 Arc。选择现有 Arc 实现，删掉注释中的配置分支和失效调优说明，保留真实需要的 Box 转换接口。验收覆盖克隆、借用与转换，生成文档不再提示无效开关。

<a id="server-macros"></a>

## 7. palpo-server-macros

<a id="g01"></a>

### G01 · P2 · A · 构建信息读取了已不存在的工作区成员

[server/info/cargo.rs:17–32](../../crates/server/src/info/cargo.rs#L17-L32) 读取 7 个成员清单，只有 `core` 与实际目录相符。`macros/database/service/admin/router/main` 都不是当前成员目录。[server-macros/cargo.rs:10–19](../../crates/server-macros/src/cargo.rs#L10-L19)、[server-macros/cargo.rs:25–48](../../crates/server-macros/src/cargo.rs#L25-L48) 通过宏包目录向上推算路径，读取错误会变成空串。[server/info/cargo.rs:62–83](../../crates/server/src/info/cargo.rs#L62-L83) 据此汇总功能，无法完整反映当前成员，例如 server 的 `sync-v4`。这是“可用功能”信息，与当前二进制已启用的功能不同。

优先删除全工作区运行时清单解析，仅展示当前二进制版本和启用功能。如确需完整目录，在发布任务从 Cargo 元数据生成一次并做集合比对。验收新增或重命名成员无需修改七处常量，缺清单不能静默变成空数据。

<a id="g02"></a>

### G02 · P2 · B · 普通编译同时修改配置示例，示例键名已漂移

[server-macros/utils.rs:37–59](../../crates/server-macros/src/utils.rs#L37-L59) 猜测 rustc 参数判断构建种类，[server-macros/config.rs:25–28](../../crates/server-macros/src/config.rs#L25-L28)、[server-macros/config.rs:59–84](../../crates/server-macros/src/config.rs#L59-L84) 由不同宏调用截断或追加同一文件，顺序依赖展开过程。[server/config/http_client.rs:5](../../crates/server/src/config/http_client.rs#L5) 生成 `[client]`，[palpo-example.toml:933–941](../../palpo-example.toml#L933-L941) 也如此，实际反序列化字段却是 [server/config/server.rs:841–843](../../crates/server/src/config/server.rs#L841-L843) 的 `http_client`。照抄这个节无法设置预期字段。

普通编译只生成描述信息。用显式命令按照实际序列化名称排序、一次性写示例，类型默认值与文档来自同一描述。验收连续生成两次逐字节一致，启用示例的一个非默认超时后通过真实配置加载器验证字段值，并对未知键报错。

<a id="g03"></a>

### G03 · P2 · D · 发布版本会受 Git 标签形态和构建目录影响

[server-macros/git.rs:7–27](../../crates/server-macros/src/git.rs#L7-L27) 去掉 `v` 后直接按最后一个连字符截断。精确预发布标签 `v1.2.3-rc1` 会变为 `1.2.3`。[server-macros/git.rs:58–71](../../crates/server-macros/src/git.rs#L58-L71) 未检查进程退出状态，[server/info/version.rs:36–58](../../crates/server/src/info/version.rs#L36-L58) 又根据连字符决定版本细节。Docker 构建仅拷贝清单和源码，见 [build/docker/Dockerfile.palpo:8–13](../../build/docker/Dockerfile.palpo#L8-L13)，不能假设存在 Git 历史。

始终以包版本作语义版本，提交 SHA 与构建说明作为单独字段由 CI 注入。删掉对 `git describe` 的字符串猜测。验收普通标签、预发布标签、浅克隆和无 Git 构建的语义版本一致，缺失提交信息时明确标为未知。

<a id="g04"></a>

### G04 · P3 · E · 管理命令宏把字段类型当作匹配变量

[server-macros/admin.rs:50–61](../../crates/server-macros/src/admin.rs#L50-L61) 只取第一个匿名字段，生成的模式和调用实参都插入字段本身。零字段会报错，多字段、模块限定类型或泛型类型则可能产生与真实约束无关的 Rust 编译错误。这里是扩展命令时的风险，未观察到已有命令因此失效。

显式要求恰好一个匿名字段，固定绑定为 `payload`，调用对应模块的 `process(payload, context)`。验收单元、具名和限定路径元组变体能展开，多字段在变体上给出清晰错误。再核验并删除 [crates/server-macros/Cargo.toml:18–24](../../crates/server-macros/Cargo.toml#L18-L24) 中源码未直接使用的标识符校验、proc-macro-crate、serde、toml 依赖，单独构建验证，避免依赖工作区特性合并。

<a id="deploy"></a>

## 8. 构建、部署与四套桥接示例

<a id="p01"></a>

### P01 · P1 · D · 部署卷与默认媒体根目录不重合

**静态路径核对。** [server/config/server.rs:788–790](../../crates/server/src/config/server.rs#L788-L790) 使用 [server/config/storage.rs:74–84](../../crates/server/src/config/storage.rs#L74-L84) 的默认 `./space`，[server/storage.rs:110–113](../../crates/server/src/storage.rs#L110-L113) 直接把它交给文件后端，[server/storage.rs:155–163](../../crates/server/src/storage.rs#L155-L163) 在该根下构造 `media/…` 键。镜像工作目录是 [build/docker/Dockerfile.palpo:17](../../build/docker/Dockerfile.palpo#L17) 的 `/var/palpo`。随附 [deploy/docker/palpo.toml:41–55](../../deploy/docker/palpo.toml#L41-L55) 和 Telegram 的 TOML 均未指定存储根，默认对象路径落在 `/var/palpo/space/media/…`。

| 入口 | 实际挂载目标 | 覆盖默认对象路径 |
|---|---|---|
| [deploy/docker/compose.yml:28–32](../../deploy/docker/compose.yml#L28-L32) | `/var/palpo/media` | 否 |
| [deploy/docker/compose.for-traefik.yml:8–11](../../deploy/docker/compose.for-traefik.yml#L8-L11) | `/var/palpo/media` | 否 |
| [deploy/docker/compose.with-caddy.yml:43–48](../../deploy/docker/compose.with-caddy.yml#L43-L48) | `/var/lib/palpo` | 否 |
| [deploy/docker/compose.with-traefik.yml:26–33](../../deploy/docker/compose.with-traefik.yml#L26-L33) | `/var/lib/palpo` | 否 |
| [examples/with-telegram/compose.yml:25–28](../../examples/with-telegram/compose.yml#L25-L28) | `/var/palpo/media` | 否 |

**改法与验收。** 统一显式配置 `[storage]`、`backend = "fs"`、`root = "/var/palpo/space"`，将持久卷挂到这一根目录并校验运行用户可写。重建旧容器之前先核对并导出实际媒体目录，抽样核对对象与数据库引用。验收上传原图并生成缩略图，重建 Palpo 容器后按原地址比对两份内容哈希。单纯重启同一个容器不能证明持久化。

<a id="p02"></a>

### P02 · P2 · A · 代理与健康探针各自硬编码端口

[deploy/docker/compose.override.yml:13](../../deploy/docker/compose.override.yml#L13) 给 Traefik 指定 6167，[deploy/docker/palpo.toml:41–43](../../deploy/docker/palpo.toml#L41-L43) 配置 8008。另一个方向，[examples/with-telegram/palpo.toml:12–13](../../examples/with-telegram/palpo.toml#L12-L13) 监听 6006，继承的 [build/docker/Dockerfile.palpo:37–38](../../build/docker/Dockerfile.palpo#L37-L38) 探针却访问 8008。前者可能导致代理无法连通，后者可能在服务可用时仍报告不健康。

统一容器内部 8008，外部端口只通过映射改变。同步调整桥接端内部地址和对外发现地址，保留两者各自的语义。验收分别从容器内、代理和桥接容器发请求，确认服务发现、健康与实际访问一致。

<a id="p03"></a>

### P03 · P2 · B · 同一服务在多个 Compose 中复制整套定义

[deploy/docker/compose.yml:1–35](../../deploy/docker/compose.yml#L1-L35)、[deploy/docker/compose.with-caddy.yml:22–53](../../deploy/docker/compose.with-caddy.yml#L22-L53)、[deploy/docker/compose.with-traefik.yml:3–36](../../deploy/docker/compose.with-traefik.yml#L3-L36) 重复定义数据库与 Palpo。基础部署和 Traefik 明确等待数据库健康，Caddy 版本未声明同一依赖。媒体挂载也已分叉。

保留一个定义存储、数据库、健康检查和启动顺序的基础文件。Caddy 和 Traefik 只追加网络、证书、代理规则，合并两个 Traefik 入口中相同的职责。验收渲染每种组合，自动比较服务端口、挂载点、数据库主机和启动条件，允许差异限定为代理相关字段。

<a id="p04"></a>

### P04 · P3 · C · 单服务镜像构建整个工作区

[Cargo.toml:1–3](../../Cargo.toml#L1-L3) 是虚拟工作区，[build/docker/Dockerfile.palpo:8–19](../../build/docker/Dockerfile.palpo#L8-L19) 执行无包选择的 release 构建，最终只复制 `palpo`。在当前清单下独立审批二进制也成为构建目标。镜像产物不需要为其编译 SQLite 等独有依赖。

改为 `cargo build --locked --release -p palpo --bin palpo`。审批服务独立打包。验收检查构建目标清单、冷构建时间和镜像入口。保留工作区级 CI 测试，不能用缩小镜像目标来替代全项目检测。

<a id="p05"></a>

### P05 · P2 · E · 钉钉、飞书与 Discord 示例从空目录无法直接按文档启动

[examples/with-dingtalk/README.md:60–64](../../examples/with-dingtalk/README.md#L60-L64)、[examples/with-feishu/README.md:60–64](../../examples/with-feishu/README.md#L60-L64) 与 [examples/with-discord/README.md:41–48](../../examples/with-discord/README.md#L41-L48) 都要求编辑 `data/config.yaml`。受跟踪的模板位于各自根目录 `config.example.yaml`，Compose 挂载 `./data`。三份文档分别在第 94、94、66 行建议从项目根执行 `cargo run`，未选择两个二进制之一，也没有指定示例配置。示例 [examples/with-discord/palpo.toml:8–13](../../examples/with-discord/palpo.toml#L8-L13) 又使用相对注册目录。

共享一份启动说明，先从模板生成本地配置且不覆盖已有文件，再进入示例目录执行 `cargo run -p palpo --bin palpo -- -c palpo.toml`，明确数据库前置条件。各桥只维护自己的必填参数、回调和注册文件。验收从全新检出验证模板、注册目录、内外地址与配置加载。Telegram 保留容器编排路径，按 P01、P02 单独验收。

<a id="ci"></a>

## 9. 测试与 CI

<a id="t01"></a>

### T01 · P2 · A · 本地 Complement 脚本可能把测试失败报告为成功

[tests/complement.sh:34–36](../../tests/complement.sh#L34-L36) 关闭 `pipefail`，[tests/complement.sh:63–76](../../tests/complement.sh#L63-L76) 将 `go test` 结果管给 `tee`，随后恢复选项但没有读取原始退出码。若日志写入与后处理成功，调用方可能拿到成功退出状态，原始 JSONL 也被删除。CI 在 [.github/workflows/complement.yml:208–224](../../.github/workflows/complement.yml#L208-L224) 已分别保存测试与日志进程状态。

抽出共同运行器，保留原始日志、测试退出码和最终判定。默认失败应非零退出，允许基线差异时显式调用同一判定脚本。用返回非零的本地测试替身以及写日志失败两种情形验收，二者均不得静默通过。

<a id="t02"></a>

### T02 · P2 · B · 相同的外部测试准备流程分散在三个入口

[.github/workflows/complement.yml:175–185](../../.github/workflows/complement.yml#L175-L185) 与 [.github/workflows/complement.yml:313–322](../../.github/workflows/complement.yml#L313-L322) 重复维护五个补丁的检查和应用顺序。本地 [tests/complement.sh:6–13](../../tests/complement.sh#L6-L13) 接收调用者提供的源码目录，没有同等的版本和补丁核对。本地结果与 CI 结果缺少共同的输入证明。

以单份清单记录上游版本、补丁顺序、覆盖文件和摘要，按测试套件明确选择子集。共用准备脚本，记录原始版本及最终内容摘要。验收相同套件在本地和 CI 的准备结果一致，补丁遗漏或顺序错误时测试开始前失败。

<a id="t03"></a>

### T03 · P2 · D · Windows 发布脚本测试没有可靠隔离真实 CLI

**实测。** [.github/scripts/test_check_publish_ref.py:17–40](../../.github/scripts/test_check_publish_ref.py#L17-L40) 在临时目录生成无扩展名的 `gh` 脚本并前置 PATH。[.github/scripts/check-publish-ref.py:28–42](../../.github/scripts/check-publish-ref.py#L28-L42) 通过命令名调用。此 Windows 环境存在 `gh.EXE`，原生执行 9 个测试方法，unittest 报 5 个失败记录，含子测试，错误为分支查询失败。仅在临时测试进程内改为用 Python 显式执行同一模拟脚本后，9 项全部通过。没有改动仓库代码，也不能据此断言 Linux 发布失败。

将分支查询封装为可注入函数，单元测试直接传入模拟实现。仅保留一个进程级测试，使用平台可执行的夹具并断言调用记录，拒绝测试回退到系统 CLI。验收 Windows、Linux 离线均通过，异常响应和命令失败仍关闭发布。

<a id="t04"></a>

### T04 · P2 · E · 被忽略的数据库测试依赖长名单手动接线

[.github/workflows/quality-control.yml:133–147](../../.github/workflows/quality-control.yml#L133-L147) 通过 `database_` 过滤，[.github/workflows/quality-control.yml:178–334](../../.github/workflows/quality-control.yml#L178-L334) 又显式维护大量独立测试。[server/media.rs:483–488](../../crates/server/src/media.rs#L483-L488)、[server/media.rs:573–574](../../crates/server/src/media.rs#L573-L574)、[server/media.rs:689–694](../../crates/server/src/media.rs#L689-L694)、[server/media.rs:802–803](../../crates/server/src/media.rs#L802-L803) 有四项标记忽略的缩略图和删除恢复测试。它们名称不含 `database_`，在当前质量工作流中也未找到直接覆盖这些名称或这两个模块的过滤器。工作流静态检查不能排除其他外部系统另行运行。

对默认与完整特性分别导出 `--list --ignored`，按共享数据库、独立数据库、外部服务和显式豁免分组。CI 对未分组项、失效选择器、零测试运行报错。先补入这四项。验收新增一个临时忽略测试时，未登记即失败，登记后可定位到独立测试结果。

<a id="simplify"></a>

## 10. 精简清单与落地顺序

### 第一批可单独审阅的删除候选

下表按当前源码的模块声明、路径引用和工作区目标筛选。合计 **11 个文件、1,870 行**。这些是源码维护面积，不代表运行性能收益。建议删除前核对是否有应移到活跃实现的测试，随后按默认及完整特性分别编译。未把仅由条件编译、显式路径或 `include!` 引入的测试文件当作冗余。

| 范围 | 候选文件，相对各自 `src/` | 行数 | 证据 |
|---|---|---:|---|
| core | `path_builder.rs`、`events/pdu.rs` | 1,193 | [core/lib.rs:39](../../crates/core/src/lib.rs#L39)、[core/events.rs:152](../../crates/core/src/events.rs#L152) 的声明已注释 |
| data | `user/push_rule.rs` | 79 | [data/user.rs:17–18](../../crates/data/src/user.rs#L17-L18) 的声明已注释 |
| operations | `notifications/room_api.rs` | 172 | [operations/lib.rs:1–5](../../crates/operations/src/lib.rs#L1-L5) 未挂载，见 O06 |
| server | `config/{account,acme,appservice,cache,dns,ldap}.rs`、`user/ldap.rs` | 426 | [server/config.rs:16–73](../../crates/server/src/config.rs#L16-L73)、[server/user.rs:10](../../crates/server/src/user.rs#L10) 未挂载这些文件 |

### 后续重构按故障边界切分

| 批次 | 涉及项 | 合并或删除的内容 | 完成标志 |
|---|---|---|---|
| 1. 立即防止错误写入和媒体丢失 | S01、S02、P01、P02 | 路由重复幂等流程，吞掉读错误的分支，不一致的卷与端口 | 两实例同键仅一条事件，读失败不推进帧，容器重建可读媒体 |
| 2. 统一可恢复写入 | S03、D01、D02、D04 | 独立提交链和逐设备重复通知 | 每个业务命令有明确提交点，提交后待办可重放 |
| 3. 让审批服务长期运行 | O01–O06 | 单行状态、整轮锁、旧版本运行时迁移 | 满历史容量可受理，阻塞与崩溃可收敛 |
| 4. 固定同步边界 | S04、S05、S07、C03 | 逐列表查询、重复写循环、旧实验端点 | 同一响应使用同一上界，空轮询无全量序列化 |
| 5. 分离类型与适配 | C01、C02、D03、I01–I04、M01–M04 | 重复解析与框架隐式依赖 | 轻量消费者无 PostgreSQL 依赖，宏与运行时判定一致 |
| 6. 统一实例与工程入口 | S06、D05、C04、G01–G04、P03–P05、T01–T04 | 全局安装、旧清单、重复配置与手抄测试表 | 实例可独立关闭，示例可验证，遗失测试能自动发现 |

批次是依赖建议。T01、T03、T04 与未挂载文件清理可并行提前。各模块先复用已有的锁、事务、出站扫描器和测试夹具。除非依赖隔离有明确收益，无需按每个业务名词新建 crate、消息中间件或仓储接口。

<a id="verification"></a>

## 11. 核验记录与局限

| 核验 | 本次结果 |
|---|---|
| `cargo metadata --no-deps --format-version 1` | 7 个成员。依赖边与 feature 数采用此输出 |
| `cargo tree --locked --offline -p palpo-operations -i pq-sys` | 确认经过 core 和 Diesel 的依赖链 |
| `cargo test --locked --offline -p palpo-identifiers-validation -p palpo-core-macros -p palpo-server-macros --lib` | 8 + 5 + 3，16 项通过。Cargo 另提示 workspace 字段未使用和两个成员未继承 lints |
| 独立 Rust 校验探针 | I01–I03 的分支差异已实测，输入和对照见第 5 节 |
| `python -B -m unittest discover -s tests -p '*_test.py'` | 44 项通过，范围为 Python 工具测试 |
| `python -B -m unittest discover -s .github/scripts -p 'test*.py'` | Windows 原生失败，临时显式执行模拟程序后通过，详见 T03 |

未执行工作区全量 Rust 测试、真实 PostgreSQL 故障注入、多实例压测、Docker 构建或容器重建、Complement 端到端测试。P01 是配置路径推导，S01–S05、D01–D04 和 O01–O05 是源码级结论。文中建议的负载规模与验收条件是后续测试设计，不能视作已测吞吐或生产事故记录。本次仅新增审查报告，未实施上述代码或部署变更。
