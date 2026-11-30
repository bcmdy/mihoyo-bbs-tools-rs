//! 运行末尾的只读复核与报告修正。
//!
//! 目标：对「可能已完成、但本轮最终未确认」的游戏签到任务再查询一次真实状态，
//! 降低报告误判，同时**绝不追加任何副作用请求**。
//!
//! 设计约束（来自 `docs/重试机制优化需求.md` 3.4）：
//!
//! - 默认启用，不新增配置开关；
//! - 不求解验证码、不提交签到、不点赞/阅读/分享；
//! - 整个阶段共用一个单调时钟预算，默认取 `runtime.request_timeout_seconds`；
//! - 只改判有准确只读依据的记录，其余保持原结论；
//! - 不在报告、日志或通知中写入完整 UID、凭据或验证码参数。

use std::time::{Duration, Instant};

use crate::{
    checkin::{CheckinState, ChinaCheckinClient, ChinaGame, HoyolabCheckinClient, HoyolabGame},
    config::{AccountConfig, Config},
    http::HttpClient,
    signing::{DsSigner, SystemClock, ThreadRandom},
};

use super::{
    RunReport, TaskOutcome, TaskRecord,
    runner::{build_account_http, checkin_error_message, hoyolab_checkin_error_message},
};

/// 可以被末尾复核改判的失败结论。
///
/// `Failed`、`AuthenticationFailed` 与配置/通知类错误不在范围内：前者缺少
/// 「已提交但未确认」的事实，后者与签到状态无关。
const RECOVERABLE_OUTCOMES: [TaskOutcome; 3] = [
    TaskOutcome::CaptchaRequired,
    TaskOutcome::StateSyncTimeout,
    TaskOutcome::NetworkFailed,
];

/// 待复核目标所属的平台与游戏。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecoveryGame {
    /// 国内游戏签到；查询需要 region 与完整 UID。
    China(ChinaGame),
    /// HoYoLAB 签到；查询只需要游戏标识。
    Hoyolab(HoyolabGame),
}

/// 一个待复核的游戏签到目标。
#[derive(Clone, Debug)]
pub struct RecoveryTarget {
    /// 账号在配置中的索引，用于从最新配置取凭据。
    pub account_index: usize,
    /// 目标所属平台与游戏。
    pub game: RecoveryGame,
    /// 服务器区域；HoYoLAB 目标为空。
    pub region: String,
    /// 完整 UID，仅用于查询，绝不写入报告或日志；HoYoLAB 目标为空。
    pub uid: String,
    /// 该目标对应报告记录的定位键：记录中的 subject 已做 UID 掩码。
    pub record_subject: String,
}

/// 恢复阶段的统计结果，用于日志与摘要。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RecoveryReport {
    /// 尝试复核的目标数。
    pub attempted: usize,
    /// 成功改判的目标数。
    pub recovered: usize,
    /// 因预算或查询失败而放弃的目标数。
    pub unresolved: usize,
}

impl RecoveryReport {
    pub const fn is_empty(self) -> bool {
        self.attempted == 0
    }
}

/// 一个待复核的社区账号奖励任务目标。
#[derive(Clone, Debug)]
pub struct CommunityRecoveryTarget {
    /// 账号在配置中的索引。
    pub account_index: usize,
    /// 对应的固定任务类别（58/59/60/61）。
    pub kind: crate::bbs::MissionKind,
    /// 报告中的任务名，例如「社区签到」「阅读」。
    pub task_name: String,
}

/// 社区账号奖励任务是否需要末尾复核。
///
/// 只针对账号奖励任务（58/59/60/61）的「未确认」结论；板块或帖子动作的失败
/// 缺少等价的只读依据，不在恢复范围内。
pub fn is_recoverable_community_record(record: &TaskRecord) -> bool {
    record.record_kind == super::RecordKind::Task
        && record.subject == "米游币任务"
        && is_recoverable_outcome(record.outcome)
}

/// 从既有报告推导社区复核目标，避免改动 `bbs_runner` 的内部结构。
///
/// 只收集「米游币任务」类别中未确认的失败记录；账号按名称回查配置索引。
pub fn collect_community_targets(
    config: &Config,
    report: &RunReport,
) -> Vec<CommunityRecoveryTarget> {
    let mut targets = Vec::new();
    for record in &report.records {
        if !is_recoverable_community_record(record) {
            continue;
        }
        // 任务名需能映射到固定任务 ID，否则无从判断领取状态。
        let Some(kind) = mission_kind_for_task(&record.task) else {
            continue;
        };
        let Some(account_index) = config
            .accounts
            .iter()
            .position(|account| account.name == record.account)
        else {
            continue;
        };
        // 同名记录只保留一条，避免同一任务被重复复核。
        if targets.iter().any(|existing: &CommunityRecoveryTarget| {
            existing.account_index == account_index
                && existing.kind == kind
                && existing.task_name == record.task
        }) {
            continue;
        }
        targets.push(CommunityRecoveryTarget {
            account_index,
            kind,
            task_name: record.task.clone(),
        });
    }
    targets
}

/// 把报告中的任务名映射到固定任务类别；未知任务不参与复核。
fn mission_kind_for_task(task: &str) -> Option<crate::bbs::MissionKind> {
    use crate::bbs::MissionKind;
    match task {
        "社区签到" => Some(MissionKind::Sign),
        "阅读" => Some(MissionKind::Read),
        "点赞" | "取消点赞" => Some(MissionKind::Like),
        "分享" => Some(MissionKind::Share),
        _ => None,
    }
}

/// 对社区账号奖励任务做只读复核，仅在任务奖励已领取时更新对应记录。
///
/// 严格按文档 3.4：不使用总币数增加、可领取币数下降或其它任务的领取状态反推，
/// 只读取目标任务自身的 `award_received`。
pub async fn recover_community_rewards(
    config: &Config,
    report: &mut RunReport,
    targets: &[CommunityRecoveryTarget],
) -> RecoveryReport {
    let mut summary = RecoveryReport::default();
    if targets.is_empty() {
        return summary;
    }

    let deadline = Instant::now() + recovery_budget(config);
    for target in targets {
        summary.attempted += 1;

        let Some(account) = config.accounts.get(target.account_index) else {
            summary.unresolved += 1;
            continue;
        };
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            summary.unresolved += 1;
            continue;
        };
        if remaining.is_zero() {
            summary.unresolved += 1;
            continue;
        }

        let query = tokio::time::timeout(remaining, query_missions(config, account));
        let summary_result = match query.await {
            Ok(Ok(summary)) => summary,
            Ok(Err(reason)) => {
                summary.unresolved += 1;
                tracing::debug!(
                    account = %target.account_index,
                    task = %target.task_name,
                    reason,
                    "社区任务末尾复核查询失败，保持原结论"
                );
                continue;
            }
            Err(_) => {
                summary.unresolved += 1;
                tracing::debug!(
                    account = %target.account_index,
                    task = %target.task_name,
                    "社区任务末尾复核超出阶段预算，保持原结论"
                );
                continue;
            }
        };

        // 只认目标任务自身的领取状态，不做任何跨任务或币差推断。
        let received = summary_result
            .mission(target.kind)
            .is_some_and(|mission| mission.award_received);
        if received && apply_community_recovery(config, report, target) {
            summary.recovered += 1;
            tracing::info!(
                account = %target.account_index,
                task = %target.task_name,
                "社区任务末尾只读复核确认奖励已领取，已修正原失败结论"
            );
        } else {
            summary.unresolved += 1;
        }
    }

    summary
}

/// 只读查询社区任务状态；客户端固定单次尝试。
async fn query_missions(
    config: &Config,
    account: &AccountConfig,
) -> Result<crate::bbs::CoinSummary, String> {
    let http = recovery_client(config, account)?;
    let client = build_bbs_client(account, http)?;
    client.missions().await.map_err(|error| error.to_string())
}

/// 构造社区只读查询客户端。
///
/// 与 `bbs_runner` 的构造保持一致（SToken Cookie、Web Cookie、设备指纹），
/// 但只用于读取任务状态；构造失败时返回安全文案，不暴露凭据细节。
fn build_bbs_client(
    account: &AccountConfig,
    http: HttpClient,
) -> Result<crate::bbs::BbsClient, String> {
    use crate::auth::{Credentials, SecretString};

    let mut credentials = Credentials::new(
        account.credentials.cookie.expose_secret(),
        account.credentials.stoken.expose_secret(),
    );
    credentials
        .hydrate_from_cookie()
        .map_err(|_| "Cookie、SToken、UID 或 MID 不完整".to_owned())?;
    let app_cookie = credentials
        .stoken_cookie()
        .map_err(|_| "无法构造 SToken Cookie".to_owned())?;
    let web_cookie = SecretString::new(account.credentials.cookie.expose_secret());
    let device_id = super::resolve_device_id(
        &account.device.id,
        account.credentials.cookie.expose_secret(),
    );
    Ok(
        crate::bbs::BbsClient::new(http, app_cookie, web_cookie, device_id).device(
            &account.device.name,
            &account.device.model,
            &account.device.fp,
        ),
    )
}

fn apply_community_recovery(
    config: &Config,
    report: &mut RunReport,
    target: &CommunityRecoveryTarget,
) -> bool {
    let Some(account_name) = config
        .accounts
        .get(target.account_index)
        .map(|account| account.name.as_str())
    else {
        return false;
    };

    let Some(record) = report.records.iter_mut().find(|record| {
        record.account == account_name
            && record.task == target.task_name
            && record.subject == "米游币任务"
            && is_recoverable_outcome(record.outcome)
    }) else {
        return false;
    };

    let previous = outcome_label(record.outcome);
    record.outcome = TaskOutcome::Success;
    record.message = format!("末尾只读复核确认账号奖励任务已领取（原结论：{previous}）");
    record.error_code = None;
    true
}

/// 该结论是否属于「可能已完成、但本轮未确认」，值得在末尾做只读复核。
pub fn is_recoverable_outcome(outcome: TaskOutcome) -> bool {
    RECOVERABLE_OUTCOMES.contains(&outcome)
}

/// 是否值得为这条任务记录尝试末尾复核。
pub fn is_recoverable_record(record: &TaskRecord) -> bool {
    record.record_kind == super::RecordKind::Task && is_recoverable_outcome(record.outcome)
}

/// 恢复阶段的总时长上限：复用请求超时作为整个阶段的 deadline，
/// 避免每个账号各自获得一份超时而让无人值守运行被无限拉长。
pub fn recovery_budget(config: &Config) -> Duration {
    budget_for_timeout(config.runtime.request_timeout_seconds)
}

fn budget_for_timeout(request_timeout_seconds: u64) -> Duration {
    Duration::from_secs(request_timeout_seconds.max(1))
}

/// 对收集到的目标做只读复核，并在确认今日已签到时原地改判对应记录。
///
/// 返回改动摘要。查询失败、仍未完成、预算耗尽或目标无法定位时保持原结论。
pub async fn recover_game_checkins(
    config: &Config,
    report: &mut RunReport,
    targets: &[RecoveryTarget],
) -> RecoveryReport {
    let mut summary = RecoveryReport::default();
    if targets.is_empty() {
        return summary;
    }

    let deadline = Instant::now() + recovery_budget(config);
    for target in targets {
        summary.attempted += 1;

        let Some(account) = config.accounts.get(target.account_index) else {
            summary.unresolved += 1;
            continue;
        };
        // 预算耗尽后不再发起新请求，保持原结论。
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            summary.unresolved += 1;
            continue;
        };
        if remaining.is_zero() {
            summary.unresolved += 1;
            continue;
        }

        // 只读查询：不携带验证码、不提交签到。
        // 单次查询用 `tokio::time::timeout` 裁剪到剩余预算，保证整个阶段不超过 T 秒。
        let query = tokio::time::timeout(remaining, query_state(config, account, target));
        let state = match query.await {
            Ok(result) => result,
            Err(_) => {
                summary.unresolved += 1;
                tracing::debug!(
                    account = %target.account_index,
                    subject = %target.record_subject,
                    "末尾只读复核超出阶段预算，保持原结论"
                );
                continue;
            }
        };

        match state {
            Ok(CheckinState::AlreadySigned { total_sign_day }) => {
                if apply_recovery(config, report, target, total_sign_day) {
                    summary.recovered += 1;
                    tracing::info!(
                        account = %target.account_index,
                        subject = %target.record_subject,
                        total_sign_day,
                        "末尾只读复核确认今日已签到，已修正原失败结论"
                    );
                } else {
                    summary.unresolved += 1;
                }
            }
            Ok(CheckinState::Pending { .. }) | Ok(CheckinState::FirstBind) => {
                summary.unresolved += 1;
            }
            Err(reason) => {
                summary.unresolved += 1;
                // 只记录安全类别，不写入完整 UID 或凭据。
                tracing::debug!(
                    account = %target.account_index,
                    subject = %target.record_subject,
                    reason,
                    "末尾只读复核查询失败，保持原结论"
                );
            }
        }
    }

    summary
}

/// 按目标平台执行一次只读状态查询。
///
/// 失败时只返回安全类别文案，避免把完整 UID、端点或凭据带入日志。
async fn query_state(
    config: &Config,
    account: &AccountConfig,
    target: &RecoveryTarget,
) -> Result<CheckinState, String> {
    match target.game {
        RecoveryGame::China(game) => {
            let http = recovery_client(config, account)?;
            let cookie = account.credentials.cookie.clone();
            let device_id = super::resolve_device_id(&account.device.id, cookie.expose_secret());
            let client = ChinaCheckinClient::new(http, cookie, device_id)
                .user_agent(account.china_checkin.user_agent.clone());
            let mut signer = DsSigner::new(SystemClock, ThreadRandom);
            client
                .status(
                    game,
                    &target.region,
                    &target.uid,
                    &signer.sign_web().to_string(),
                )
                .await
                .map_err(|error| checkin_error_message(&error))
        }
        RecoveryGame::Hoyolab(game) => {
            let http = recovery_client(config, account)?;
            // HoYoLAB 使用独立凭据；未单独配置时沿用账号 Cookie（与签到流程一致）。
            let (cookie, language, user_agent) = match &account.hoyolab {
                Some(hoyolab) => (
                    hoyolab.cookie.clone(),
                    hoyolab.language.clone(),
                    hoyolab.user_agent.clone(),
                ),
                None => (
                    account.credentials.cookie.clone(),
                    "en-us".to_owned(),
                    "Mozilla/5.0 (Linux; Android 12) AppleWebKit/537.36 Mobile Safari/537.36"
                        .to_owned(),
                ),
            };
            let client = HoyolabCheckinClient::new(http, cookie)
                .language(&language)
                .user_agent(&user_agent);
            client
                .info(game)
                .await
                .map_err(|error| hoyolab_checkin_error_message(&error))
        }
    }
}

/// 恢复阶段专用客户端：覆盖为单次尝试。
///
/// 复核本身只是补充确认，失败也可保持原结论，因此不应叠加 `retry_count`
/// 造成成倍的额外请求（文档 3.4「恢复客户端尝试数 1」）。
fn recovery_client(config: &Config, account: &AccountConfig) -> Result<HttpClient, String> {
    Ok(
        build_account_http(config, account)?.with_retry(crate::http::RetryPolicy {
            attempts: 1,
            base_delay: Duration::ZERO,
        }),
    )
}

/// 在报告中定位并改判对应记录。
///
/// 使用「账号 + subject + 任务名」定位，并跳过已确认成功的记录；找不到或
/// 已存在成功记录时不重复改动，避免同名账号或同 UID 尾号造成误判。
fn apply_recovery(
    config: &Config,
    report: &mut RunReport,
    target: &RecoveryTarget,
    total_sign_day: u32,
) -> bool {
    let Some(account_name) = config
        .accounts
        .get(target.account_index)
        .map(|account| account.name.as_str())
    else {
        return false;
    };

    let task_name = match target.game {
        RecoveryGame::China(_) => "国内游戏签到",
        RecoveryGame::Hoyolab(_) => "HoYoLAB 签到",
    };

    // 同一目标若已有一条成功记录，说明报告本身不再需要修正。
    let already_success = report.records.iter().any(|record| {
        record.account == account_name
            && record.task == task_name
            && record.subject == target.record_subject
            && matches!(
                record.outcome,
                TaskOutcome::Success | TaskOutcome::AlreadyCompleted
            )
    });
    if already_success {
        return false;
    }

    let Some(record) = report.records.iter_mut().find(|record| {
        record.account == account_name
            && record.task == task_name
            && record.subject == target.record_subject
            && is_recoverable_record(record)
    }) else {
        return false;
    };

    // 先取出原结论文案，再改写 outcome，避免覆盖后丢失审计信息。
    let previous = outcome_label(record.outcome);
    record.outcome = TaskOutcome::AlreadyCompleted;
    record.message =
        format!("末尾只读复核确认今日已签到，累计 {total_sign_day} 天（原结论：{previous}）");
    // 修正后不再携带原失败类别，避免下游仍然按失败聚合。
    record.error_code = None;
    true
}

/// 记录原结论的中文名称，用于修正记录里的审计说明。
const fn outcome_label(outcome: TaskOutcome) -> &'static str {
    match outcome {
        TaskOutcome::CaptchaRequired => "需要验证码",
        TaskOutcome::StateSyncTimeout => "状态同步超时",
        TaskOutcome::NetworkFailed => "网络失败",
        TaskOutcome::Success => "成功",
        TaskOutcome::AlreadyCompleted => "今日已完成",
        TaskOutcome::Skipped => "跳过",
        TaskOutcome::Failed => "执行失败",
        TaskOutcome::AuthenticationFailed => "认证失效",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 构造只含一个禁用账号的最小配置；不联网、不读写真实配置文件。
    fn test_config() -> Config {
        let source = "version: 1\naccounts:\n  - name: acc-a\n    enabled: false\n    credentials:\n      cookie: secret\n      stoken: ''\n";
        crate::config::load_from_str(source, "recovery-test")
            .expect("最小配置应可解析")
            .config
    }

    #[test]
    fn only_unconfirmed_outcomes_are_recoverable() {
        for outcome in [
            TaskOutcome::CaptchaRequired,
            TaskOutcome::StateSyncTimeout,
            TaskOutcome::NetworkFailed,
        ] {
            let record = TaskRecord::new("acc", "国内游戏签到", "原神 / ***1234", outcome, "msg");
            assert!(is_recoverable_record(&record), "{outcome:?} 应可复核");
        }
        for outcome in [
            TaskOutcome::Success,
            TaskOutcome::AlreadyCompleted,
            TaskOutcome::Failed,
            TaskOutcome::AuthenticationFailed,
            TaskOutcome::Skipped,
        ] {
            let record = TaskRecord::new("acc", "国内游戏签到", "原神 / ***1234", outcome, "msg");
            assert!(!is_recoverable_record(&record), "{outcome:?} 不应复核");
        }
    }

    #[test]
    fn diagnostic_records_are_never_recovered() {
        let record = TaskRecord::new(
            "acc",
            "国内游戏签到",
            "原神 / ***1234",
            TaskOutcome::NetworkFailed,
            "msg",
        )
        .with_kind(super::super::RecordKind::Diagnostic);
        assert!(!is_recoverable_record(&record));
    }

    /// 复核改判必须原地更新对应记录，且不能影响同账号其它角色。
    #[test]
    fn recovery_updates_only_the_matching_record() {
        let mut report = RunReport::default();
        report.push(TaskRecord::new(
            "acc-a",
            "国内游戏签到",
            "原神 / ***1111",
            TaskOutcome::CaptchaRequired,
            "需要验证码",
        ));
        report.push(TaskRecord::new(
            "acc-a",
            "国内游戏签到",
            "原神 / ***2222",
            TaskOutcome::CaptchaRequired,
            "需要验证码",
        ));

        // 用一个只含目标账号的最小配置驱动定位逻辑。
        let config = test_config();

        let target = RecoveryTarget {
            account_index: 0,
            game: RecoveryGame::China(ChinaGame::Genshin),
            region: "cn_gf01".to_owned(),
            uid: "100001111".to_owned(),
            record_subject: "原神 / ***1111".to_owned(),
        };

        assert!(apply_recovery(&config, &mut report, &target, 29));
        assert_eq!(report.records[0].outcome, TaskOutcome::AlreadyCompleted);
        assert!(
            report.records[0].message.contains("末尾只读复核"),
            "改判文案应说明来源: {}",
            report.records[0].message
        );
        assert!(report.records[0].message.contains("29"));
        // 另一角色保持原结论。
        assert_eq!(report.records[1].outcome, TaskOutcome::CaptchaRequired);
    }

    /// 同一目标已确认成功时不重复改动，避免二次修正产生重复记录。
    #[test]
    fn already_confirmed_target_is_not_recovered_twice() {
        let mut report = RunReport::default();
        report.push(TaskRecord::new(
            "acc-a",
            "国内游戏签到",
            "原神 / ***1111",
            TaskOutcome::AlreadyCompleted,
            "今日已签到",
        ));
        let config = test_config();
        let target = RecoveryTarget {
            account_index: 0,
            game: RecoveryGame::China(ChinaGame::Genshin),
            region: "cn_gf01".to_owned(),
            uid: "100001111".to_owned(),
            record_subject: "原神 / ***1111".to_owned(),
        };
        assert!(!apply_recovery(&config, &mut report, &target, 30));
        assert_eq!(report.records.len(), 1);
        assert_eq!(report.records[0].message, "今日已签到");
    }

    #[test]
    fn budget_follows_request_timeout() {
        assert_eq!(
            budget_for_timeout(12),
            Duration::from_secs(12),
            "预算应等于请求超时"
        );
        // 极端值不会退化为零预算，避免复核阶段被立即跳过。
        assert_eq!(budget_for_timeout(0), Duration::from_secs(1));
    }
}
