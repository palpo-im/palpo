# Palpo 架构审查 · 尚未提交 PR 的改进项

2026-12-12 更新。保留原审查编号，只列尚无实现 PR 的工作。部分完成的条目只描述剩余问题。证据链接固定到审查时的源码版本，便于在后续合并改变行号后复查。

**共 12 项，含 1 项 P1、10 项 P2 和 1 项 P3。** 建议先处理 [S03](#s03)。事件已经发布而索引、推送或应用服务任务尚未入队时，重试可能只找回事件 ID，无法补齐遗漏的工作。

| 子项目 | A 语义与不变量 | B 职责与依赖 | C 资源与伸缩 | D 失败与恢复 | E 精简与验证 |
|---|---|---|---|---|---|
| server | — | [S06](#s06) | [S05](#s05) | [S03](#s03) | [S07](#s07) |
| data | — | [D03](#d03) | [D04](#d04) | — | — |
| operations | — | [O04](#o04) | — | — | [O06](#o06) |
| core | — | [C02](#c02)、[C03](#c03) | — | — | — |
| core-macros | — | [M01](#m01) | — | — | — |
| 测试与 CI | — | — | — | — | [T04](#t04) |

P1 涉及持久正确性，P2 影响扩展、恢复或验证，P3 是可独立精简的工作。故障场景来自静态路径分析，验收段描述建议补做的测试。删除旧接口时优先保留协议行为、数据完整性和可验证的恢复语义。

## palpo / server

<a id="s03"></a>

### S03 · P1 · D · 发布之后的派生任务没有统一的恢复凭据

**证据。** [server/room/timeline.rs:409–424](https://github.com/palpo-im/palpo/blob/3e6d22279611bde1ece8f899d14c657e3f338c5a/crates/server/src/room/timeline.rs#L409-L424) 先更新事件图末端，[server/room/state.rs:528–551](https://github.com/palpo-im/palpo/blob/3e6d22279611bde1ece8f899d14c657e3f338c5a/crates/server/src/room/state.rs#L528-L551) 使用自己的事务。[server/room/timeline.rs:621–667](https://github.com/palpo-im/palpo/blob/3e6d22279611bde1ece8f899d14c657e3f338c5a/crates/server/src/room/timeline.rs#L621-L667) 再单独提交事件 JSON 和发布帧，随后写边、搜索和当前状态指针。写边失败只记日志，搜索失败则提前返回。推送和应用服务入队在 [server/room/timeline.rs:807–839](https://github.com/palpo-im/palpo/blob/3e6d22279611bde1ece8f899d14c657e3f338c5a/crates/server/src/room/timeline.rs#L807-L839)。外层 [server/room/timeline.rs:1210–1235](https://github.com/palpo-im/palpo/blob/3e6d22279611bde1ece8f899d14c657e3f338c5a/crates/server/src/room/timeline.rs#L1210-L1235) 的协调锁并不回滚这些独立提交。

**影响。** 追加失败可能已改变事件图，也可能已经对读者可见。已有事务恢复会找回事件 ID，且 [server/room/timeline.rs:1366–1374](https://github.com/palpo-im/palpo/blob/3e6d22279611bde1ece8f899d14c657e3f338c5a/crates/server/src/room/timeline.rs#L1366-L1374) 会重试参与服务器的联邦入队。该路径不会重新执行遗漏的搜索、推送和应用服务步骤。未确认其他维护流程能修复全部缺口。

**改法与验收。** 在一个短事务中更新图边、末端、事件可见性、当前帧和回执，同时持久化可异步完成的工作。复用现有出站队列表，按事件、任务类型、目的地去重。大房间可只落一条带不可变帧引用的分发任务，在后台展开收件人并保留投递时复查。分别在发布前、发布后、逐目的地入队中断，重启后核对图、当前帧、索引和每个收件人的逻辑任务。外部发送仍按可重试语义设计。

<a id="s05"></a>

### S05 · P2 · C · 连接缓存为判断是否变更而重复序列化

[server/sync_v5.rs:721–766](https://github.com/palpo-im/palpo/blob/3e6d22279611bde1ece8f899d14c657e3f338c5a/crates/server/src/sync_v5.rs#L721-L766) 与 [server/sync_v5.rs:771–830](https://github.com/palpo-im/palpo/blob/3e6d22279611bde1ece8f899d14c657e3f338c5a/crates/server/src/sync_v5.rs#L771-L830) 各自实现乐观写入和冲突重试。后一条路径对已有缓存先后转两次 JSON，连未变化时也克隆完整快照。有变化时 [server/sync_v5.rs:662–707](https://github.com/palpo-im/palpo/blob/3e6d22279611bde1ece8f899d14c657e3f338c5a/crates/server/src/sync_v5.rs#L662-L707) 再转一次 JSON 并写整行。重试耗尽后可以丢弃更新却仍返回闭包计算结果，调用方无法区分已持久化和仅计算成功。

合并写循环，变更函数显式返回变更范围和结果，按请求批量提交一次。区分可重算提示与必须持久化的确认信息。关键确认冲突耗尽应重试请求或重置连接。验收用 10、1,000 个房间比较空轮询的序列化次数、分配字节和 SQL 次数，空变更不序列化整份缓存，双实例冲突不得伪报持久化成功。

<a id="s06"></a>

### S06 · P2 · B · 嵌入实例没有持有其资源

[server/lib.rs:716–748](https://github.com/palpo-im/palpo/blob/3e6d22279611bde1ece8f899d14c657e3f338c5a/crates/server/src/lib.rs#L716-L748) 的 `MatrixServer` 只有空字段，配置和池分别由 [server/config.rs:80–93](https://github.com/palpo-im/palpo/blob/3e6d22279611bde1ece8f899d14c657e3f338c5a/crates/server/src/config.rs#L80-L93)、[data/lib.rs:37–40](https://github.com/palpo-im/palpo/blob/3e6d22279611bde1ece8f899d14c657e3f338c5a/crates/data/src/lib.rs#L37-L40) 全局持有。[server/lib.rs:845–880](https://github.com/palpo-im/palpo/blob/3e6d22279611bde1ece8f899d14c657e3f338c5a/crates/server/src/lib.rs#L845-L880) 既有受监督任务，也有直接启动的任务。这与现有嵌入文档的单实例限制一致，但使宿主无法在同一运行时独立卸载、重建实例，测试也依赖进程隔离。

让实例持有配置、数据库、对象存储和任务组。先把已存在的 `PreparedResources` 转成实例持有的资源，路由注入共享引用。CLI 独占信号处理，实例提供可等待的关闭操作。验收在同一 Tokio 运行时启动两套不同数据库和域名的实例，关闭一套后另一套仍能服务，前一套任务全部退出。

<a id="s07"></a>

### S07 · P2 · E · 两套滑动同步各自维护连接与确认逻辑

[crates/server/Cargo.toml:14](https://github.com/palpo-im/palpo/blob/3e6d22279611bde1ece8f899d14c657e3f338c5a/crates/server/Cargo.toml#L14) 的可选 v4 在 [server/routing/client/sync_v4.rs:58–111](https://github.com/palpo-im/palpo/blob/3e6d22279611bde1ece8f899d14c657e3f338c5a/crates/server/src/routing/client/sync_v4.rs#L58-L111) 使用进程内快照，[server/routing/client/sync_v4.rs:132–145](https://github.com/palpo-im/palpo/blob/3e6d22279611bde1ece8f899d14c657e3f338c5a/crates/server/src/routing/client/sync_v4.rs#L132-L145) 拒绝扩展。v5 的连接版本、过期、确认分别见 [server/sync_v5.rs:373–381](https://github.com/palpo-im/palpo/blob/3e6d22279611bde1ece8f899d14c657e3f338c5a/crates/server/src/sync_v5.rs#L373-L381)、[server/sync_v5.rs:593–618](https://github.com/palpo-im/palpo/blob/3e6d22279611bde1ece8f899d14c657e3f338c5a/crates/server/src/sync_v5.rs#L593-L618)、[server/sync_v5.rs:1009–1036](https://github.com/palpo-im/palpo/blob/3e6d22279611bde1ece8f899d14c657e3f338c5a/crates/server/src/sync_v5.rs#L1009-L1036)。增加房间可见性或分页规则时需兼顾两条管线。

无保留旧实验端点的要求时，先将 v4 独有的边界测试迁至共用房间选择逻辑，删除 v4 路由、专用缓存、DTO 和特性开关。需要保留的协议能力由单一选择器实现。验收检查能力声明和实际路由一致，邀请确认、丢响应重放、窗口变化与惰性成员测试继续通过。v3 仍承担独立的同步契约，保留其响应模型。

## palpo-data

<a id="d03"></a>

### D03 · P2 · B · 数据层决定 HTTP 和交互认证响应

[data/error.rs:95–166](https://github.com/palpo-im/palpo/blob/3e6d22279611bde1ece8f899d14c657e3f338c5a/crates/data/src/error.rs#L95-L166) 按 HTTP 方法解释 Diesel 错误、写 UIAA 响应并注册 OpenAPI。[server/error.rs:181–199](https://github.com/palpo-im/palpo/blob/3e6d22279611bde1ece8f899d14c657e3f338c5a/crates/server/src/error.rs#L181-L199)、[server/error.rs:234–265](https://github.com/palpo-im/palpo/blob/3e6d22279611bde1ece8f899d14c657e3f338c5a/crates/server/src/error.rs#L234-L265) 又维护一份相近映射。[data/user/key_backup.rs:57](https://github.com/palpo-im/palpo/blob/3e6d22279611bde1ece8f899d14c657e3f338c5a/crates/data/src/user/key_backup.rs#L57) 直接设置 HTTP 状态。相同数据库结果经不同转换路径可能得到不同的文案或分类，非 HTTP 消费者也必须依赖 Salvo。

让存储错误只表达缺失、冲突、过载、后端故障等事实，业务层决定缺失是否合理，统一由服务端生成响应。先迁移密钥备份，在两条原路径上对同类错误做表驱动测试，核对状态码、错误码和响应体，再删数据层的 `Writer`、OpenAPI 实现及直接 Salvo 依赖。

<a id="d04"></a>

### D04 · P2 · C · 批量撤销仍按房间和设备逐行往返

[房间变更记录](https://github.com/palpo-im/palpo/blob/9fd863c0a716a0da41e40fa025546dd8d1a7d0be/crates/data/src/user/device.rs#L464-L488)对每个房间及全局项分别查 ID、删除和插入。[出站记录](https://github.com/palpo-im/palpo/blob/9fd863c0a716a0da41e40fa025546dd8d1a7d0be/crates/data/src/user/device.rs#L489-L530)在设备与目的地的双重循环中逐条写入。两段都在事务内执行，持锁期间的 SQL 往返次数随设备数和目的地数的乘积增长。

按集合删除旧标记，批量插入新标记和出站记录，按参数上限分块。保留每个设备的独立流序号和事务边界。用 20 台设备、100 个目的地核对 2,000 条逻辑任务，检查 SQL 次数是否随块数增长，并记录锁持有时间。

## palpo-operations

<a id="o04"></a>

### O04 · P2 · B · 活动申请仍共用一个 JSON 对象

[读取活动状态](https://github.com/palpo-im/palpo/blob/6bb608bb349c783fd1aee949091cf4aad3c44729/crates/operations/src/store.rs#L144-L157)和[事务提交](https://github.com/palpo-im/palpo/blob/6bb608bb349c783fd1aee949091cf4aad3c44729/crates/operations/src/store.rs#L262-L290)都以整份活动数据为单位。只修改一条申请也要反序列化并重新写入整个对象。SQLite 同步调用还会占用执行异步任务的线程。

将活动申请拆成按申请 ID 寻址的行，给活跃用户名加唯一约束，给下一次处理时间加索引。游标和服务绑定单独存储，让专用阻塞线程持有连接。用 100 和 1,000 条活动申请分别更新一项，比较读取行数、写入字节和请求延迟，并发提交同名申请时只能有一项生效。

<a id="o06"></a>

### O06 · P3 · E · 将旧房间升级移出常驻服务

[审批工作线程](https://github.com/palpo-im/palpo/blob/6bb608bb349c783fd1aee949091cf4aad3c44729/crates/operations/src/accounts/worker.rs#L152-L227)仍在初始化时判断旧房间升级进度，维护待处理消息清单。正常启动和恢复旧部署共享一条执行路径，增加了每次改动需要验证的状态组合。

把这段逻辑移到可重入的一次性导入命令。保留[旧库写入保护](https://github.com/palpo-im/palpo/blob/6bb608bb349c783fd1aee949091cf4aad3c44729/crates/operations/src/store.rs#L104-L117)，直到导入工具确认旧写入方退出且目标库验证成功。用历史夹具在消息发送前后分别中断，恢复后核对申请与消息的对应关系，第二次启动不能重复发送。

## palpo-core

<a id="c02"></a>

### C02 · P2 · B · 轻量标识符消费者被迫引入 PostgreSQL 栈

[operations/matrix.rs:3–25](https://github.com/palpo-im/palpo/blob/3e6d22279611bde1ece8f899d14c657e3f338c5a/crates/operations/src/matrix.rs#L3-L25)、[operations/accounts.rs:5](https://github.com/palpo-im/palpo/blob/3e6d22279611bde1ece8f899d14c657e3f338c5a/crates/operations/src/accounts.rs#L5) 只从 core 引用服务器名和用户 ID，但 [crates/core/Cargo.toml:129](https://github.com/palpo-im/palpo/blob/3e6d22279611bde1ece8f899d14c657e3f338c5a/crates/core/Cargo.toml#L129) 与 [crates/core/Cargo.toml:160](https://github.com/palpo-im/palpo/blob/3e6d22279611bde1ece8f899d14c657e3f338c5a/crates/core/Cargo.toml#L160) 将 Diesel 和 Salvo 设为普通依赖。**实测** `cargo tree --locked --offline -p palpo-operations -i pq-sys` 得到 `operations → core → diesel → pq-sys`。这是编译依赖，不代表审批服务需要连接 PostgreSQL。

先让标识符类型和校验共享一个轻量入口，审批服务仅依赖它。SQL 映射由数据层本地包装类型实现，HTTP/OpenAPI 由边界 DTO 实现，避免给外部类型直接实现外部 trait。类型抽离与 M01 同步。验收审批服务依赖树不含 `pq-sys`，标识符序列化与字面量测试仍通过。无需为此先搬走所有协议类型。

<a id="c03"></a>

### C03 · P2 · B · 协议模型公开了具体同步算法的工作状态

[core/client/sync_events/v5.rs:32–63](https://github.com/palpo-im/palpo/blob/3e6d22279611bde1ece8f899d14c657e3f338c5a/crates/core/src/client/sync_events/v5.rs#L32-L63) 的 `SyncInfo`、`KnownRooms`、`TodoRoom(s)` 包含内部序号、待计算集合和房间选择策略。实际组装在 [server/sync_v5.rs:1422–1433](https://github.com/palpo-im/palpo/blob/3e6d22279611bde1ece8f899d14c657e3f338c5a/crates/server/src/sync_v5.rs#L1422-L1433)，消费在 [server/sync_v5.rs:1806–1835](https://github.com/palpo-im/palpo/blob/3e6d22279611bde1ece8f899d14c657e3f338c5a/crates/server/src/sync_v5.rs#L1806-L1835)。更换选择算法需要修改共享协议包。

将工作状态移入服务端同步模块。core 只保留线上请求、响应、值对象和不依赖存储的规则。验收复制既有 JSON 用例比较序列化结果，调整房间计划字段只触及服务端。

## palpo-core-macros

<a id="m01"></a>

### M01 · P2 · B · 标识符派生宏隐式要求数据库与 Web 框架

[core-macros/identifiers/id_dst.rs:494–501](https://github.com/palpo-im/palpo/blob/3e6d22279611bde1ece8f899d14c657e3f338c5a/crates/core-macros/src/identifiers/id_dst.rs#L494-L501)、[core-macros/identifiers/id_dst.rs:683–705](https://github.com/palpo-im/palpo/blob/3e6d22279611bde1ece8f899d14c657e3f338c5a/crates/core-macros/src/identifiers/id_dst.rs#L683-L705)、[core-macros/identifiers/id_dst.rs:820–835](https://github.com/palpo-im/palpo/blob/3e6d22279611bde1ece8f899d14c657e3f338c5a/crates/core-macros/src/identifiers/id_dst.rs#L820-L835) 直接生成 `diesel::`、`salvo::` 路径。[core-macros/util.rs:9–31](https://github.com/palpo-im/palpo/blob/3e6d22279611bde1ece8f899d14c657e3f338c5a/crates/core-macros/src/util.rs#L9-L31) 对 Serde 已有统一路径解析，两种框架仍要求调用方可按固定名字解析。仅新增一个标识符也会受两套适配 API 影响。

让基础派生只生成字符串、所有权、校验及序列化实现。把数据库和接口模式代码移到使用方的本地类型或显式适配派生中。用不声明 Diesel、Salvo 的最小消费 crate 编译一个标识符，再独立跑数据库往返和 OpenAPI 快照测试。

## 测试与 CI

<a id="t04"></a>

### T04 · P2 · E · 自动发现未分类的忽略测试

[共享数据库批次](https://github.com/palpo-im/palpo/blob/c0a6d59a70da3afad840a292ebe0d642045df242/.github/workflows/quality-control.yml#L133-L147)按名称过滤，[独立批次](https://github.com/palpo-im/palpo/blob/c0a6d59a70da3afad840a292ebe0d642045df242/.github/workflows/quality-control.yml#L178-L230)维护显式名单。[精确匹配检查](https://github.com/palpo-im/palpo/blob/c0a6d59a70da3afad840a292ebe0d642045df242/.github/workflows/quality-control.yml#L311-L341)能发现名单里已失效的测试名，但无法发现从未进入任何名单的新测试。

对默认特性和完整特性分别导出 `--list --ignored`，按共享数据库、独立数据库、外部服务和显式豁免分组。比较实际集合与已分类集合，对未分组项、失效选择器和零测试运行报错。用一个临时忽略测试验证漏登时 CI 失败，登记后可定位到对应执行结果。
