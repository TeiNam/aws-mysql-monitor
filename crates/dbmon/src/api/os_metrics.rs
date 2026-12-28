//! `GET /api/instances/{id}/os-metrics` — Enhanced Monitoring 의 OS 지표.
//!
//! CloudWatch 메트릭에는 없는 값(프로세스별 CPU, 디스크 대기 시간, 스왑)이 여기에만 있다.
//! **탭이 열려 있을 때만 읽는다** — 로그라서 1초 주기면 한 시간에 수십 MB 다.
//!
//! 권한은 인스턴스 메트릭과 같다. 스코프 밖이면 존재를 알려주지 않는다(404).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use dbmon_core::error::DomainError;
use dbmon_core::instance::Instance;
use dbmon_core::ports::InstanceRegistry as _;
use dbmon_core::settings::DiscoverySettings;
use dbmon_core::time::{Clock, EpochMs, SystemClock};
use serde::{Deserialize, Serialize};

use super::{ApiError, ApiState, context_of};
use crate::aws::os_metrics::OsMetricsFetcher;
use crate::os_metrics::{OsView, build_view};

const DEFAULT_MINUTES: i64 = 15;
const MAX_MINUTES: i64 = 180;
/// 같은 창 안의 요청은 로그를 다시 읽지 않는다. 화면은 60초마다 묻는다.
const CACHE_WINDOW_MS: i64 = 30_000;
/// 동시에 읽는 수. 한 번에 12MB 까지 메모리에 올라오므로 묶는다.
const MAX_CONCURRENT_READS: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OsMetricsStatus {
    Ok,
    /// Enhanced Monitoring 이 꺼져 있다. AWS 를 부르지 않았다.
    Disabled,
    /// 로그 그룹이나 스트림이 없다. 방금 켰거나 로그가 지워졌다.
    StreamMissing,
    /// 읽지 못했다. `failed` 에 사유가 있다.
    Failed,
}

#[derive(Debug, Clone, Serialize)]
pub struct OsMetricsResponse {
    pub instance_id: String,
    pub status: OsMetricsStatus,
    pub failed: Option<String>,
    /// Enhanced Monitoring 주기(초). `None` 이면 아직 탐색이 읽지 않았다.
    pub interval_secs: Option<i32>,
    pub from_ms: EpochMs,
    pub to_ms: EpochMs,
    /// 상한이나 오류로 **오래된 쪽**을 다 읽지 못했다.
    pub truncated: bool,
    #[serde(flatten)]
    pub view: OsView,
}

/// `(캐시 창, 인스턴스, DbiResourceId, 분)`. 이름이 같아도 리소스가 바뀌면(교체, 블루/그린)
/// 다른 호스트다.
type CacheKey = (i64, String, String, i64);

pub struct OsMetricsService {
    fetcher: OsMetricsFetcher,
    cache: Mutex<BTreeMap<CacheKey, Arc<OsMetricsResponse>>>,
    reads: tokio::sync::Semaphore,
}

impl OsMetricsService {
    pub fn new(own_account: impl Into<String>) -> Self {
        Self {
            fetcher: OsMetricsFetcher::new(own_account),
            cache: Mutex::new(BTreeMap::new()),
            reads: tokio::sync::Semaphore::new(MAX_CONCURRENT_READS),
        }
    }

    pub async fn load(
        &self,
        instance: &Instance,
        discovery: &DiscoverySettings,
        minutes: i64,
        now_ms: EpochMs,
    ) -> Arc<OsMetricsResponse> {
        let respond = |status, failed, truncated, view| {
            Arc::new(OsMetricsResponse {
                instance_id: instance.id.as_str().to_string(),
                status,
                failed,
                interval_secs: instance.monitoring_interval_secs,
                from_ms: now_ms - minutes * 60_000,
                to_ms: now_ms,
                truncated,
                view,
            })
        };
        if instance.monitoring_interval_secs == Some(0) {
            return respond(OsMetricsStatus::Disabled, None, false, OsView::default());
        }
        if instance.dbi_resource_id.is_empty() {
            let reason = "등록부에 DbiResourceId 가 없다".to_string();
            return respond(
                OsMetricsStatus::Failed,
                Some(reason),
                false,
                OsView::default(),
            );
        }

        let window = now_ms / CACHE_WINDOW_MS;
        let key = (
            window,
            instance.id.as_str().to_string(),
            instance.dbi_resource_id.clone(),
            minutes,
        );
        if let Some(hit) = self.cached(&key) {
            return hit;
        }
        // 세마포어를 닫는 곳이 없으므로 실패하지 않는다. 기다리는 동안 앞 요청이 채웠을 수 있다.
        let _permit = self.reads.acquire().await.ok();
        if let Some(hit) = self.cached(&key) {
            return hit;
        }

        let read = self
            .fetcher
            .read(
                instance.id.account(),
                instance.id.region(),
                discovery.role_for(instance.id.account()),
                &instance.dbi_resource_id,
                now_ms - minutes * 60_000,
                now_ms,
            )
            .await;
        // 최대 12MB 의 JSON 이라 런타임 워커에서 풀면 같은 스레드의 수집 tick 이 밀린다.
        let read = match read {
            Ok(Some(found)) => {
                let identifier = instance.id.identifier().to_string();
                tokio::task::spawn_blocking(move || {
                    (found.truncated, build_view(found.events, &identifier))
                })
                .await
                .map(Some)
                .map_err(|e| DomainError::Internal(format!("OS 지표 해석이 중단됐다: {e}")))
            }
            Ok(None) => Ok(None),
            Err(e) => Err(e),
        };
        let response = match read {
            Ok(Some((truncated, view))) => respond(OsMetricsStatus::Ok, None, truncated, view),
            Ok(None) => respond(
                OsMetricsStatus::StreamMissing,
                None,
                false,
                OsView::default(),
            ),
            Err(e) => {
                tracing::warn!(
                    instance = %instance.id.as_str(),
                    error = %crate::telemetry::Scrubbed(&e),
                    "Enhanced Monitoring 로그 조회 실패"
                );
                // 실패는 캐시하지 않는다 — 다음 요청이 다시 시도한다.
                return respond(
                    OsMetricsStatus::Failed,
                    Some(crate::telemetry::scrub(&e.to_string())),
                    false,
                    OsView::default(),
                );
            }
        };
        if let Ok(mut cache) = self.cache.lock() {
            cache.retain(|(w, ..), _| *w == window);
            cache.insert(key, Arc::clone(&response));
        }
        response
    }

    fn cached(&self, key: &CacheKey) -> Option<Arc<OsMetricsResponse>> {
        self.cache.lock().ok()?.get(key).cloned()
    }
}

#[derive(Debug, Deserialize)]
pub struct OsMetricsParams {
    minutes: Option<i64>,
}

pub async fn get_os_metrics(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(params): Query<OsMetricsParams>,
) -> Result<Json<OsMetricsResponse>, ApiError> {
    let ctx = context_of(&state, &headers).await?;
    let instance_id = dbmon_core::ids::InstanceId::parse(&id)
        .map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "invalid_instance_id"))?;
    let minutes = params.minutes.unwrap_or(DEFAULT_MINUTES);
    if !(1..=MAX_MINUTES).contains(&minutes) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_range"));
    }
    let found = state
        .registry
        .get(&instance_id)
        .await
        .map_err(|_| ApiError::new(StatusCode::BAD_GATEWAY, "store_unavailable"))?
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "instance_not_found"))?;
    if !ctx.is_env_allowed(found.env.effective) {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "instance_not_found"));
    }
    let now = SystemClock.now_ms();
    let discovery = state.settings.load(now).await.discovery;
    let response = state
        .os_metrics
        .load(&found, &discovery, minutes, now)
        .await;
    Ok(Json((*response).clone()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbmon_core::env::EnvMapping;

    fn instance(interval: Option<i32>) -> Instance {
        let raw = crate::aws::discovery::RawDbInstance {
            identifier: "orders-db".into(),
            dbi_resource_id: "db-A".into(),
            engine: "mysql".into(),
            engine_version: "8.4.6".into(),
            region: "ap-northeast-2".into(),
            monitoring_interval_secs: interval,
            ..Default::default()
        };
        crate::aws::discovery::to_instance(&raw, "123456789012", &EnvMapping::default(), 1_000)
            .expect("매핑")
    }

    /// 꺼진 인스턴스와 역할을 모르는 계정은 **AWS 를 부르기 전에** 갈린다.
    #[tokio::test]
    async fn disabled_and_unreachable_accounts_answer_without_calling_aws() {
        let discovery = DiscoverySettings::default();
        let own = OsMetricsService::new("123456789012");
        let off = own
            .load(&instance(Some(0)), &discovery, 15, 1_000_000)
            .await;
        assert_eq!(off.status, OsMetricsStatus::Disabled);

        // 다른 계정인데 역할이 없으면 "스트림이 없다" 가 아니라 실패여야 한다.
        let other = OsMetricsService::new("999999999999");
        let refused = other
            .load(&instance(Some(60)), &discovery, 15, 1_000_000)
            .await;
        assert_eq!(refused.status, OsMetricsStatus::Failed);
        assert!(refused.failed.is_some());
        assert!(other.cache.lock().unwrap().is_empty(), "실패를 캐시했다");
    }
}
