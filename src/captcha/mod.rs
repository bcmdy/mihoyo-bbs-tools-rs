use std::time::Duration;

use reqwest::Url;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::http::{HttpClient, HttpError, RetryPolicy};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CaptchaSolution {
    pub validate: String,
    pub challenge: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct CaptchaRequest<'a> {
    pub gt: &'a str,
    pub challenge: &'a str,
    pub use_v3_model: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
pub struct CaptchaResponse {
    #[serde(default)]
    pub data: Option<CaptchaResponseData>,
    #[serde(default)]
    pub result: Option<String>,
    #[serde(default)]
    pub validate: Option<String>,
    #[serde(default)]
    pub challenge: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
pub struct CaptchaResponseData {
    #[serde(default)]
    pub result: Option<String>,
    #[serde(default)]
    pub validate: Option<String>,
    #[serde(default)]
    pub challenge: Option<String>,
}

#[derive(Debug, Error)]
pub enum CaptchaError {
    #[error(transparent)]
    Http(#[from] HttpError),
    #[error("验证码平台返回失败结果: {0}")]
    Rejected(String),
    #[error("验证码平台响应无效: {0}")]
    InvalidResponse(String),
}

impl CaptchaError {
    pub const fn safe_reason(&self) -> &'static str {
        match self {
            Self::Http(HttpError::Timeout) => "验证码平台请求超时",
            Self::Http(HttpError::Status(_)) => "验证码平台返回非成功 HTTP 状态",
            Self::Http(HttpError::Decode(_)) => "验证码平台返回无效 JSON",
            Self::Http(HttpError::Connect(_)) => "无法连接验证码平台",
            Self::Http(
                HttpError::InvalidUrl(_) | HttpError::InvalidProxy(_) | HttpError::Build(_),
            ) => "验证码平台 HTTP 配置无效",
            Self::Rejected(_) => "验证码平台返回失败结果",
            Self::InvalidResponse(_) => "验证码平台响应缺少有效结果",
        }
    }

    /// 是否值得在重新生成验证码后继续求解。
    ///
    /// 只有可能恢复的失败才继续消耗轮次；配置、构造与明确的客户端错误
    /// （如 400/401/403/404）重试也不会成功，应立即停止。
    ///
    /// `Rejected(_)` 归为可重试：安全文案无法区分原始拒绝原因，既有日志显示
    /// 部分失败在重试后恢复。是否真正重试仍由调用方的轮次与等待预算决定。
    pub const fn retry_decision(&self) -> CaptchaRetryDecision {
        match self {
            // 平台明确返回非 success：可能是瞬时误判，保持有限重试。
            Self::Rejected(_) => CaptchaRetryDecision::Retry,
            // 响应缺少有效字段：可能是平台单次返回残缺，可重试。
            Self::InvalidResponse(_) => CaptchaRetryDecision::Retry,
            Self::Http(HttpError::Timeout) => CaptchaRetryDecision::Retry,
            Self::Http(HttpError::Connect(_)) => CaptchaRetryDecision::Retry,
            Self::Http(HttpError::Decode(_)) => CaptchaRetryDecision::Retry,
            // 408/429/5xx 与 HTTP 层的瞬时类别一致；其余非成功状态说明端点、
            // 鉴权或请求本身有问题，重试只会放大失败。
            Self::Http(HttpError::Status(status)) => {
                if *status == reqwest::StatusCode::REQUEST_TIMEOUT
                    || *status == reqwest::StatusCode::TOO_MANY_REQUESTS
                    || status.is_server_error()
                {
                    CaptchaRetryDecision::Retry
                } else {
                    CaptchaRetryDecision::Stop
                }
            }
            // 配置或构造错误：必须先修配置。
            Self::Http(
                HttpError::InvalidUrl(_) | HttpError::InvalidProxy(_) | HttpError::Build(_),
            ) => CaptchaRetryDecision::Stop,
        }
    }

    /// 供日志与报告使用的失败阶段安全类别，不包含平台原文。
    pub const fn decision_label(&self) -> &'static str {
        match self.retry_decision() {
            CaptchaRetryDecision::Retry => "retry",
            CaptchaRetryDecision::Stop => "stop",
        }
    }
}

/// 单次验证码求解失败后的处理意图。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CaptchaRetryDecision {
    /// 仍可能恢复，可在重新生成验证码后继续。
    Retry,
    /// 确定不可恢复，立即停止。
    Stop,
}

#[derive(Clone)]
pub struct CaptchaClient {
    http: HttpClient,
    endpoint: Url,
}

impl CaptchaClient {
    /// 构造验证码平台客户端。
    ///
    /// **验证码平台请求一律单次发送**：`solve` 每次都会携带同一组 `gt`/`challenge`，
    /// 由 HTTP 层自动重发同一个请求既不会改变参数、也不会得到不同结果，只会让
    /// 验证码平台的请求数成倍增长。因此这里覆盖调用方传入的重试策略，
    /// 只保留代理与超时设置；业务层需要重试时必须重新创建验证码后显式再求解。
    pub fn new(http: HttpClient, endpoint: Url) -> Self {
        Self {
            http: http.with_retry(RetryPolicy {
                attempts: 1,
                base_delay: Duration::ZERO,
            }),
            endpoint,
        }
    }

    /// 调用兼容 pass_nine 的验证码平台。
    ///
    /// 平台可以把 `validate` 和可选的 `challenge` 放在顶层或 `data` 对象内。
    /// 响应未提供新 challenge 时沿用米哈游接口返回的原始 challenge。
    pub async fn solve(&self, gt: &str, challenge: &str) -> Result<CaptchaSolution, CaptchaError> {
        let request = CaptchaRequest {
            gt,
            challenge,
            use_v3_model: true,
        };
        let response: CaptchaResponse = self
            .http
            .get_json_with(
                self.endpoint.clone(),
                Default::default(),
                &[
                    ("gt", request.gt.to_owned()),
                    ("challenge", request.challenge.to_owned()),
                    ("use_v3_model", request.use_v3_model.to_string()),
                ],
            )
            .await?;
        parse_solution(&response, challenge)
    }
}

fn parse_solution(
    response: &CaptchaResponse,
    original_challenge: &str,
) -> Result<CaptchaSolution, CaptchaError> {
    let result = response
        .data
        .as_ref()
        .and_then(|data| data.result.as_deref())
        .or(response.result.as_deref());
    if let Some(result) = result.filter(|result| !result.eq_ignore_ascii_case("success")) {
        return Err(CaptchaError::Rejected(result.to_owned()));
    }

    let validate = response
        .data
        .as_ref()
        .and_then(|data| data.validate.as_deref())
        .or(response.validate.as_deref())
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| CaptchaError::InvalidResponse("缺少非空 validate".to_owned()))?;
    let challenge = response
        .data
        .as_ref()
        .and_then(|data| data.challenge.as_deref())
        .or(response.challenge.as_deref())
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(original_challenge);

    Ok(CaptchaSolution {
        validate: validate.to_owned(),
        challenge: challenge.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path, query_param},
    };

    use crate::http::{HttpClient, RetryPolicy};

    use super::*;

    fn client(server: &MockServer) -> CaptchaClient {
        let http = HttpClient::builder()
            .retry(RetryPolicy {
                attempts: 1,
                base_delay: std::time::Duration::ZERO,
            })
            .build()
            .unwrap();
        CaptchaClient::new(
            http,
            Url::parse(&format!("{}/pass_nine", server.uri())).unwrap(),
        )
    }

    #[tokio::test]
    async fn sends_pass_nine_query_and_parses_nested_response() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/pass_nine"))
            .and(query_param("gt", "gt-value"))
            .and(query_param("challenge", "original-challenge"))
            .and(query_param("use_v3_model", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "result": "success",
                    "validate": "validate-value",
                    "challenge": "updated-challenge"
                }
            })))
            .mount(&server)
            .await;

        assert_eq!(
            client(&server)
                .solve("gt-value", "original-challenge")
                .await
                .unwrap(),
            CaptchaSolution {
                validate: "validate-value".to_owned(),
                challenge: "updated-challenge".to_owned(),
            }
        );
    }

    #[tokio::test]
    async fn accepts_top_level_json_and_keeps_original_challenge() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/pass_nine"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "validate": "validate-value"
            })))
            .mount(&server)
            .await;

        assert_eq!(
            client(&server)
                .solve("gt-value", "original-challenge")
                .await
                .unwrap()
                .challenge,
            "original-challenge"
        );
    }

    #[tokio::test]
    async fn explicit_failure_and_missing_validate_are_rejected() {
        let failure_server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": { "result": "failed" }
            })))
            .mount(&failure_server)
            .await;
        assert!(matches!(
            client(&failure_server)
                .solve("gt", "challenge")
                .await,
            Err(CaptchaError::Rejected(result)) if result == "failed"
        ));

        let invalid_server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": { "result": "success" }
            })))
            .mount(&invalid_server)
            .await;
        assert!(matches!(
            client(&invalid_server).solve("gt", "challenge").await,
            Err(CaptchaError::InvalidResponse(_))
        ));
    }

    /// `CaptchaClient::new` 必须覆盖调用方传入的重试策略：
    /// 同一个 `gt/challenge` 不可能因重发而改变结果，重发只会放大请求数。
    #[tokio::test]
    async fn solve_sends_exactly_one_request_even_when_caller_retries() {
        let server = MockServer::start().await;
        // 期望只收到 1 次请求；返回 503 属 HTTP 层可重试状态，若不覆盖策略会重发。
        Mock::given(method("GET"))
            .and(path("/pass_nine"))
            .respond_with(ResponseTemplate::new(503))
            .expect(1)
            .mount(&server)
            .await;

        let http = HttpClient::builder()
            .retry(RetryPolicy {
                attempts: 4,
                base_delay: std::time::Duration::ZERO,
            })
            .build()
            .unwrap();
        let captcha = CaptchaClient::new(
            http,
            Url::parse(&format!("{}/pass_nine", server.uri())).unwrap(),
        );

        let result = captcha.solve("gt", "challenge").await;
        assert!(
            matches!(result, Err(CaptchaError::Http(HttpError::Status(_)))),
            "503 应保留为 Status 分类，实际: {result:?}"
        );

        // `expect(1)` 在 server drop 时校验；显式再查询一次以获得明确断言。
        let received = server.received_requests().await.unwrap_or_default();
        assert_eq!(received.len(), 1, "验证码平台请求必须单次发送");
    }

    #[test]
    fn retry_decision_separates_retryable_from_terminal_failures() {
        use reqwest::StatusCode;

        let retryable = [
            CaptchaError::Rejected("failed".to_owned()),
            CaptchaError::InvalidResponse("缺少 validate".to_owned()),
            CaptchaError::Http(HttpError::Timeout),
            CaptchaError::Http(HttpError::Connect("连接失败".to_owned())),
            CaptchaError::Http(HttpError::Decode("无效 JSON".to_owned())),
            CaptchaError::Http(HttpError::Status(StatusCode::REQUEST_TIMEOUT)),
            CaptchaError::Http(HttpError::Status(StatusCode::TOO_MANY_REQUESTS)),
            CaptchaError::Http(HttpError::Status(StatusCode::INTERNAL_SERVER_ERROR)),
            CaptchaError::Http(HttpError::Status(StatusCode::SERVICE_UNAVAILABLE)),
        ];
        for error in retryable {
            assert_eq!(
                error.retry_decision(),
                CaptchaRetryDecision::Retry,
                "应可重试: {error:?}"
            );
            assert_eq!(error.decision_label(), "retry");
        }

        let terminal = [
            CaptchaError::Http(HttpError::Status(StatusCode::BAD_REQUEST)),
            CaptchaError::Http(HttpError::Status(StatusCode::UNAUTHORIZED)),
            CaptchaError::Http(HttpError::Status(StatusCode::FORBIDDEN)),
            CaptchaError::Http(HttpError::Status(StatusCode::NOT_FOUND)),
            CaptchaError::Http(HttpError::Build("构造失败".to_owned())),
            CaptchaError::Http(HttpError::InvalidProxy("代理无效".to_owned())),
        ];
        for error in terminal {
            assert_eq!(
                error.retry_decision(),
                CaptchaRetryDecision::Stop,
                "应立即停止: {error:?}"
            );
            assert_eq!(error.decision_label(), "stop");
        }
    }
}
