//! Enhanced Monitoring 로그(`RDSOSMetrics`)를 읽는다.
//!
//! 스트림 이름이 `DbiResourceId` 라서 목록 조회(`DescribeLogStreams`) 없이 바로 읽는다.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use aws_sdk_cloudwatchlogs::Client;
use aws_sdk_cloudwatchlogs::config::timeout::TimeoutConfig;
use aws_sdk_cloudwatchlogs::error::ProvideErrorMetadata as _;
use dbmon_core::error::{DomainError, Result, classify_aws_error};
use dbmon_core::time::EpochMs;
use tokio::sync::Mutex;

use super::cw_fetchers::sdk_for_target;

/// RDS 가 정한 이름이다. 계정·리전마다 하나이고 바꿀 수 없다.
const LOG_GROUP: &str = "RDSOSMetrics";

/// 페이지당 최대 1MB. 이벤트 하나가 6~8KB 라, 1초 주기면 약 25분치에서 멈춘다.
const MAX_PAGES: usize = 12;
/// 재시도까지 합친 호출 하나의 상한.
const CALL_TIMEOUT: Duration = Duration::from_secs(5);
/// 이 시간이 지나면 다음 페이지를 읽지 않고 읽은 데까지 돌려준다.
const READ_BUDGET: Duration = Duration::from_secs(15);

/// 읽은 이벤트. **최신부터 거꾸로** 읽으므로 잘리면 오래된 쪽이 빠진다.
#[derive(Debug, Default)]
pub struct OsEvents {
    pub events: Vec<(EpochMs, String)>,
    pub truncated: bool,
}

pub struct OsMetricsFetcher {
    own_account: String,
    /// `(계정, 리전, 역할)` → 클라이언트. 키에 역할이 있는 이유는 [`super::cw_fetchers`] 와 같다.
    clients: Mutex<BTreeMap<(String, String, String), Client>>,
}

impl OsMetricsFetcher {
    pub fn new(own_account: impl Into<String>) -> Self {
        Self {
            own_account: own_account.into(),
            clients: Mutex::new(BTreeMap::new()),
        }
    }

    /// `[from_ms, to_ms)` 의 이벤트. 로그 그룹이나 스트림이 없으면 `None` 이다.
    pub async fn read(
        &self,
        account: &str,
        region: &str,
        role_name: Option<&str>,
        resource_id: &str,
        from_ms: EpochMs,
        to_ms: EpochMs,
    ) -> Result<Option<OsEvents>> {
        // 역할 없이 물으면 우리 계정의 로그 그룹을 뒤져 "스트림이 없다" 는 틀린 답이 나온다.
        if account != self.own_account && role_name.is_none() {
            return Err(DomainError::AccessDenied {
                service: "cloudwatchlogs",
                reason: format!("계정 {account} 의 탐색 역할이 설정에 없다"),
            });
        }
        let client = self.client(account, region, role_name).await;
        let started = Instant::now();
        let mut out = OsEvents::default();
        let mut token: Option<String> = None;
        for _ in 0..MAX_PAGES {
            if started.elapsed() > READ_BUDGET {
                break;
            }
            let page = match client
                .get_log_events()
                .log_group_name(LOG_GROUP)
                .log_stream_name(resource_id)
                .start_time(from_ms)
                .end_time(to_ms)
                .start_from_head(false)
                .set_next_token(token.clone())
                .send()
                .await
            {
                Ok(page) => page,
                Err(e)
                    if e.as_service_error()
                        .is_some_and(|s| s.is_resource_not_found_exception()) =>
                {
                    return Ok(None);
                }
                Err(e) => {
                    let code = e.code().unwrap_or_default().to_string();
                    let error = classify_aws_error(
                        &code,
                        "cloudwatchlogs",
                        crate::telemetry::scrub(&format!("{e:?}")),
                    );
                    if out.events.is_empty() {
                        return Err(error);
                    }
                    // 최신 쪽은 이미 읽었다. 버리지 않고 잘렸다고 표시해 돌려준다.
                    tracing::warn!(error = %crate::telemetry::Scrubbed(&error), "OS 지표를 끝까지 읽지 못했다");
                    break;
                }
            };
            out.events.extend(
                page.events()
                    .iter()
                    .filter_map(|e| Some((e.timestamp()?, e.message()?.to_string()))),
            );
            // **빈 페이지는 끝이 아니다.** 같은 토큰이 돌아올 때가 끝이다(API 문서).
            let next = page.next_backward_token().map(str::to_string);
            if next.is_none() || next == token {
                return Ok(Some(out));
            }
            token = next;
        }
        out.truncated = true;
        Ok(Some(out))
    }

    async fn client(&self, account: &str, region: &str, role_name: Option<&str>) -> Client {
        let key = (
            account.to_string(),
            region.to_string(),
            role_name.unwrap_or("").to_string(),
        );
        let mut clients = self.clients.lock().await;
        if let Some(hit) = clients.get(&key) {
            return hit.clone();
        }
        let sdk = sdk_for_target(&self.own_account, account, region, role_name).await;
        let config = aws_sdk_cloudwatchlogs::config::Builder::from(&sdk)
            .timeout_config(
                TimeoutConfig::builder()
                    .operation_timeout(CALL_TIMEOUT)
                    .build(),
            )
            .build();
        let client = Client::from_conf(config);
        clients.insert(key, client.clone());
        client
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use axum::response::IntoResponse as _;

    /// 뒤쪽 페이지가 실패해도 **먼저 읽은 최신 기록은 남는다.** 첫 페이지가 실패하면 오류다.
    #[tokio::test]
    async fn a_failed_later_page_keeps_what_was_read() {
        let app = axum::Router::new().fallback(|body: String| async move {
            let first_page = !body.contains("nextToken");
            if first_page && body.contains("db-ok") {
                let page = r#"{"events":[{"timestamp":5,"message":"m"}],"nextBackwardToken":"b"}"#;
                return page.into_response();
            }
            let error = r#"{"__type":"InvalidParameterException"}"#;
            (StatusCode::BAD_REQUEST, error).into_response()
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });

        let fetcher = OsMetricsFetcher::new("123456789012");
        let config = aws_sdk_cloudwatchlogs::Config::builder()
            .behavior_version(aws_config::BehaviorVersion::latest())
            .region(aws_config::Region::new("ap-northeast-2"))
            .credentials_provider(aws_sdk_cloudwatchlogs::config::Credentials::new(
                "test", "test", None, None, "test",
            ))
            .endpoint_url(url)
            .build();
        fetcher.clients.lock().await.insert(
            (
                "123456789012".into(),
                "ap-northeast-2".into(),
                String::new(),
            ),
            Client::from_conf(config),
        );

        let read =
            |id: &'static str| fetcher.read("123456789012", "ap-northeast-2", None, id, 0, 10);
        let partial = read("db-ok").await.expect("일부").expect("스트림");
        assert_eq!(partial.events, [(5, "m".to_string())]);
        assert!(partial.truncated);
        assert!(read("db-broken").await.is_err());
    }
}
