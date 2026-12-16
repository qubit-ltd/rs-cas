# Qubit CAS 设计

本文描述 qubit-cas 0.13。[English](design.md)。

## 职责划分

CasDecision 表达更新、完成、重试和终止。CasExecutor 将决策适配到唯一的
Retry/TokioRetry 执行内核。Builder 负责校验配置，executor 通过共享 OnceLock
缓存仅返回结果的 retry 配置；克隆 executor 不要求 T 或 E 实现 Clone。

`CasDecision`、`CasAttemptFailure`、`CasSuccess`、`CasError` 和 `CasOutcome` 克隆时同样
共享 `Arc<T>` 快照。因此它们只要求按值保存的 output 或业务错误可克隆，不再要求 `T: Clone`。

CAS 层负责快照提交与领域终态，retry 层负责准入、退避、时钟和超时优先级。
实现不再包含独立 immediate 循环或重复的退避分派标记。

## 提交不变量

Update 在 compare_exchange 成功时线性化。成功时返回旧快照，失败时返回观测到的快照。
返回的新旧快照及 output 均来自该次成功尝试。
冲突尝试的 output 被丢弃，下一次尝试重新读取状态并计算。值相等的新快照提交仍属于 Update。
Finish 的线性化点是其使用的快照读取，不会重新验证当前状态。

比较按身份进行：`AtomicRef::compare_exchange` 使用 `Arc::ptr_eq`，不比较 `T` 的值。内容相同、
但来自不同分配的对象是不同快照，会互相冲突。`update_arc` 的调用方必须根据当前观测推导替换值。
历史 `Arc` 不是 A-B-A 检测器，因为先前的分配可以在中间更新之后再次被发布。身份 CAS 不覆盖
`T` 内 `Mutex`、`Cell`、原子字段或其他内部可变性的修改；需要把这类修改纳入合同的应用，必须
将其建模为不可变、带版本的快照。

返回快照不保证在返回后仍是全局最新值。Operation 必须可重放；外部副作用需要独立的幂等机制，
或放在成功提交后执行。CAS 不提供跨资源事务。`CasSuccess::current()` 是 `Updated` 已发布或
`Finished` 已观测到的快照；调用方拿到结果前，它可能已经被其他写者在全局状态中替换。

## 执行与观测

Result-only 路径不构造报告、不发送 hook 事件。完整路径创建每次执行独立的报告和 retry observer。
两条路径共享决策提交、重试分类及错误映射。Hooks 属于单次执行，不在持有报告锁时调用。
在 unwind 构建中，listener panic 被捕获并记录到返回报告。先描述 listener 的 panic payload，
再在第二个 unwind 边界中销毁它；若析构再次 panic，则有意遗忘第二个 payload，以免任何 listener
故障改变已确定的 CAS 结果。这个异常泄漏只发生在析构函数违反“不 panic”约定的 payload 路径。
operation 的 panic 继续向外传播，`panic = "abort"` 构建无法隔离任何 panic。

完成事件和告警收到的是调用自身回调之前的报告快照；调用者收到的最终报告还包括这些回调的失败。
不同执行之间不保证全局事件顺序。CAS 完成事件和告警 hook 的故障记录在最终报告的
`listener_failures()` 中。retry 完成回调故障通过 `CasError::completion_diagnostics()`
读取；当前 CAS 公共入口没有注册该 retry 回调。

告警只通过 `on_contention_alert` 同时注册阈值与回调，重复注册整体替换。
`RetryScheduled` 在调度检查通过并选定延迟后发送，不保证后续尝试一定开始；
最终次数耗尽或调度预算不足时不发送。

`CasRetryObserver` 归属 `executor/cas_executor/internal`，报告累加器归属 `report/internal`。
私有模块负责适配与报告记账，不扩大执行器 helper 的可见性。

## 预算与取消边界

操作与总耗时软预算在首次尝试及每次后续尝试前都参与准入。任一项为
`Some(Duration::ZERO)` 都可能在工作开始前停止执行；已经准入操作的成功结果仍会保留。
操作耗时包含 CAS 适配工作。Flow timeout 是独立的合作式异步 deadline，覆盖尝试及退避，
但不覆盖开始/结束 hooks 的全部成本。Retry flow 耗时和该 deadline 使用 Tokio runtime
的合作式单调时间。报告 elapsed 是两个 `std::time::Instant` 样本之差；Tokio 时间被暂停或
前进时，两者可能不同。
同步入口忽略两种硬 timeout，阻塞的 operation 也不能被强制中断。

异步入口只有配置 timeout 时才借用栈内 Mutex 快照槽，不持锁跨 await。
未配置 timeout 时既不加这把锁，也不为诊断额外保留快照引用。Finalization 接收
Option<Arc<T>>，不再接收槽本身。丢弃 future 会丢弃进行中的 operation，不回滚已提交状态或外部效果。

在已准入的 attempt 中，如果 operation 和超时计时器在同次 poll 中都已就绪，operation 结果优先；
即使 operation 此前已让出执行权也如此。因此，deadline 不是严格的状态发布截止时刻。若超时先被选中，
进行中的 operation future 会被丢弃，尚未提交的决策不会发布。该优先级适用于已准入 attempt 选出的
operation 结果，不改变 attempt 失败后 retry controller 的优先级。

尝试计时器在准入前注册，因此尝试范围期限可能在工作开始前停止执行。零期限会产生
`AttemptTimeout`、零次尝试、无快照，也不会产生 `AttemptFailed` 或 `RetryScheduled`，即使配置了
`retry_on_timeout()` 也是如此。只有已开始尝试的超时才进入重试决策。已开始尝试的超时保留该次开始时的快照；
退避超时保留已有失败。终止时不会重新读取状态，避免把新快照和旧错误拼在一起。

## 错误边界

CasErrorKind 提供简洁分类，CasTermination 描述停止原因，last_failure 保留最后一次业务/CAS 失败。
终止原因决定公开错误类别；只有该业务失败仍是本次执行最后一次失败时，才能通过 `error()` 和失败快照读取原业务错误。
例如，业务 Retry 之后操作预算耗尽，且没有后续失败取代它，类别是 `OperationBudgetExceeded`，仍保留该错误。
如果 Retry 已被记录，而流程期限在退避期间或下一次尝试准入前到期，结果是 `FlowTimeout`，保留该 Retry 失败及其快照。
`qubit-retry` 在 `record_failure` 中记录失败；rs-cas 通过 `CasError::map_attempt_failure` 映射每次尝试的失败。
因此，下一次尝试准入后被流程期限中断时，该次超时成为最后失败：终态仍为 `FlowTimeout`，最后失败和快照来自这次超时，且 `error()` 为 `None`。
显式 Abort 即使发生在软续行预算已经耗尽的已准入尝试中，仍以 `Aborted` 终止并归类为 `Abort`。
Retry 适配器将 Abort 分类为立即终止，因此控制器不会再进入下一次续行预算检查。CasDiagnostic 保留 CAS 自有类别和完整基础设施文本。CAS 完成事件和告警 hook 的故障从最终报告的 `listener_failures()` 读取；
retry 完成回调故障从 `CasError::completion_diagnostics()` 读取。当前 CAS 公共入口没有注册该回调。
诊断文本不作为稳定的解析协议。公共 API 不要求 retry 类型，也没有 From<RetryError> 兼容桥梁。

`CasExecutor<T>` 与 `CasBuilder<T>` 的默认业务错误是 `CasBoxError`。它是 `BoxError` 的
newtype，实现 `Error` 并把被包装错误作为 source 返回，因此 `CasError<T, CasBoxError>` 保留
标准错误链。具体错误使用 `CasBoxError::new(Box::new(error))` 显式包装。这里不提供 blanket
`From<E>`，因为它会与标准库的 `From<T> for T` 实现重叠。

## 预设与下游

ContentionBackoff 是固定指数退避加 jitter，不会学习竞争率。Strategy 覆盖次数、软预算和退避，
保留异步 timeout 配置；后续 setter 覆盖单个字段。普通 builder 默认五次尝试，
LatencyFirst 则是 100 次尝试并带时间预算的另一套预设。

qubit-state-machine 0.11 的标准 builder 接受配置好的 CasExecutor，成功回调仍只在提交后执行。
Fast 版和 qubit-progress 继续使用独立的 qubit-fast-cas。

## 性能与验证

预热后的 result-only Finish 记账不分配堆内存；owned Update 仍需为快照分配 Arc，
报告、deadline 和用户操作还可能增加分配。分配测试区分构造、首次缓存初始化、热执行、
owned/预分配更新和有无异步 timeout。

竞争基准使用 1/2/4/8 个写者、三种预设，记录成功吞吐、冲突数、失败调用和包含失败的
p50/p95/p99 延迟。它固定运行五轮：每轮从独立 state 开始，并按固定顺序轮转预设；每项
测量指标均汇总为 min/median/max。不会通过无限重试隐藏耗尽的调用。绝对耗时取决于机器，
不作为共享 CI 的时间门槛。

观测开销基准在九轮正式采样中交错测量六种变体，每轮轮换起始顺序，报告吞吐量中位数及最小/最大范围；耗时仍取决于机器状态。

参阅[用户指南](user_guide.zh_CN.md)。

当前配置通过六个 CAS getter 读取：`max_attempts()` 和 `max_retries()` 返回尝试次数；
`max_operation_elapsed()` 和 `max_total_elapsed()` 返回软准入预算；`attempt_timeout()` 和
`flow_timeout()` 返回异步执行的硬合作式期限。软预算在首次和每次后续尝试前参与准入；
已准入的尝试即使在预算耗尽后成功，结果仍会保留。读取不分配、不初始化 OnceLock。
公开签名不暴露 RetryPolicy。
AtomicRef、Function/Consumer 和默认 CasBoxError 继续保留为公共协作边界。

CI 由 `.github/workflows/ci.yml` 配置，在推送到 `main`、pull request 和手动触发时运行，
并委托给可复用的 `qubit-ltd/rs-infra-ci` workflow。`.infra/ci/ci.toml` 中的任务列表包括
`style`、`clippy`、`coverage-cfg-clippy`、`verify`、`strict-doc`、`readme`、`release-build`、
`feature-matrix`、`package`、`coverage` 和 `audit`。这两个文件是仓库中 CI 入口及任务名称的配置依据。
