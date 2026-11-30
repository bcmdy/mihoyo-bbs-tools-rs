//! 共享的验证码重试核心。
//!
//! 本模块只负责“取参数 → 单次求解 → 分类 → 有限等待 → 下一轮”这条循环，
//! 返回拥有所有权的求解结果与统计。业务侧的校验、签到提交与状态复查仍留在
//! 各自的 runner 中。
//!
//! 设计约束（`docs/验证码重试剩余功能实施方案.md` 第 2 节）：
//!
//! - 平台请求一律单次（由 `CaptchaClient::new` 保证），本模块只负责业务轮次；
//! - 参数来源抽象为 [`CaptchaSource`]，社区每轮重新创建，国内首阶段只提供首轮参数；
//! - 先检查剩余额度再获取参数；获取失败不消耗一次平台求解；
//! - 成功、Stop、最后一次失败、来源失败、等待预算不足时均不再等待；
//! - `W` 只累计主动 sleep，不宣称包含网络耗时。

use std::time::Duration;

use crate::captcha::{CaptchaClient, CaptchaRetryDecision, CaptchaSolution};

/// 单轮验证码参数：来自签到响应，或由创建接口获取。
///
/// 刻意不实现 `Display`/`Serialize`，避免参数被格式化进日志或报告。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CaptchaChallenge {
    pub gt: String,
    pub challenge: String,
}

impl CaptchaChallenge {
    pub fn new(gt: impl Into<String>, challenge: impl Into<String>) -> Self {
        Self {
            gt: gt.into(),
            challenge: challenge.into(),
        }
    }
}

/// 参数来源：每轮取一组 `gt`/`challenge`。
///
/// 使用原生 async trait 方法，配合泛型静态调用，不需要 `async-trait`、
/// 装箱 Future 或动态分派，兼容当前 MSRV。
pub trait CaptchaSource {
    /// 取得下一轮参数；用尽时返回 `Err(CaptchaSourceError::Exhausted)`。
    ///
    /// 使用原生 `async fn`（AFIT，Rust 1.75+）：与实现端的 `async fn` 签名天然一致，
    /// 不需要 `async-trait` 或装箱 Future。
    async fn next_challenge(&mut self) -> Result<CaptchaChallenge, CaptchaSourceError>;
}

/// 参数来源的安全失败类别，不含外部错误原文。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CaptchaSourceError {
    /// 来源已用尽（例如国内单次路径只提供首轮参数）。
    Exhausted,
    /// 创建或获取参数失败；只保留安全类别。
    Unavailable(&'static str),
}

impl CaptchaSourceError {
    pub const fn safe_reason(self) -> &'static str {
        match self {
            Self::Exhausted => "验证码参数来源已用尽",
            Self::Unavailable(reason) => reason,
        }
    }

    pub const fn is_exhausted(self) -> bool {
        matches!(self, Self::Exhausted)
    }
}

/// 只提供一组预设参数的来源。
///
/// 用于国内签到：`gt`/`challenge` 来自签到响应，首轮取出一次后即用尽，
/// 因此该路径的有效求解上限为 1，不重复求解同一组参数。
pub struct SeedOnlySource {
    seed: Option<CaptchaChallenge>,
}

impl SeedOnlySource {
    pub fn new(seed: CaptchaChallenge) -> Self {
        Self { seed: Some(seed) }
    }
}

impl CaptchaSource for SeedOnlySource {
    async fn next_challenge(&mut self) -> Result<CaptchaChallenge, CaptchaSourceError> {
        self.seed.take().ok_or(CaptchaSourceError::Exhausted)
    }
}

/// 一次验证码流程的轮次与等待策略。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CaptchaRetryPolicy {
    /// 本次调用允许的有效求解轮次上限（至少 1）。
    pub max_attempts: u32,
    /// 可重试失败后的等待间隔。
    pub delay: Duration,
    /// 本次调用允许累计的主动等待上限。
    pub max_wait: Duration,
}

impl CaptchaRetryPolicy {
    /// 社区任务：轮次取 `task_max_attempts`，等待 `3×(M−1)` 秒。
    ///
    /// `Duration::saturating_mul` 不是 const 方法，因此这里用普通函数。
    pub fn for_community(max_attempts: u32, delay: Duration) -> Self {
        let attempts = if max_attempts == 0 { 1 } else { max_attempts };
        Self {
            max_attempts: attempts,
            delay,
            max_wait: delay.saturating_mul(attempts - 1),
        }
    }

    /// 国内首阶段：只求解首轮参数，不重试、不等待。
    pub const fn seed_only() -> Self {
        Self {
            max_attempts: 1,
            delay: Duration::ZERO,
            max_wait: Duration::ZERO,
        }
    }
}

/// 一次验证码流程的额度账本。
///
/// 先检查剩余额度再获取参数；获取失败不消耗一次平台求解，
/// 真正调用 `solve` 前才扣减求解额度。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CaptchaAttemptBudget {
    /// 已使用的求解次数。
    pub solves_used: u32,
    /// 已累计的主动等待。
    pub waited: Duration,
}

impl CaptchaAttemptBudget {
    pub const fn new() -> Self {
        Self {
            solves_used: 0,
            waited: Duration::ZERO,
        }
    }

    /// 是否还能再消耗一次求解额度。
    pub const fn can_solve(self, policy: CaptchaRetryPolicy) -> bool {
        self.solves_used < policy.max_attempts
    }

    /// 是否还能再等待一次。
    ///
    /// `Duration::saturating_add` 不是 const 方法，因此这里用普通函数。
    pub fn can_wait(self, policy: CaptchaRetryPolicy) -> bool {
        self.waited.saturating_add(policy.delay) <= policy.max_wait
    }
}

/// 求解成功的结果与统计。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CaptchaRunSuccess {
    pub solution: CaptchaSolution,
    /// 实际消耗的求解次数。
    pub solves_used: u32,
    /// 实际累计的主动等待。
    pub waited: Duration,
}

/// 求解失败的停止原因。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CaptchaStopReason {
    /// 平台错误判定为不可恢复（配置、401/403/404 等）。
    Terminal,
    /// 本次调用的轮次上限已耗尽。
    AttemptsExhausted,
    /// 主动等待额度不足，无法再进入下一轮。
    WaitBudgetExhausted,
    /// 参数来源已用尽或获取失败。
    SourceUnavailable,
}

impl CaptchaStopReason {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Terminal => "不可恢复错误，已停止重新生成",
            Self::AttemptsExhausted => "求解轮次耗尽",
            Self::WaitBudgetExhausted => "等待预算不足",
            Self::SourceUnavailable => "验证码参数不可用",
        }
    }
}

/// 求解失败的结果与统计。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CaptchaRunFailure {
    /// 安全类别文案，不含平台原文。
    pub reason: &'static str,
    /// 原始错误的处理意图；局部上限不覆盖它。
    pub decision: CaptchaRetryDecision,
    /// 实际消耗的求解次数。
    pub solves_used: u32,
    /// 实际累计的主动等待。
    pub waited: Duration,
    /// 本次调用的停止原因。
    pub stop: CaptchaStopReason,
}

impl CaptchaRunFailure {
    /// 供报告使用的多行说明，只含安全类别与计数。
    pub fn report_message(&self, policy: CaptchaRetryPolicy) -> String {
        format!(
            "验证码求解失败：{}\n失败阶段：求解；安全类别：{}\n\
             已用轮次：{}/{}；累计等待：{} 秒；停止原因：{}",
            self.reason,
            self.reason,
            self.solves_used,
            policy.max_attempts,
            self.waited.as_secs(),
            self.stop.label(),
        )
    }
}

/// 执行一次验证码流程：取参数 → 求解 → 分类 → 有限等待 → 下一轮。
///
/// 调用方负责在成功后做服务端校验（社区）或带验证码头补发（国内）。
pub async fn solve_with_retry<S: CaptchaSource>(
    captcha: &CaptchaClient,
    source: &mut S,
    policy: CaptchaRetryPolicy,
    budget: &mut CaptchaAttemptBudget,
) -> Result<CaptchaRunSuccess, CaptchaRunFailure> {
    let policy = CaptchaRetryPolicy {
        max_attempts: policy.max_attempts.max(1),
        ..policy
    };

    loop {
        // 额度不足时不再获取参数、不再等待。
        if !budget.can_solve(policy) {
            return Err(CaptchaRunFailure {
                reason: "验证码求解轮次已用尽",
                decision: CaptchaRetryDecision::Stop,
                solves_used: budget.solves_used,
                waited: budget.waited,
                stop: CaptchaStopReason::AttemptsExhausted,
            });
        }

        // 先取参数；来源失败不消耗求解额度。
        let challenge = match source.next_challenge().await {
            Ok(challenge) => challenge,
            Err(error) => {
                let stop = if error.is_exhausted() {
                    CaptchaStopReason::AttemptsExhausted
                } else {
                    CaptchaStopReason::SourceUnavailable
                };
                return Err(CaptchaRunFailure {
                    reason: error.safe_reason(),
                    decision: CaptchaRetryDecision::Stop,
                    solves_used: budget.solves_used,
                    waited: budget.waited,
                    stop,
                });
            }
        };

        // 真正调用平台前扣减求解额度。
        budget.solves_used = budget.solves_used.saturating_add(1);

        match captcha.solve(&challenge.gt, &challenge.challenge).await {
            Ok(solution) => {
                return Ok(CaptchaRunSuccess {
                    solution,
                    solves_used: budget.solves_used,
                    waited: budget.waited,
                });
            }
            Err(error) => {
                let decision = error.retry_decision();
                let reason = error.safe_reason();
                let decision_label = error.decision_label();

                // 不可恢复：立即返回，不等待。
                if decision == CaptchaRetryDecision::Stop {
                    return Err(CaptchaRunFailure {
                        reason,
                        decision,
                        solves_used: budget.solves_used,
                        waited: budget.waited,
                        stop: CaptchaStopReason::Terminal,
                    });
                }
                // 轮次耗尽：最后一次失败后不等待。
                if !budget.can_solve(policy) {
                    return Err(CaptchaRunFailure {
                        reason,
                        decision,
                        solves_used: budget.solves_used,
                        waited: budget.waited,
                        stop: CaptchaStopReason::AttemptsExhausted,
                    });
                }
                // 等待预算不足：不再等待。
                if !budget.can_wait(policy) {
                    return Err(CaptchaRunFailure {
                        reason,
                        decision,
                        solves_used: budget.solves_used,
                        waited: budget.waited,
                        stop: CaptchaStopReason::WaitBudgetExhausted,
                    });
                }

                tracing::warn!(
                    attempt = budget.solves_used,
                    max_attempts = policy.max_attempts,
                    delay_seconds = policy.delay.as_secs(),
                    reason,
                    decision = decision_label,
                    "验证码平台返回异常，等待后重新生成验证码"
                );
                tokio::time::sleep(policy.delay).await;
                budget.waited = budget.waited.saturating_add(policy.delay);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    struct FixedSource {
        items: Vec<Result<CaptchaChallenge, CaptchaSourceError>>,
    }

    impl FixedSource {
        fn new(items: Vec<Result<CaptchaChallenge, CaptchaSourceError>>) -> Self {
            Self { items }
        }
    }

    impl CaptchaSource for FixedSource {
        async fn next_challenge(&mut self) -> Result<CaptchaChallenge, CaptchaSourceError> {
            if self.items.is_empty() {
                return Err(CaptchaSourceError::Exhausted);
            }
            self.items.remove(0)
        }
    }

    /// 驱动一个「立即可完成」的 future；本模块测试不需要真实 await 网络。
    fn block_on_ready<F: Future>(future: F) -> F::Output {
        let mut future = pin!(future);
        let waker = Waker::noop();
        let mut context = Context::from_waker(waker);
        match future.as_mut().poll(&mut context) {
            Poll::Ready(output) => output,
            Poll::Pending => panic!("测试 future 不应处于 Pending"),
        }
    }

    #[test]
    fn seed_only_source_yields_exactly_one_challenge() {
        let mut source = SeedOnlySource::new(CaptchaChallenge::new("gt", "challenge"));
        let first = block_on_ready(source.next_challenge());
        assert_eq!(first.unwrap(), CaptchaChallenge::new("gt", "challenge"));
        let second = block_on_ready(source.next_challenge());
        assert_eq!(second, Err(CaptchaSourceError::Exhausted));
    }

    #[test]
    fn policy_derives_community_wait_budget() {
        let policy = CaptchaRetryPolicy::for_community(5, Duration::from_secs(3));
        assert_eq!(policy.max_attempts, 5);
        // 5 轮最多等待 4 次。
        assert_eq!(policy.max_wait, Duration::from_secs(12));
    }

    #[test]
    fn policy_zero_attempts_is_clamped_to_one() {
        let policy = CaptchaRetryPolicy::for_community(0, Duration::from_secs(3));
        assert_eq!(policy.max_attempts, 1);
        assert_eq!(policy.max_wait, Duration::ZERO);
    }

    #[test]
    fn seed_only_policy_never_waits() {
        let policy = CaptchaRetryPolicy::seed_only();
        assert_eq!(policy.max_attempts, 1);
        assert_eq!(policy.max_wait, Duration::ZERO);
        assert!(CaptchaAttemptBudget::new().can_solve(policy));
    }

    #[test]
    fn budget_tracks_solves_and_waits() {
        let policy = CaptchaRetryPolicy::for_community(3, Duration::from_secs(3));
        let mut budget = CaptchaAttemptBudget::new();
        assert!(budget.can_solve(policy));
        budget.solves_used = 3;
        assert!(!budget.can_solve(policy));
        // 3 次求解最多等待 2 次共 6 秒。
        budget.waited = Duration::from_secs(6);
        assert!(budget.can_wait(policy));
        budget.waited = Duration::from_secs(9);
        assert!(!budget.can_wait(policy));
    }

    #[test]
    fn stop_reason_labels_are_user_facing() {
        assert!(CaptchaStopReason::Terminal.label().contains("不可恢复"));
        assert!(
            CaptchaStopReason::AttemptsExhausted
                .label()
                .contains("轮次")
        );
        assert!(
            CaptchaStopReason::WaitBudgetExhausted
                .label()
                .contains("等待")
        );
        assert!(
            CaptchaStopReason::SourceUnavailable
                .label()
                .contains("参数")
        );
    }

    #[test]
    fn source_error_distinguishes_exhaustion() {
        assert!(CaptchaSourceError::Exhausted.is_exhausted());
        assert!(!CaptchaSourceError::Unavailable("创建失败").is_exhausted());
        assert_eq!(
            CaptchaSourceError::Unavailable("创建失败").safe_reason(),
            "创建失败"
        );
    }

    #[test]
    fn failure_message_reports_actual_counts() {
        let failure = CaptchaRunFailure {
            reason: "验证码平台返回失败结果",
            decision: CaptchaRetryDecision::Retry,
            solves_used: 3,
            waited: Duration::from_secs(6),
            stop: CaptchaStopReason::AttemptsExhausted,
        };
        let policy = CaptchaRetryPolicy::for_community(3, Duration::from_secs(3));
        let message = failure.report_message(policy);
        assert!(message.contains("3/3"), "应显示实际轮次: {message}");
        assert!(message.contains("6 秒"), "应显示累计等待: {message}");
        assert!(message.contains("轮次耗尽"), "应显示停止原因: {message}");
    }
}
