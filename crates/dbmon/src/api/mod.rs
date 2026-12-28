//! 조회 API (M6, [13](../../../../.claude/docs/13-api-spec.md)).
//!
//! # 무엇이 있고 무엇이 없는가
//!
//! | 엔드포인트 | 상태 |
//! |---|---|
//! | `GET /api/slow-queries` | 핫 티어(DynamoDB) |
//! | `GET /api/queries/{id}` | 있음 |
//! | `GET /api/auth/config` | 있음 (프론트가 로그인 방식을 알아야 한다) |
//! | 콜드 티어(Athena) 페이지네이션 | **없음** — 아카이브 경로가 아직 없다 |
//! | `POST /api/queries` (샘플 실행) | **없음** |
//! | 메트릭·부트스트랩·설정 | **없음** |
//!
//! 없는 것은 라우트를 만들지 않는다. 404 가 "아직 없다" 를 정확히 말한다 —
//! 빈 응답을 주면 "데이터가 없다" 로 오해된다.
//!
//! # 인증은 우회할 수 없다
//!
//! 모든 핸들러가 [`auth::authenticate`] 를 지난다. `/healthz`·`/readyz` 는 이
//! 라우터에 없다(T-01 이 그 둘만 예외로 둔다).

pub mod aggregate;
pub mod auth;
pub mod bootstrap;
pub mod cognito;
pub mod cursor;
pub mod hub;
pub mod locks;
pub mod metrics;
pub mod os_metrics;
pub mod settings;
pub mod topic;
pub mod tuning;
pub mod view;
pub mod ws;

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use dbmon_core::env::Env;
use dbmon_core::pause::{PauseScope, PauseSet};
use dbmon_core::ports::SlowQueryStore;
use dbmon_core::rbac::AuthContext;
use dbmon_core::time::{Clock, SystemClock, TimeRange, to_epoch_ms};

use crate::store::AppSlowQueryStore;
use auth::{AuthPolicy, authenticate};
use view::{ListResponse, SlowQueryView};

/// 목록 조회 상한. 클라이언트가 더 요구해도 여기서 잘린다.
const MAX_LIMIT: usize = 500;
const DEFAULT_LIMIT: usize = 50;

/// 집계(다이제스트·통계)가 한 번에 접을 레코드 상한.
///
/// **천장을 숨기지 않는다.** 여기에 걸리면 응답이 `truncated=true` 로 말하고 화면이
/// 그걸 표시한다 — 조용히 자르면 "그만큼만 실행됐다" 로 읽힌다. 월 단위 대량
/// 집계가 필요해지면 M12 롤업(수집 시점 스냅샷)으로 바꾼다.
const MAX_AGGREGATE_SCAN: usize = 20_000;

/// 인스턴스 하나에서 한 번에 읽을 레코드 수. 집계는 인스턴스별로 이만큼씩 모은다.
const AGGREGATE_PAGE: usize = 5_000;

/// 기본 조회 구간 (24시간). 시간 범위를 주지 않았을 때.
const DEFAULT_RANGE_MS: i64 = 24 * 60 * 60 * 1000;

/// 조회 구간 상한 (400일 — 아카이브 티어와 같다).
///
/// **없으면 인증된 사용자가 저장소를 때릴 수 있다.** `from_ms=0` 을 주면
/// `date_parts()` 가 상한(1만)까지 날짜를 만들고, 그건 인스턴스마다 1만 번의
/// DynamoDB 질의다. 게다가 그 1만 개는 **1970년부터**이므로 최근 데이터가 통째로
/// 빠진다 — 비싸고 틀린 응답이다. 구간을 넘기면 조용히 좁히지 않고 거부한다.
const MAX_RANGE_DAYS: i64 = 400;
const MAX_RANGE_MS: i64 = MAX_RANGE_DAYS * 24 * 60 * 60 * 1000;

/// 한 요청이 저장소에 던질 파티션 질의 총량 상한 (`인스턴스 수 × 일수 × 읽기 파도`).
///
/// [`MAX_RANGE_DAYS`] 는 **일수만** 막는다. 인스턴스 수가 곱해지는 것은 막지 못해서
/// 400일 × 500대 = 20만 회가 여전히 가능했다. 예산을 넘으면 일수를 줄이고
/// `truncated=true` 로 말한다([`clip_to_partition_budget`]).
///
/// **재분배 라운드도 같은 파티션을 다시 읽는다**(4라운드 지적). 그래서 예산은
/// 파도 수([`READ_WAVES`])로 나눠 잡는다 — 안 그러면 이 상한이 실제로는 3배다.
///
/// 값의 근거: 현재 규모(약 100대)에서 **월 단위 통계가 온전히 돌아야 한다**
/// (12,000 ÷ 3 ÷ 100 = 40일 ≥ 31일). 500대 목표에서는 8일까지만 되고, 월 집계는
/// 이 경로가 아니라 M12 롤업(수집 시점 스냅샷)의 몫이다.
const MAX_PARTITION_QUERIES: usize = 12_000;

/// 남은 예산을 다시 나눠 주는 최대 라운드 수.
///
/// 1회로는 부족하다 — 재분배받은 인스턴스가 덜 채우면 그 몫이 또 남는다. 무한히
/// 돌리지 않는 이유는 조회 하나가 저장소를 계속 때리지 않아야 하기 때문이다.
const MAX_REDISTRIBUTE_ROUNDS: usize = 2;

/// 읽기 파도 수 = 1차 + 재분배. 파티션 예산을 이 수로 나눈다.
const READ_WAVES: usize = 1 + MAX_REDISTRIBUTE_ROUNDS;

/// 인스턴스 조회를 동시에 몇 개까지 던지나. 저장소 조절(throttle)을 부르지 않는 선.
const READ_CONCURRENCY: usize = 16;

/// 구간을 만들고 상한을 검사한다. 모든 조회 경로가 이걸 쓴다.
fn checked_range(from_ms: i64, to_ms: i64) -> Result<TimeRange, ApiError> {
    let range = TimeRange::new(from_ms, to_ms)
        .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "invalid_range"))?;
    if range.to_ms().saturating_sub(range.from_ms()) > MAX_RANGE_MS {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "range_too_long"));
    }
    Ok(range)
}

#[derive(Clone)]
pub struct ApiState {
    pub store: Arc<AppSlowQueryStore>,
    /// 150KB 를 넘는 플랜 본문. `None` 이면 버킷이 설정되지 않은 배포다.
    pub plan_blobs: Option<Arc<dyn dbmon_core::ports::PlanBlobStore>>,
    pub registry: Arc<crate::store::registry::DynamoInstanceRegistry>,
    pub policy: AuthPolicy,
    /// 커서 서명 키. **프로세스마다 다르다** — 재시작하면 기존 커서가 무효해진다.
    ///
    /// 다중 워커에서 커서를 공유하려면 공용 비밀이 필요하다(M6 의 남은 작업).
    /// 지금은 커서가 한 워커에만 유효하고, 그게 조용한 오동작이 아니라 명시적
    /// `invalid_cursor` 로 나타난다.
    pub cursor_key: Arc<Vec<u8>>,
    /// 실시간 방송 허브. 수집 경로가 여기에 넣고 WS 가 여기서 꺼낸다.
    pub hub: hub::Hub,
    /// 화면 머리말에 띄우는 배포 사실. **비밀이 아니다** — 계정 ID·리전은 공개 값이고,
    /// 운영자가 "지금 어느 계정을 보고 있나" 를 화면에서 확인해야 한다.
    pub aws_account_id: String,
    pub aws_region: String,
    /// 즉시 실행 요청과 런타임 사실. 리더 루프와 공유한다 (`crate::control`).
    pub controls: Arc<crate::control::Controls>,
    /// 정지 스코프. **저장소가 진실이므로 어느 워커에서 눌러도 같은 상태가 된다.**
    pub pause: Arc<crate::control::PauseState>,
    /// CloudWatch 메트릭. 자격증명이 없으면 조회가 실패하고 **빈 값 + 경고 로그**가 된다
    /// (503 이 아니다 — 다른 값은 계속 보여야 한다).
    pub metrics: Arc<crate::api::metrics::MetricsService>,
    /// Enhanced Monitoring OS 지표. CloudWatch **Logs** 를 화면이 열렸을 때만 읽는다.
    pub os_metrics: Arc<crate::api::os_metrics::OsMetricsService>,
    /// 이 워커의 식별자. 감사 로그와 화면 표시용.
    pub worker_id: String,
    /// 운영자가 화면에서 바꾸는 설정. **저장소가 진실이므로 워커 전체에 적용된다.**
    pub settings: Arc<crate::settings_state::SettingsState>,
    /// 운영 설정의 리전 목록이 비었을 때 실제로 탐색되는 리전 (`aws.target_regions`).
    ///
    /// **화면이 이 값을 알아야 한다** — 설정이 비어 있을 때 "그럼 어디를 보고 있나" 의
    /// 답이 이것이고, 리전 선택기의 항목도 여기서 나온다.
    pub discovery_fallback_regions: Vec<String>,
    /// AI 튜닝 서비스. **`None` 이면 이 워커가 대상 DB·모델에 닿을 수 없는 구성이다**
    /// (자격증명이 없다) — 그때는 422 로 거부하고 화면이 사유를 말한다.
    pub tuning: Option<Arc<crate::tuning::TuningService>>,
    /// 락·트랜잭션 스냅샷. 튜닝과 같은 이유로 `None` 이면 422 다.
    pub locks: Option<Arc<crate::locks::LockService>>,
    /// 파일 설정이 **인증 끄기**를 허용하는가 (`api.allow_auth_disable`).
    ///
    /// 두 곳의 명시적 허용이 필요하다: 이 값과 운영 설정(`auth.mode = off`).
    /// 한 곳으로 끌 수 있게 하면 실수 한 번으로 인증이 사라진다.
    pub allow_auth_disable: bool,
    /// Cognito 토큰 검증기 (M5).
    ///
    /// **`None` 이면 Cognito 로 들어올 수 없다.** 그 사실이 `/api/auth/config` 의
    /// `cognito_ready` 로 화면에 나가고, 설정에서 `cognito` 를 골라도 토큰 방식으로
    /// 떨어진다. 스텁으로 통과시키면 인증이 있는 것처럼 보이면서 없는 상태가 된다.
    pub cognito: Option<Arc<crate::api::cognito::CognitoVerifier>>,
    /// 모니터링 계정 부트스트랩 (M3).
    ///
    /// **`None` 이면 이 워커에 Secrets Manager 자격증명이 없다** — 계정을 만들 수
    /// 없고, 화면은 수동 스크립트 경로를 안내한다. 스텁으로 통과시키지 않는 것은
    /// `tuning`·Cognito 와 같은 판단이다.
    pub bootstrap: Option<Arc<crate::bootstrap::BootstrapService>>,
    /// 이 프로세스가 수집 루프를 도는가 (`role` 이 collector·all).
    ///
    /// **즉시 탐색·백필은 `false` 면 받지 않는다.** 그 요청은 프로세스 원자값을
    /// 세우는 것이라 `role=api` 워커에서 눌러도 수집 워커는 모른다 — 성공을
    /// 돌려주면 화면이 "돌린다" 고 거짓말한다. 정지는 저장소를 거치므로 제약이 없다.
    pub runs_collector: bool,
}

pub fn router(state: ApiState) -> axum::Router {
    axum::Router::new()
        .route("/api/auth/config", get(auth_config))
        .route("/api/aws/info", get(aws_info))
        .route("/api/slow-queries", get(list_slow_queries))
        .route("/api/queries/{id}", get(get_query))
        .route("/api/queries/{id}/plan", get(get_query_plan))
        .route("/api/queries/{id}/markdown", get(get_query_markdown))
        .route("/api/plans", get(list_plans))
        .route("/api/digests", get(list_digests))
        .route("/api/statistics", get(instance_statistics))
        .route("/api/statistics/users", get(user_statistics))
        .route("/api/instances", get(list_instances))
        .route(
            "/api/instances/{id}/start",
            axum::routing::post(instance_start),
        )
        .route("/api/instances/{id}/bootstrap", get(bootstrap::capability))
        .route(
            "/api/instances/{id}/bootstrap/plan",
            axum::routing::post(bootstrap::plan),
        )
        .route(
            "/api/instances/{id}/bootstrap/apply",
            axum::routing::post(bootstrap::apply),
        )
        .route("/api/metrics/fleet", get(metrics_fleet))
        .route("/api/metrics/instance/{id}", get(metrics_instance))
        .route("/api/instances/{id}/locks", get(locks::get_locks))
        .route(
            "/api/instances/{id}/os-metrics",
            get(os_metrics::get_os_metrics),
        )
        .route("/api/collector/status", get(collector_status))
        .route("/api/collector/pause", axum::routing::post(collector_pause))
        .route(
            "/api/collector/resume",
            axum::routing::post(collector_resume),
        )
        .route("/api/discovery/run", axum::routing::post(discovery_run))
        .route("/api/backfill/run", axum::routing::post(backfill_run))
        .route(
            "/api/settings",
            get(settings::get_settings).put(settings::put_settings),
        )
        .route(
            "/api/queries/{id}/tuning",
            get(tuning::get_tuning).post(tuning::post_tuning),
        )
        .route("/api/ws", get(ws::handler))
        .with_state(state)
}

/// 실제로 적용 중인 로그인 방식.
///
/// 도메인 규칙([`dbmon_core::settings::AuthSettings::effective_mode`])에 **어댑터 사실**을
/// 하나 더 씌운다: Cognito 설정이 불완전하면 그 방식을 고를 수 없다. 이 판정을 core
/// 안에 두면 "코드가 배선됐는가" 를 도메인이 알아야 한다.
///
/// # 검증기가 없을 때 토큰으로 **내려가지 않는다**
///
/// 처음에는 `state.cognito.is_none()` 이면 `Token` 을 돌려줬다. 그게 **권한 상승
/// 경로**다(교차 리뷰 3차): Cognito 로 전환한 배포에 `http.auth_token` 이 남아 있으면,
/// 검증기 조립이 실패하는 순간 그 토큰이 전 환경 admin 으로 통과한다.
///
/// 구분해야 하는 두 상황이 있다:
///
/// | 상황 | 판정 | 이유 |
/// |---|---|---|
/// | 설정이 **불완전** (풀 ID·클라이언트 ID 없음) | `Token` | 운영자가 아직 전환하지 않았다 |
/// | 설정은 완전한데 **검증기가 없다** | `Cognito` (→ 거부) | 운영자가 전환했다. 내려가면 상승이다 |
///
/// 첫 줄은 `AuthSettings::effective_mode` 가 이미 처리한다. 이 함수는 두 번째만 본다.
fn effective_auth_mode(
    state: &ApiState,
    settings: &dbmon_core::settings::AppSettings,
) -> dbmon_core::settings::AuthModeSetting {
    // **검증기가 없어도 `Cognito` 를 유지한다.** `auth_by_mode` 가 `NotConfigured` 로
    // 거부하고, 화면은 `cognito_ready: false` 로 사유를 말한다.
    //
    // 저장 시점에 거부하므로(`settings::put_settings`) 이 상태는 배포가 Cognito 를
    // 쓰던 중 검증기 조립이 실패한 경우에만 생긴다 — 그때 토큰으로 내려가면 상승이다.
    settings.auth.effective_mode(state.allow_auth_disable)
}

/// 설정 캐시가 **낡았을 때** 적용할 모드.
///
/// # 왜 원자 플래그를 없앴나 (교차 리뷰 4차)
///
/// 처음에는 "Cognito 를 한 번이라도 봤으면 영구히 Cognito" 인 한 방향 플래그였다.
/// 그러면 **Cognito 를 시험해 본 뒤 토큰으로 정상 롤백한 배포가 잠긴다** — 설정
/// 저장소가 죽는 순간 다시 Cognito 로 판정되고 공유 토큰 사용자가 들어올 수 없다.
///
/// 필요한 것은 "마지막으로 **권위 있게** 읽은 모드" 이고, 그건 캐시가 이미 들고 있다.
/// [`SettingsState::cached`] 는 조회 실패 때 마지막 값을 유지한다.
///
/// # `off` 는 **낡은 캐시로 살아남지 못한다**
///
/// `cached()` 를 인증 판정에 쓰는 것이 위험한 이유가 그것이다: `off` 가 캐시된 워커에서
/// 인증을 다시 켠 뒤 저장소가 죽으면 익명 admin 이 무기한 계속된다. 그래서 여기서는
/// **`Token` 과 `Cognito` 만** 돌려주고 `off` 는 `Token` 으로 접는다.
fn stale_fallback_mode(state: &ApiState) -> dbmon_core::settings::AuthModeSetting {
    use dbmon_core::settings::AuthModeSetting as M;
    let cached = state.settings.cached();
    match cached.auth.mode {
        // 설정이 완전할 때만 Cognito 로 본다 — 불완전하면 들어올 수단이 없다.
        M::Cognito if cached.auth.cognito.is_complete() => M::Cognito,
        _ => M::Token,
    }
}

/// API 오류. **내부 사정을 노출하지 않는다.**
///
/// `Debug` 는 테스트가 코드·상태 매핑을 검증하는 데 쓴다. 응답 본문은
/// [`IntoResponse`] 가 만들고 `Debug` 를 쓰지 않는다.
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    code: &'static str,
    /// 코드로 부족할 때 함께 주는 구조화된 사실.
    ///
    /// **자유 서술이 아니라 화면이 소비할 값만** 담는다(어느 필드가 왜 틀렸는가).
    /// 내부 오류 메시지를 여기 실으면 그게 곧 정보 노출이다.
    detail: Option<serde_json::Value>,
}

impl ApiError {
    pub(crate) fn new(status: StatusCode, code: &'static str) -> Self {
        Self {
            status,
            code,
            detail: None,
        }
    }

    pub(crate) fn with_body(
        status: StatusCode,
        code: &'static str,
        detail: serde_json::Value,
    ) -> Self {
        Self {
            status,
            code,
            detail: Some(detail),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut body = serde_json::json!({ "error": self.code });
        if let (Some(detail), Some(obj)) = (self.detail, body.as_object_mut()) {
            // 최상위에 펼친다 — `{error, problems}` 가 화면이 읽기 쉬운 모양이다.
            if let Some(fields) = detail.as_object() {
                for (k, v) in fields {
                    obj.insert(k.clone(), v.clone());
                }
            } else {
                obj.insert("detail".into(), detail);
            }
        }
        (self.status, Json(body)).into_response()
    }
}

/// 토큰 하나로 인증 문맥을 만든다. **HTTP 와 WS 가 같은 함수를 쓴다.**
///
/// # 왜 한 곳이어야 하는가
///
/// 처음에는 HTTP 만 운영 설정의 "인증 없음" 을 봤다. 그러면 인증을 끈 배포에서
/// **화면은 열리는데 실시간 스트림만 죽는다** — WS 는 `authenticate` 를 직접 불러
/// 토큰을 요구했기 때문이다. 반쯤 동작하는 상태가 가장 나쁘다.
///
/// # 캐시는 **신선할 때만** 문을 연다
///
/// 요청 경로에서 설정 저장소를 때리지 않으므로 캐시를 본다. 그런데 `cached()` 는 조회
/// 실패 때 마지막 값을 유지한다 — 그건 탐색 범위에는 맞지만 **인증에는 위험하다**:
/// `off` 가 캐시된 워커에서 인증을 다시 켠 뒤 저장소가 죽으면 익명 admin 접근이
/// 무기한 계속된다(교차 리뷰가 critical 로 잡았다).
///
/// 그래서 [`SettingsState::cached_fresh`] 를 쓴다. 캐시가 비었거나(기동 직후) TTL 이
/// 지났으면 **인증이 켜진 쪽으로 떨어진다.** 방향이 이래야 한다: 모르면 닫는다.
///
/// # 수단은 **모드가 고른다** — 순서대로 시도하지 않는다
///
/// 인증 수단이 셋이다: (1) 인증 없음 (2) 토큰(로컬·공유) (3) Cognito.
///
/// 처음에는 "토큰을 먼저 시도하고 실패하면 Cognito" 로 썼다. 전환 중에 화면이 닫히지
/// 않게 하려는 의도였는데, **그러면 전환이 끝나지 않는다**: `auth.mode = cognito` 로
/// 바꿔도 배포 설정에 남아 있는 `http.auth_token` 이 여전히 전 환경 admin 으로
/// 통과한다. 사람마다 권한을 나누려고 Cognito 를 붙였는데 옆문이 열려 있는 상태다
/// (교차 리뷰가 두 번 critical 로 잡았다).
///
/// 그래서 **실효 모드가 수단을 하나로 정한다** ([`auth_by_mode`]):
///
/// | 실효 모드 | 받는 자격증명 |
/// |---|---|
/// | `off` | 없음 (익명 admin, 두 곳의 명시적 허용이 필요) |
/// | `token` | 로컬 우회·발급 토큰·공유 토큰 |
/// | `cognito` | Cognito 액세스 토큰 **only** |
///
/// [`effective_auth_mode`] 가 Cognito 설정이 불완전하거나 검증기가 없으면 이미
/// `token` 으로 떨어뜨린다 — 즉 "Cognito 를 골랐는데 들어올 방법이 없다" 는 상태가
/// 만들어지지 않는다. 전환은 설정을 되돌리면 즉시 풀린다.
pub(crate) async fn context_from_token(
    state: &ApiState,
    token: Option<&str>,
) -> Result<AuthContext, auth::AuthError> {
    use dbmon_core::settings::AuthModeSetting as M;

    let now_ms = SystemClock.now_ms();
    let fresh = state.settings.cached_fresh(now_ms);

    // **설정을 한 번도 읽지 못했으면 거부한다** (교차 리뷰 5차).
    //
    // `cached()` 는 그때 **기본값**을 준다 — 그리고 기본 모드는 `Token` 이다. 저장된
    // 모드가 Cognito 인 배포에서 새 워커가 뜨면, 첫 읽기가 끝나기 전에 온 요청이
    // 남아 있는 공유 토큰을 admin 으로 승인한다.
    //
    // "모르면 닫는다" 가 이 함수의 규칙이고, 여기가 그 규칙이 가장 필요한 자리다.
    // `/readyz` 가 같은 사실을 보고하므로(`auth_mode_supported`) ECS·ALB 가 이 워커로
    // 트래픽을 보내지 않는다.
    //
    // # 로컬 우회는 **예외다** (교차 리뷰 6차)
    //
    // `dev` + 루프백 우회는 **배포 사실**에서 나오고 설정을 보지 않는다. 게이트가
    // 그것까지 막으면 로컬 개발에서 설정 저장소가 느릴 때 화면을 못 쓴다 — 그리고
    // 그 경로에는 새어 나갈 공유 토큰이 없다(우회는 토큰이 없을 때만 적용된다).
    if fresh.is_none() && !state.settings.is_loaded() && !state.policy.allows_local_bypass() {
        return Err(auth::AuthError::NotConfigured);
    }

    // 캐시가 낡았으면 **마지막으로 권위 있게 읽은 모드**를 쓴다
    // ([`stale_fallback_mode`]). `off` 는 그 경로로 살아남지 못한다.
    let mode = match fresh.as_ref() {
        Some(s) => effective_auth_mode(state, s),
        None => stale_fallback_mode(state),
    };

    // 낡은 캐시로는 Cognito 검증에 필요한 `iss`·`client_id` 를 신뢰할 수 없다.
    // 그래도 `cached()` 의 값을 쓴다 — 그것이 마지막으로 저장된 사실이고, 틀렸다면
    // `iss` 대조가 거부한다(통과시키는 방향으로 틀리지 않는다).
    let settings_for_verify = fresh.clone().or_else(|| {
        if mode == M::Cognito {
            Some(state.settings.cached())
        } else {
            None
        }
    });

    auth_by_mode(
        &state.policy,
        state.cognito.as_deref(),
        token,
        mode,
        settings_for_verify.as_ref(),
        now_ms,
    )
    .await
}

/// 모드가 정한 **하나의** 수단으로 인증한다.
///
/// `context_from_token` 에서 분리한 이유는 **테스트 가능성**이다. 앞의 함수는
/// `ApiState` 전체와 설정 캐시를 요구하지만, 이 함수는 모드를 인자로 받으므로
/// "Cognito 모드에서 공유 토큰이 통과하는가" 를 직접 확인할 수 있다.
///
/// 그 확인이 없어서 이 결함이 **두 번** 살아남았다: 1차 교차 리뷰가 지적했고, 내가
/// 고쳤다고 보고했지만 실제로는 편집이 반영되지 않았고, 그 위에 쓴 테스트는
/// `effective_mode` 값만 봤기 때문에 통과했다. 2차 리뷰가 다시 잡았다.
pub(crate) async fn auth_by_mode(
    policy: &AuthPolicy,
    verifier: Option<&cognito::CognitoVerifier>,
    token: Option<&str>,
    mode: dbmon_core::settings::AuthModeSetting,
    settings: Option<&dbmon_core::settings::AppSettings>,
    now_ms: dbmon_core::time::EpochMs,
) -> Result<AuthContext, auth::AuthError> {
    use dbmon_core::settings::AuthModeSetting as M;
    match mode {
        M::Off => Ok(auth::no_auth_context()),
        // **토큰 모드에서는 Cognito 를 시도하지 않는다.** 그 반대도 마찬가지다.
        M::Token => authenticate(policy, token),
        M::Cognito => {
            // 검증기나 설정이 없으면 거부한다. `ApiState` 전체가 아니라 이 둘만
            // 받는 이유는 **테스트가 이 함수를 직접 부를 수 있어야** 해서다 —
            // 소스 문자열을 검사하는 테스트로는 배선을 확인할 수 없다(교차 리뷰 4차).
            let (Some(verifier), Some(settings)) = (verifier, settings) else {
                return Err(auth::AuthError::NotConfigured);
            };
            let Some(verification) = cognito::Verification::from_settings(&settings.auth.cognito)
            else {
                return Err(auth::AuthError::NotConfigured);
            };
            let Some(jwt) = token else {
                return Err(auth::AuthError::Missing);
            };
            verifier.authenticate(jwt, &verification, now_ms).await
        }
    }
}

/// `Authorization: Bearer …` 에서 토큰을 뽑고 인증한다.
pub(crate) async fn context_of(
    state: &ApiState,
    headers: &HeaderMap,
) -> Result<AuthContext, ApiError> {
    let bearer = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|t| !t.is_empty());

    context_from_token(state, bearer)
        .await
        .map_err(|e| ApiError::new(e.status(), "unauthorized"))
}

/// 프론트가 로그인 방식을 알기 위한 엔드포인트.
///
/// **이것만 인증 없이 답한다** — 로그인하기 전에 물어야 하는 정보다.
/// 비밀은 담지 않는다(클라이언트 ID·도메인은 공개 값이다).
async fn auth_config(State(state): State<ApiState>) -> Json<serde_json::Value> {
    // **토큰 값을 담지 않는다.** 인증 전에 답하는 엔드포인트이므로 여기에
    // 토큰을 실으면 인증이 없는 것과 같다. 화면은 URL 이나 로그에서 받는다.
    //
    // **운영 설정을 반영한다.** 인증을 끈 배포에서 화면이 "토큰을 넣어라" 를 보여주면
    // 사용자는 있지도 않은 토큰을 찾는다.
    let settings = state.settings.load(SystemClock.now_ms()).await;
    let effective = effective_auth_mode(&state, &settings);
    let mode = match effective {
        dbmon_core::settings::AuthModeSetting::Off => "off",
        dbmon_core::settings::AuthModeSetting::Cognito => "cognito",
        // **"토큰 방식" 안에 서로 다른 상황이 넷 있다.** 하나로 묶으면 화면이 틀린
        // 안내를 한다 — ECS 배포에 "도커 로그에서 토큰을 찾아라" 를 말하는 식이다.
        dbmon_core::settings::AuthModeSetting::Token => {
            let p = &state.policy;
            if p.allows_local_bypass() {
                "local-dev"
            } else if p.dev_token.is_some() {
                "local-token"
            } else if p.shared_token.is_some() {
                "shared-token"
            } else {
                // 들어올 방법이 없다. 화면이 "토큰을 찾아라" 대신 "배포 설정에
                // 넣어라" 를 말해야 한다 — 찾을 토큰이 존재하지 않는다.
                "unconfigured"
            }
        }
    };
    let c = &settings.auth.cognito;
    Json(serde_json::json!({
        "mode": mode,
        // 검증기가 배선됐고 설정도 완전한가. **둘 다여야 참이다.**
        "cognito_configured": state.cognito.is_some() && c.is_complete(),
        // 로그인 화면을 만들 재료. **공개 값이다** — 브라우저가 로그인 전에 알아야 한다.
        "cognito": {
            "user_pool_id": c.user_pool_id,
            "client_id": c.client_id,
            "region": c.effective_region(),
            "domain": c.domain,
        },
        "deployment_env": state.policy.deployment_env.as_str(),
    }))
}

#[derive(Debug, serde::Deserialize)]
pub struct ListParams {
    limit: Option<usize>,
    cursor: Option<String>,
    /// 인스턴스 id. 없으면 등록부 전체를 훑는다.
    instance: Option<String>,
    /// 인스턴스 **이름 조각**. 여러 대를 한 묶음으로 본다(`orders` → `orders-*`).
    instance_like: Option<String>,
    from_ms: Option<i64>,
    to_ms: Option<i64>,
    env: Option<String>,
}

async fn list_slow_queries(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Query(p): Query<ListParams>,
) -> Result<Json<ListResponse>, ApiError> {
    let ctx = context_of(&state, &headers).await?;
    let now_ms = SystemClock.now_ms();

    let limit = p.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);

    // **환경 스코프를 여기서 교집합한다.** 요청이 무엇을 요구하든 사용자의
    // 스코프 밖은 볼 수 없다.
    let requested_envs: Vec<Env> = match p.env.as_deref() {
        Some(e) => vec![
            parse_env(e).ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "invalid_env"))?,
        ],
        None => Env::ALL.to_vec(),
    };
    let allowed_envs = ctx.scope_intersection(&requested_envs);
    if allowed_envs.is_empty() {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "env_not_allowed"));
    }

    // **커서를 검증한다.** 필터는 요청에서 다시 유도해 해시를 비교한다 —
    // 커서에 담긴 필터를 그대로 쓰면 위 스코프 검사가 건너뛰어진다.
    let filters = list_filters_hash(&p, limit);
    let seek = match p.cursor.as_deref() {
        Some(raw) => {
            let c = cursor::Cursor::decode(raw, &state.cursor_key, &ctx.subject, &filters, now_ms)
                .map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "invalid_cursor"))?;
            Some(
                cursor::Position::parse(&c.position)
                    .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "invalid_cursor"))?,
            )
        }
        None => None,
    };

    // **재개하면 커서가 들고 온 창을 쓴다.** 요청의 `from`/`to` 는 무시한다 —
    // 커서는 서명돼 있으므로 창을 넓힐 수 없고, 여기서 `checked_range` 로 다시 검사한다.
    // 1페이지는 요청값(없으면 최근 24시간)으로 창을 정한다.
    let range = match &seek {
        Some(s) => checked_range(s.from_ms, s.to_ms)?,
        None => {
            let to_ms = p.to_ms.unwrap_or(now_ms);
            let from_ms = p.from_ms.unwrap_or(to_ms - DEFAULT_RANGE_MS);
            checked_range(from_ms, to_ms)?
        }
    };

    // **재개하면 읽을 구간의 위쪽을 커서 시점으로 좁힌다.**
    //
    // 저장소는 정렬 키로도 상한을 받지만(`before`), 날짜 파티션 목록은 구간에서 나온다.
    // 좁히지 않으면 커서보다 새로운 날의 파티션을 매 페이지 다시 질의하고 — 결과는 전부
    // 빈 응답이다 — 파티션 예산(`MAX_PARTITION_QUERIES`)을 그만큼 헛되게 쓴다.
    //
    // 필터 해시는 **요청 파라미터**로 위에서 계산했으므로 이 좁힘이 해시를 바꾸지 않는다.
    let read_range = match &seek {
        Some(s) => checked_range(range.from_ms(), s.started_at_ms)?,
        None => range,
    };

    // **인스턴스마다 같은 몫을 읽고 전역 정렬한다.**
    //
    // 예전에는 인스턴스를 순회하며 상한에 닿으면 중단했다. 그러면 등록부 순서가
    // 앞선 인스턴스가 상한을 다 먹고, **뒤 인스턴스의 더 새로운 행이 통째로 빠진다** —
    // 정렬은 그 뒤에 하므로 화면은 그 사실을 알 수 없다.
    //
    // 재개할 때 한 자리를 더 요청한다. 저장소가 재개 지점을 포함해 돌려주므로 커서
    // 자신이 한 자리를 먹고, 그러면 `has_more` 판정용 여분이 사라져 마지막 페이지에서
    // "더 있다" 를 잘못 말한다(눌러 보면 0건인 버튼).
    let extra = 1 + usize::from(seek.is_some());
    let got = collect_views(
        &state,
        &ctx,
        &ReadFilter {
            allowed: &allowed_envs,
            instance: p.instance.as_deref(),
            instance_like: p.instance_like.as_deref(),
        },
        read_range,
        // 하나 더 읽어 "더 있다" 를 정확히 판정한다. `>` 만 쓰면 정확히 상한일 때
        // `has_more=false` 가 되어 마지막 페이지가 끝인 것처럼 보인다.
        limit + extra,
        limit + extra,
        seek.as_ref(),
    )
    .await?;
    let mut items = got.views;

    let mut has_more = got.truncated || items.len() > limit;
    items.truncate(limit);
    let total = items.len();

    // **빈 페이지에서 멈춘다.** 같은 밀리초·같은 스레드에 인스턴스마다 행이 있어 전부
    // 걸러지면 이 페이지는 0건인데 `truncated` 는 참일 수 있다. 그때 커서를 다시 주면
    // 같은 커서가 돌아와 화면이 무한히 "더 보기" 를 누른다.
    //
    // ponytail: 그 경우 여기서 끝낸다. 천장은 **극단적 동시 시작에서 한 페이지 일찍
    // 끝날 수 있다**는 것이고, 무한 루프보다 그쪽이 낫다. 정확히 하려면 재개 지점을
    // 인스턴스별로 들고 있어야 하고 그러면 커서가 인스턴스 수에 비례해 커진다.
    if seek.is_some() && items.is_empty() {
        has_more = false;
    }

    // 마지막 행이 다음 페이지의 시작점이다. **`has_more` 일 때만 발급한다** —
    // 빈 커서나 끝난 커서를 주면 화면이 한 번 더 헛되게 묻는다.
    let next_cursor = has_more.then(|| items.last()).flatten().map(|v| {
        cursor::Cursor {
            sub: ctx.subject.clone(),
            filters_hash: filters.clone(),
            position: cursor::Position {
                // **좁힌 읽기 구간이 아니라 창 전체를 담는다.** 좁힌 쪽을 담으면 창이
                // 페이지마다 줄어들어 열이 스스로를 잘라먹는다.
                from_ms: range.from_ms(),
                to_ms: range.to_ms(),
                started_at_ms: v.started_at_ms,
                thread_id: v.thread_id,
                instance_id: v.instance_id.clone(),
            }
            .encode(),
            expires_at_ms: now_ms + cursor::CURSOR_TTL_MS,
        }
        .encode(&state.cursor_key)
    });

    Ok(Json(ListResponse {
        items,
        next_cursor,
        has_more,
        total,
        // 화면이 진행 중 경과 시간을 브라우저 시계로 계산하므로 기준을 함께 준다.
        server_now_ms: SystemClock.now_ms(),
    }))
}

async fn get_query(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<SlowQueryView>, ApiError> {
    let ctx = context_of(&state, &headers).await?;
    // `TryFrom<String>` 이 형식을 검증한다 — 임의 문자열로 키를 만들 수 없다.
    let record_id = dbmon_core::ids::RecordId::try_from(id)
        .map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "invalid_record_id"))?;

    let found = state
        .store
        .get(&record_id)
        .await
        .map_err(|_| ApiError::new(StatusCode::BAD_GATEWAY, "store_unavailable"))?
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "not_found"))?;

    // **환경 스코프를 상세 조회에도 적용한다.** 목록에서 걸러도 id 를 알면
    // 직접 조회할 수 있으므로, 여기서 다시 확인해야 한다.
    if !ctx.is_env_allowed(found.env) {
        // 존재 여부를 알리지 않는다.
        return Err(ApiError::new(StatusCode::NOT_FOUND, "not_found"));
    }
    Ok(Json(SlowQueryView::from_record(&found, &ctx)))
}

/// 인스턴스 목록 행.
///
/// 참조 대시보드의 `RDS Instance Management` 표가 요구하는 열을 담는다 —
/// 태그(수집 대상 분류의 근거), 엔드포인트, 생성 시각, 실시간 수집 여부.
#[derive(Debug, serde::Serialize)]
struct InstanceView {
    id: String,
    /// 마지막 성분(RDS 식별자). 표에서 계정·리전을 반복하지 않기 위해.
    name: String,
    env: String,
    /// 태그에서 유도한 환경. **사용자 지정이 있으면 `env` 와 다르다** — 화면이
    /// "태그는 dev 인데 prd 로 지정됨" 을 설명할 수 있어야 한다.
    env_from_tags: String,
    env_override: Option<String>,
    state: String,
    engine: String,
    engine_version: String,
    endpoint: Option<String>,
    port: u16,
    instance_class: Option<String>,
    /// 할당 스토리지(GiB). **RDS 전용.** 화면이 `FreeStorageSpace` 를 퍼센트로 바꾸는 분모다.
    allocated_storage_gb: Option<i32>,
    /// Enhanced Monitoring 주기(초). 0 은 꺼짐, `null` 은 아직 탐색 전.
    monitoring_interval_secs: Option<i32>,
    cluster_id: Option<String>,
    is_cluster_writer: bool,
    iam_auth_enabled: bool,
    vpc_id: Option<String>,
    availability_zone: Option<String>,
    /// **수집 대상인가.** 참조 대시보드의 `REAL-TIME` 열과 같은 뜻이다.
    collectible: bool,
    tags: std::collections::BTreeMap<String, String>,
    first_seen_ms: i64,
    last_seen_ms: i64,
    /// 탐색에서 사라진 시각. 있으면 화면이 "삭제됨" 으로 표시한다.
    deleted_at_ms: Option<i64>,
    cert_valid_till_ms: Option<i64>,
}

async fn list_instances(
    State(state): State<ApiState>,
    headers: HeaderMap,
) -> Result<Json<Vec<InstanceView>>, ApiError> {
    let ctx = context_of(&state, &headers).await?;
    let all = dbmon_core::ports::InstanceRegistry::list(&*state.registry)
        .await
        .map_err(|_| ApiError::new(StatusCode::BAD_GATEWAY, "store_unavailable"))?;

    Ok(Json(
        all.iter()
            .filter(|i| ctx.is_env_allowed(i.env.effective))
            .map(instance_view)
            .collect(),
    ))
}

/// 등록부 레코드 → 화면 뷰.
///
/// **함수로 뽑아 둔다.** 목록과 "수집 시작" 응답이 각자 매핑하면 한쪽만 필드를 놓치고,
/// 그러면 버튼을 누른 직후의 행만 다른 값을 보여준다.
fn instance_view(i: &dbmon_core::instance::Instance) -> InstanceView {
    InstanceView {
        id: i.id.as_str().to_string(),
        name: i
            .id
            .as_str()
            .rsplit('/')
            .next()
            .unwrap_or(i.id.as_str())
            .to_string(),
        env: i.env.effective.as_str().to_string(),
        env_from_tags: i.env.from_tags.as_str().to_string(),
        env_override: i.env.override_value.map(|e| e.as_str().to_string()),
        state: i.state.as_str().to_string(),
        engine: format!("{:?}", i.engine).to_lowercase(),
        engine_version: i.engine_version.raw.clone(),
        endpoint: i.endpoint.clone(),
        port: i.port,
        instance_class: i.instance_class.clone(),
        allocated_storage_gb: i.allocated_storage_gb,
        monitoring_interval_secs: i.monitoring_interval_secs,
        cluster_id: i.cluster_id.as_ref().map(|c| c.as_str().to_string()),
        is_cluster_writer: i.is_cluster_writer,
        iam_auth_enabled: i.iam_auth_enabled,
        vpc_id: i.vpc_id.clone(),
        availability_zone: i.availability_zone.clone(),
        collectible: i.is_collectible(),
        tags: i.tags.clone(),
        first_seen_ms: i.first_seen_ms,
        last_seen_ms: i.last_seen_ms,
        deleted_at_ms: i.deleted_at_ms,
        cert_valid_till_ms: i.cert_valid_till_ms,
    }
}

/// 조회 대상 인스턴스를 정한다.
async fn self_instances(
    state: &ApiState,
    requested: Option<&str>,
    name_like: Option<&str>,
) -> Result<Vec<dbmon_core::instance::Instance>, ApiError> {
    let all = dbmon_core::ports::InstanceRegistry::list(&*state.registry)
        .await
        .map_err(|_| ApiError::new(StatusCode::BAD_GATEWAY, "store_unavailable"))?;
    let like = name_like.map(str::trim).filter(|s| !s.is_empty());
    Ok(all
        .into_iter()
        .filter(|i| requested.is_none_or(|want| i.id.as_str() == want))
        .filter(|i| like.is_none_or(|pat| name_matches(i.id.identifier(), pat)))
        .collect())
}

/// 인스턴스 **이름**에 패턴이 들어 있나 (대소문자 무시).
///
/// # 왜 서버에서 거르는가
///
/// 화면에서 이름 조각으로 여러 인스턴스를 묶어 보려면 그 집합이 **읽기 상한을
/// 나눠 갖는 단위**여야 한다. 클라이언트에서 걸러내면 서버는 등록부 전체에 몫을
/// 뿌리므로, `orders-*` 5대를 보려는데 상한은 500대에 나뉘어 정작 그 5대의 최근
/// 데이터가 빠진다([`collect_views`] 의 균등 분배).
///
/// # 왜 이름만 보는가
///
/// `InstanceId` 는 `계정/리전/이름` 이다. 전체를 매칭하면 `ap-northeast-2` 같은 조각이
/// 모든 인스턴스에 걸려 필터가 아무 일도 하지 않는다.
fn name_matches(identifier: &str, pattern: &str) -> bool {
    // ASCII 소문자 비교로 충분하다 — RDS 식별자는 `[a-z0-9-]` 다.
    identifier
        .to_ascii_lowercase()
        .contains(&pattern.to_ascii_lowercase())
}

fn parse_env(s: &str) -> Option<Env> {
    Env::ALL.iter().copied().find(|e| e.as_str() == s)
}

// ═════════════════════════════════════════════════════════════════════════════
// 다이제스트·통계·실행계획 (M0-12 화면이 요구하는 조회 경로)
//
// 참조 구현(`my_slow_query_scraper`)은 MongoDB 에 월간 다이제스트를 따로 쌓아 두고
// 화면에 냈다. 여기서는 **이미 저장된 실행 레코드를 조회 시점에 접는다** — 같은 표를
// 만들 수 있고, 수집 경로에 새 쓰기를 추가하지 않는다. 천장은 [`MAX_AGGREGATE_SCAN`].
// ═════════════════════════════════════════════════════════════════════════════

/// 배포 사실. 화면 머리말이 "어느 계정·리전을 보고 있나" 를 말하려면 필요하다.
async fn aws_info(
    State(state): State<ApiState>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    // **인증을 요구한다.** 계정 ID 는 비밀이 아니지만 인증 없이 답할 이유도 없다
    // (`/api/auth/config` 만 그 예외를 갖는다).
    let _ctx = context_of(&state, &headers).await?;
    Ok(Json(serde_json::json!({
        "account_id": state.aws_account_id,
        "region": state.aws_region,
        "deployment_env": state.policy.deployment_env.as_str(),
    })))
}

#[derive(Debug, serde::Deserialize)]
pub struct AggregateParams {
    /// `YYYY-MM`. 주면 그 달 전체를 본다(KST 기준). `from_ms`/`to_ms` 보다 우선한다.
    month: Option<String>,
    from_ms: Option<i64>,
    to_ms: Option<i64>,
    instance: Option<String>,
    /// 인스턴스 **이름 조각**. 여러 대를 한 묶음으로 집계한다(`orders` → `orders-*`).
    instance_like: Option<String>,
    env: Option<String>,
    /// **접을 레코드 수의 상한이다** — 반환 행 수가 아니다.
    ///
    /// `/api/slow-queries` 의 `limit` 은 페이지 크기라서 이름이 겹치면 `?limit=10` 이
    /// "10건만 집계" 로 읽히고, 그러면 통계가 조용히 틀린다. 그래서 `scan` 이다.
    scan: Option<usize>,
}

/// 집계 응답 공통 머리. **천장에 걸렸는지 말한다.**
#[derive(Debug, serde::Serialize)]
struct AggregateEnvelope<T> {
    items: Vec<T>,
    /// 접기에 쓴 실행 레코드 수.
    scanned: usize,
    /// 상한에 걸려 일부만 접었다. 화면이 이 사실을 표시해야 한다.
    truncated: bool,
    from_ms: i64,
    to_ms: i64,
    /// `month` 파라미터로 조회한 경우 그 값.
    month: Option<String>,
}

/// KST 기준 월 경계.
///
/// 왜 KST 인가: 이 프로젝트의 리포트 시간대 기본값이 `Asia/Seoul` 이고, 참조
/// 대시보드도 KST 로 월을 잘랐다. **UTC 로 자르면 매월 초 9시간이 이전 달로 간다.**
fn month_range(month: &str) -> Option<TimeRange> {
    use time::{Date, Month, PrimitiveDateTime, Time, UtcOffset};

    let (y, m) = month.split_once('-')?;
    let year: i32 = y.parse().ok()?;
    let mon = Month::try_from(m.parse::<u8>().ok()?).ok()?;
    // `start` 가 먼저 연도를 검증하므로 아래 `year + 1` 은 넘치지 않는다.
    let start = Date::from_calendar_date(year, mon, 1).ok()?;
    let end = match mon {
        Month::December => Date::from_calendar_date(year + 1, Month::January, 1),
        _ => Date::from_calendar_date(year, mon.next(), 1),
    }
    .ok()?;
    let kst = UtcOffset::from_hms(9, 0, 0).ok()?;
    let kst_midnight =
        |d: Date| to_epoch_ms(PrimitiveDateTime::new(d, Time::MIDNIGHT).assume_offset(kst));
    // **끝을 1ms 당긴다.** `TimeRange` 와 DynamoDB `BETWEEN` 은 양끝을 포함하므로,
    // 다음 달 0시를 그대로 두면 정확히 그 시각의 레코드가 **두 달에 모두** 잡힌다.
    TimeRange::new(kst_midnight(start), kst_midnight(end) - 1)
}

/// 집계 파라미터 → 시간 범위.
fn aggregate_range(p: &AggregateParams, now_ms: i64) -> Result<TimeRange, ApiError> {
    if let Some(month) = p.month.as_deref() {
        return month_range(month)
            .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "invalid_month"));
    }
    let to_ms = p.to_ms.unwrap_or(now_ms);
    let from_ms = p.from_ms.unwrap_or(to_ms - DEFAULT_RANGE_MS);
    checked_range(from_ms, to_ms)
}

/// 조회·집계가 **공유하는 단 하나의 읽기 경로**. 뷰를 거치므로 리터럴 통제를
/// 우회할 수 없다.
///
/// # 왜 인스턴스마다 같은 몫인가
///
/// 등록부 순서대로 읽고 천장에서 멈추면 **바쁜 인스턴스 하나가 천장을 다 먹고**
/// 다른 인스턴스의 더 새로운 데이터가 통째로 빠진다. 그 뒤에 정렬해도 없는 행은
/// 나타나지 않는다 — 통계가 조용히 한 인스턴스만 반영한다.
///
/// # 환경 판정은 **요청 교집합**으로 한다
///
/// `allowed` 는 `사용자 스코프 ∩ 요청 env` 다. 레코드를 사용자 스코프로만 검사하면
/// `?env=dev` 를 줬는데 prd 레코드가 섞인다(환경이 바뀐 인스턴스의 과거 행).
///
/// # 균등 분배만으로는 표본이 왜곡된다 (그래서 재분배가 있다)
///
/// 균등 분배는 굶기지는 않지만 **몫이 1까지 줄 수 있다**(500대에 천장 501). 그러면
/// 바쁜 1대가 만든 최근 50건을 요청했는데 그 중 1건만 보이고, 나머지 자리는 다른
/// 인스턴스의 오래된 최신값이 채운다 — 표는 "최신순" 이라고 말하면서 가운데가 빈다.
/// 그래서 **몫을 꽉 채운 인스턴스에만 남은 예산을 다시 나눠 준다.** 한 번으로는
/// 부족하다 — 재분배받은 쪽이 덜 채우면 그 남은 몫이 또 놀기 때문에
/// [`MAX_REDISTRIBUTE_ROUNDS`] 회까지 반복한다. 무한히 돌리지 않는 이유는
/// 요청 하나가 저장소를 계속 때리지 않아야 하기 때문이다.
async fn collect_views(
    state: &ApiState,
    ctx: &AuthContext,
    filter: &ReadFilter<'_>,
    range: TimeRange,
    per_instance: usize,
    ceiling: usize,
    // 페이지 재개 지점. 집계 경로는 페이지를 넘기지 않으므로 `None` 이다.
    seek: Option<&cursor::Position>,
) -> Result<Collected, ApiError> {
    let allowed = filter.allowed;
    let before = seek.map(|s| s.order_key());
    let instances = self_instances(state, filter.instance, filter.instance_like).await?;
    if instances.is_empty() {
        return Ok(Collected {
            views: Vec::new(),
            truncated: false,
            range,
        });
    }
    let ids: Vec<_> = instances.iter().map(|i| i.id.clone()).collect();

    // ① 파티션 예산에 맞춰 구간을 좁힌다.
    let (range, clipped) = clip_to_partition_budget(range, ids.len());
    let mut truncated = clipped;

    // ② 1차: 천장을 균등 분배.
    let mut share = even_share(ceiling, ids.len(), per_instance);
    let mut rows = read_share(state, &ids, range, share, before.as_deref()).await?;
    let mut asked = vec![share; ids.len()];

    // ③ 꽉 채운 인스턴스에만 남은 예산을 재분배한다. **한 번으로는 부족하다** —
    //    재분배받은 쪽이 덜 채우면 그 몫이 또 남는다.
    for _ in 0..MAX_REDISTRIBUTE_ROUNDS {
        let used: usize = rows.iter().map(Vec::len).sum();
        // 몫을 꽉 채운 것들. **`asked[i]` 로 본다** — 라운드마다 몫이 달라진다.
        let hungry: Vec<usize> = (0..rows.len())
            .filter(|&i| rows[i].len() >= asked[i])
            .collect();
        let Some(bigger) = redistributed(ceiling, used, hungry.len(), share, per_instance) else {
            break;
        };
        // 최신순이므로 더 큰 limit 의 결과는 앞 라운드의 상위집합이다 — 이어 붙이지 않고 갈아낀다.
        let hungry_ids: Vec<_> = hungry.iter().map(|&i| ids[i].clone()).collect();
        // **버릴 앞 라운드 결과를 미리 놓는다.** 안 그러면 새 결과를 받는 동안 두 벌이
        // 함께 메모리에 있고, 집계 천장(2만 건)에서 그건 그대로 두 배다.
        for &slot in &hungry {
            rows[slot] = Vec::new();
        }
        let refetched = read_share(state, &hungry_ids, range, bigger, before.as_deref()).await?;
        for (&slot, found) in hungry.iter().zip(refetched) {
            rows[slot] = found;
            asked[slot] = bigger;
        }
        share = bigger;
    }

    let mut views = Vec::new();
    for (found, want) in rows.iter().zip(&asked) {
        // 몫을 꽉 채웠다는 것은 더 있다는 뜻이다. 저장소가 1MB 페이지를 따라가므로
        // (`list_by_instance`) 이 판정이 성립한다.
        if found.len() >= *want {
            truncated = true;
        }
        views.extend(
            found
                .iter()
                // **요청 교집합으로 검사한다.** 사용자 스코프만 보면 `?env=dev` 에
                // prd 행이 섞이고(환경이 바뀐 인스턴스의 과거 행), 인스턴스의 현재
                // 환경만 보면 그 반대로 볼 수 있는 행이 빠진다.
                .filter(|q| allowed.contains(&q.env))
                // 저장소는 재개 지점을 **포함**해 돌려준다(같은 순서 키가 인스턴스마다
                // 하나씩 있을 수 있어서다). 커서 자신과 그보다 앞인 행을 여기서 뗀다 —
                // 안 떼면 매 페이지 첫 행이 앞 페이지 마지막 행과 겹친다.
                .filter(|q| {
                    seek.is_none_or(|s| s.is_before(&q.list_order_key(), q.instance_id.as_str()))
                })
                .map(|q| SlowQueryView::from_record(q, ctx)),
        );
    }

    // **같은 실행이 두 행으로 온 것을 접는다.** 저장소 경합으로 항목이 둘 생길 수
    // 있고(실측), 그대로 내보내면 표가 두 줄·통계가 두 배·유령 줄이 영원히 진행 중이다.
    let (deduped, collapsed) = aggregate::dedupe_executions(views);
    let mut views = deduped;
    if collapsed > 0 {
        // **조용히 접지 않는다.** 이 수가 0 이 아니면 저장소에 쌍둥이가 있다는 뜻이고,
        // 그건 조회가 고칠 수 없는 별도 결함이다.
        tracing::warn!(
            collapsed,
            "같은 record_id 의 행을 접었다 — 저장소에 쌍둥이 항목이 있다"
        );
    }

    // 전역 최신순. 인스턴스별 결과를 이어 붙였으므로 여기서 한 번 맞춘다.
    //
    // **총순서로 정렬한다** — `started_at_ms` 만으로는 같은 밀리초의 순서가 정해지지
    // 않고, 그러면 페이지 경계가 요청마다 흔들려 행이 중복되거나 사라진다.
    // 정렬 키는 저장소 정렬 키와 같은 사전순이다([`list_order_key`]).
    views.sort_by_cached_key(sort_position);
    if views.len() > ceiling {
        views.truncate(ceiling);
        truncated = true;
    }
    Ok(Collected {
        views,
        truncated,
        range,
    })
}

/// 어디를 읽을지 정하는 필터.
///
/// 인자 수를 줄이려는 것만이 아니다 — **세 값은 함께 움직인다.** 환경 스코프를 좁히면
/// 인스턴스 집합이 바뀌고, 이름 조각은 그 집합을 다시 좁힌다. 따로 넘기면 호출부가
/// 하나를 빼먹어도 컴파일이 통과한다(실제로 `env` 만 넘기고 `instance_like` 를 잊는
/// 실수를 이 구조가 막는다).
struct ReadFilter<'a> {
    /// `사용자 스코프 ∩ 요청 env`. 레코드마다 이 집합으로 검사한다.
    allowed: &'a [Env],
    /// 정확한 인스턴스 id.
    instance: Option<&'a str>,
    /// 인스턴스 **이름 조각** — 여러 대를 한 묶음으로 본다.
    instance_like: Option<&'a str>,
}

/// 읽기 결과. **좁힌 구간을 함께 돌려준다** — 이게 없으면 8일치 표본을 화면이
/// "이번 달" 이라고 이름 붙인다(4라운드 지적). 조사 도구에서 구간 표시는 데이터의
/// 일부가 아니라 데이터의 정의다.
struct Collected {
    views: Vec<SlowQueryView>,
    /// 천장이나 파티션 예산에 걸려 **일부만** 읽었다.
    truncated: bool,
    /// 실제로 읽은 구간. 요청 구간과 다를 수 있다.
    range: TimeRange,
}

/// 1차 몫. **인스턴스가 많으면 1까지 준다** — 그 자체가 정상이고, 표본 왜곡은
/// [`redistributed`] 가 되돌린다.
fn even_share(ceiling: usize, instances: usize, per_instance: usize) -> usize {
    // `clamp` 은 min > max 면 패닉한다. 지금 호출부는 둘 다 1 이상이지만, 상한을
    // 0 으로 넘기는 호출이 생기면 조회 하나가 프로세스를 죽인다.
    (ceiling / instances.max(1)).clamp(1, per_instance.max(1))
}

/// 2차 몫. 1차에서 몫을 꽉 채운 인스턴스가 있고 예산이 남았을 때만 값이 있다.
///
/// 이 산술이 바로 왜곡의 원인이었다 — 500대에 천장 501이면 1차 몫이 **1** 이라
/// 바쁜 1대가 만든 최근 50건 중 1건만 표에 오른다. 남은 500을 바쁜 쪽에 몰아주면
/// 활동이 몇 대에 몰린 실제 상황에서 정확한 답이 나온다.
fn redistributed(
    ceiling: usize,
    used: usize,
    hungry: usize,
    share: usize,
    per_instance: usize,
) -> Option<usize> {
    if hungry == 0 || used >= ceiling {
        return None;
    }
    let bigger = (share + (ceiling - used) / hungry).min(per_instance);
    (bigger > share).then_some(bigger)
}

/// 목록 필터의 해시. 커서를 이 해시에 묶어 **필터 바꿔치기로 스코프를 우회하지 못하게** 한다.
///
/// # 시간 구간은 넣지 않는다
///
/// 처음에는 넣었다. 그래서 **커서가 한 번도 쓰이지 못했다** — `to_ms` 의 기본값이 `now_ms`
/// 라 요청마다 해시가 달라지고 2페이지가 전부 `invalid_cursor` 였다(실배포에서 확인). 단위
/// 테스트도 프론트 테스트도 이걸 놓쳤다: 둘 다 핸들러의 **파라미터 기본값**을 거치지 않았다.
///
/// 구간은 대신 커서가 들고 다닌다([`cursor::Position`]). 서명돼 있으므로 넓힐 수 없고,
/// 되돌린 구간은 `checked_range` 로 다시 검사한다. **권한에 걸리는 필터(`env`)는 여기 남는다.**
///
/// 핸들러와 테스트가 같은 함수를 쓴다 — 해시 입력이 갈리면 그게 곧 이 결함이다.
fn list_filters_hash(p: &ListParams, limit: usize) -> String {
    cursor::filters_hash(&[
        ("instance", p.instance.as_deref().unwrap_or("")),
        // **필터가 바뀌면 커서는 무효다.** 빠뜨리면 `orders` 로 만든 커서를 다른
        // 이름 조각에 그대로 쓸 수 있고, 그러면 위치가 다른 집합을 가리킨다.
        ("instance_like", p.instance_like.as_deref().unwrap_or("")),
        ("env", p.env.as_deref().unwrap_or("")),
        ("limit", &limit.to_string()),
    ])
}

/// 목록의 **총순서**: 순서 키 내림, 같으면 인스턴스 id 오름.
///
/// 커서가 이 순서의 한 점을 가리킨다([`cursor::Position`]). 정렬과 커서 판정이 갈리면
/// 페이지 경계에서 행이 중복되거나 사라지므로, 두 곳이 이 함수를 함께 쓴다.
fn sort_position(v: &SlowQueryView) -> (std::cmp::Reverse<String>, String) {
    (
        std::cmp::Reverse(dbmon_core::slow_query::list_order_key(
            v.started_at_ms,
            v.thread_id,
        )),
        v.instance_id.clone(),
    )
}

/// 인스턴스별 조회를 **동시에** 던진다. 순차로 돌면 왕복 지연이 그대로 곱해진다 —
/// 500대 × 5ms 면 응답 하나가 2.5초다. 상한을 두는 이유는 저장소 조절(throttle)이다.
async fn read_share(
    state: &ApiState,
    ids: &[dbmon_core::ids::InstanceId],
    range: TimeRange,
    limit: usize,
    before: Option<&str>,
) -> Result<Vec<Vec<dbmon_core::slow_query::SlowQuery>>, ApiError> {
    use futures::stream::{StreamExt, TryStreamExt};

    // **`id` 와 저장소를 각 future 로 옮긴다.** 참조를 빌리는 클로저로 쓰면 상위
    // 랭크 수명(HRTB)이 맞지 않아 핸들러가 `Send` 를 잃는다 — 컴파일러가 route 등록
    // 지점에서 그걸 알려준다.
    let tasks: Vec<_> = ids
        .iter()
        .map(|id| {
            let store = Arc::clone(&state.store);
            let id = id.clone();
            let before = before.map(str::to_string);
            async move {
                store
                    .list_by_instance(&id, range, limit, before.as_deref())
                    .await
                    .map_err(|_| ApiError::new(StatusCode::BAD_GATEWAY, "store_unavailable"))
            }
        })
        .collect();

    futures::stream::iter(tasks)
        // **순서를 유지한다.** 호출부가 인덱스로 인스턴스를 되찾으므로 `buffer_unordered`
        // 를 쓰면 결과가 다른 인스턴스에 붙는다.
        .buffered(READ_CONCURRENCY)
        .try_collect()
        .await
}

/// 파티션 예산에 맞춰 구간을 좁힌다. **최신 쪽을 남긴다** — 조사 도구에서 과거를
/// 남기고 현재를 버리는 것은 거의 항상 틀린 선택이다.
///
/// 파티션은 `인스턴스 × 날짜` 다. 400일 구간을 500대에 물으면 20만 회 질의가 되고,
/// 그건 **인증된 사용자 한 명이 저장소를 마비시킬 수 있다는 뜻이다.** 구간 상한
/// ([`MAX_RANGE_DAYS`])만으로는 인스턴스 수가 곱해지는 것을 막지 못한다.
fn clip_to_partition_budget(range: TimeRange, instances: usize) -> (TimeRange, bool) {
    const DAY_MS: i64 = 86_400_000;
    // 파도 수로 나눈다 — 재분배 라운드가 같은 파티션을 다시 읽는다.
    let max_days = (MAX_PARTITION_QUERIES / READ_WAVES / instances.max(1)).max(1) as i64;
    let to_day = range.to_ms().div_euclid(DAY_MS);
    let parts = to_day - range.from_ms().div_euclid(DAY_MS) + 1;
    if parts <= max_days {
        return (range, false);
    }
    let from_ms = (to_day - (max_days - 1)) * DAY_MS;
    match TimeRange::new(from_ms, range.to_ms()) {
        Some(clipped) => (clipped, true),
        // 좁히기가 실패하면(있을 수 없다) 원본을 쓴다 — 조용히 빈 결과를 주지 않는다.
        None => (range, false),
    }
}

/// 집계 파라미터에서 `사용자 스코프 ∩ 요청 env` 를 구한다.
fn allowed_envs_of(ctx: &AuthContext, env: Option<&str>) -> Result<Vec<Env>, ApiError> {
    let requested: Vec<Env> = match env {
        Some(e) => {
            vec![
                parse_env(e)
                    .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "invalid_env"))?,
            ]
        }
        None => Env::ALL.to_vec(),
    };
    let allowed = ctx.scope_intersection(&requested);
    if allowed.is_empty() {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "env_not_allowed"));
    }
    Ok(allowed)
}

/// 집계 호출부의 공통 준비 — 스코프·몫.
async fn collect_for_aggregate(
    state: &ApiState,
    ctx: &AuthContext,
    p: &AggregateParams,
    range: TimeRange,
) -> Result<Collected, ApiError> {
    let allowed = allowed_envs_of(ctx, p.env.as_deref())?;
    let ceiling = p.scan.unwrap_or(MAX_AGGREGATE_SCAN).min(MAX_AGGREGATE_SCAN);
    collect_views(
        state,
        ctx,
        &ReadFilter {
            allowed: &allowed,
            instance: p.instance.as_deref(),
            instance_like: p.instance_like.as_deref(),
        },
        range,
        AGGREGATE_PAGE,
        ceiling,
        // 집계는 구간 전체를 한 번에 접는다 — 페이지를 넘기지 않는다.
        None,
    )
    .await
}

async fn list_digests(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Query(p): Query<AggregateParams>,
) -> Result<Json<AggregateEnvelope<aggregate::DigestRow>>, ApiError> {
    let ctx = context_of(&state, &headers).await?;
    let range = aggregate_range(&p, SystemClock.now_ms())?;
    let got = collect_for_aggregate(&state, &ctx, &p, range).await?;
    let (views, truncated) = (got.views, got.truncated);
    Ok(Json(AggregateEnvelope {
        items: aggregate::digest_rows(&views),
        scanned: views.len(),
        truncated,
        // **좁힌 구간을 보고한다.** 요청한 구간을 그대로 돌려주면 8일치 표본이
        // 화면에서 "이번 달" 이 된다(4라운드 지적).
        from_ms: got.range.from_ms(),
        to_ms: got.range.to_ms(),
        month: p.month.clone(),
    }))
}

async fn instance_statistics(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Query(p): Query<AggregateParams>,
) -> Result<Json<AggregateEnvelope<aggregate::InstanceStats>>, ApiError> {
    let ctx = context_of(&state, &headers).await?;
    let range = aggregate_range(&p, SystemClock.now_ms())?;
    let got = collect_for_aggregate(&state, &ctx, &p, range).await?;
    let (views, truncated) = (got.views, got.truncated);
    Ok(Json(AggregateEnvelope {
        items: aggregate::instance_stats(&views),
        scanned: views.len(),
        truncated,
        // **좁힌 구간을 보고한다.** 요청한 구간을 그대로 돌려주면 8일치 표본이
        // 화면에서 "이번 달" 이 된다(4라운드 지적).
        from_ms: got.range.from_ms(),
        to_ms: got.range.to_ms(),
        month: p.month.clone(),
    }))
}

async fn user_statistics(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Query(p): Query<AggregateParams>,
) -> Result<Json<AggregateEnvelope<aggregate::UserStats>>, ApiError> {
    let ctx = context_of(&state, &headers).await?;
    let range = aggregate_range(&p, SystemClock.now_ms())?;
    let got = collect_for_aggregate(&state, &ctx, &p, range).await?;
    let (views, truncated) = (got.views, got.truncated);
    Ok(Json(AggregateEnvelope {
        items: aggregate::user_stats(&views),
        scanned: views.len(),
        truncated,
        // **좁힌 구간을 보고한다.** 요청한 구간을 그대로 돌려주면 8일치 표본이
        // 화면에서 "이번 달" 이 된다(4라운드 지적).
        from_ms: got.range.from_ms(),
        to_ms: got.range.to_ms(),
        month: p.month.clone(),
    }))
}

/// 실행계획이 있는 최근 레코드. 참조 대시보드의 `Recent Explain Plans` 표.
async fn list_plans(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Query(p): Query<AggregateParams>,
) -> Result<Json<ListResponse>, ApiError> {
    let ctx = context_of(&state, &headers).await?;
    let range = aggregate_range(&p, SystemClock.now_ms())?;
    let got = collect_for_aggregate(&state, &ctx, &p, range).await?;
    let (mut views, truncated) = (got.views, got.truncated);

    // **플랜이 있는 것만.** 없는 레코드를 섞으면 "플랜을 눌렀는데 아무것도 없다" 가 된다.
    views.retain(|v| v.has_plan);
    // 목록과 **같은 총순서**를 쓴다 — 같은 밀리초의 순서가 요청마다 흔들리면 표가
    // 새로고침마다 미묘하게 다른 순서로 보인다.
    views.sort_by_cached_key(sort_position);
    // 잘렸으면 **그 사실도 `has_more` 다.** 화면이 "플랜이 이게 전부" 로 읽으면 안 된다.
    let capped = views.len() > MAX_LIMIT;
    views.truncate(MAX_LIMIT);
    let total = views.len();
    Ok(Json(ListResponse {
        items: views,
        next_cursor: None,
        has_more: truncated || capped,
        total,
        server_now_ms: SystemClock.now_ms(),
    }))
}

/// 레코드 하나를 읽고 환경 스코프를 검사한다. 상세·플랜·마크다운이 공유한다.
pub(crate) async fn record_for(
    state: &ApiState,
    ctx: &AuthContext,
    id: String,
) -> Result<dbmon_core::slow_query::SlowQuery, ApiError> {
    let record_id = dbmon_core::ids::RecordId::try_from(id)
        .map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "invalid_record_id"))?;
    let found = state
        .store
        .get(&record_id)
        .await
        .map_err(|_| ApiError::new(StatusCode::BAD_GATEWAY, "store_unavailable"))?
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "not_found"))?;
    if !ctx.is_env_allowed(found.env) {
        // 존재 여부를 알리지 않는다.
        return Err(ApiError::new(StatusCode::NOT_FOUND, "not_found"));
    }
    Ok(found)
}

/// 플랜 응답을 만든다. S3 로 오프로드된 본문은 여기서 읽어 채운다.
///
/// **키는 요청이 아니라 레코드에서 온다** — 호출부가 [`record_for`] 로 환경 스코프를 확인한
/// 레코드다. 못 읽으면 응답을 실패시키지 않고 `error` 에 사유를 적는다: 참조 테이블 같은
/// 나머지는 여전히 유효하다.
async fn plan_view(
    blobs: Option<&dyn dbmon_core::ports::PlanBlobStore>,
    record: &dbmon_core::slow_query::SlowQuery,
) -> view::PlanView {
    let view = view::PlanView::from_record(record);
    let Some(key) = view
        .s3_key
        .as_deref()
        .filter(|_| view.normalized_json.is_none())
    else {
        return view;
    };
    let body = match blobs {
        None => Err("s3_not_configured".to_string()),
        Some(_) if !key.starts_with(dbmon_core::slow_query::PLAN_BLOB_PREFIX) => {
            Err("s3_key_invalid".to_string())
        }
        Some(b) => match b.get(key).await {
            Ok(Some(json)) => Ok(json),
            Ok(None) => Err("s3_object_missing".to_string()),
            Err(e) => {
                tracing::warn!(
                    record = %view.record_id,
                    error = %crate::telemetry::Scrubbed(&e),
                    "오프로드된 플랜을 읽지 못했다"
                );
                // `s3:ListBucket` 이 없는 롤에는 S3 가 **없는 객체도 403** 으로 답한다. 거부라고만
                // 적으면 만료된 객체를 두고 IAM 을 뒤지게 된다.
                Err(match e {
                    dbmon_core::error::DomainError::AccessDenied { .. } => {
                        "s3_denied_or_missing".to_string()
                    }
                    e => format!("s3_read_failed:{}", e.code()),
                })
            }
        },
    };
    match body {
        Ok(json) => view::PlanView {
            normalized_json: Some(json),
            ..view
        },
        Err(reason) => view::PlanView {
            error: Some(reason),
            ..view
        },
    }
}

async fn get_query_plan(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<view::PlanView>, ApiError> {
    let ctx = context_of(&state, &headers).await?;
    let found = record_for(&state, &ctx, id).await?;
    Ok(Json(plan_view(state.plan_blobs.as_deref(), &found).await))
}

/// 실행계획을 마크다운으로. 참조 대시보드의 "Download Markdown" 대응.
///
/// **HTML 이 아니라 텍스트다** — 운영자가 티켓·문서에 붙여 쓰는 용도이고,
/// 그래서 서버가 만드는 편이 낫다(브라우저에서 조립하면 화면마다 형식이 갈린다).
async fn get_query_markdown(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    use std::fmt::Write as _;

    let ctx = context_of(&state, &headers).await?;
    let found = record_for(&state, &ctx, id).await?;
    // **뷰를 거친다.** 마크다운도 SQL 을 담으므로 리터럴 통제를 지나야 한다.
    let v = SlowQueryView::from_record(&found, &ctx);

    let mut md = String::new();
    let _ = writeln!(md, "# 슬로우 쿼리 {}", v.record_id);
    let _ = writeln!(md);
    let _ = writeln!(md, "| 항목 | 값 |");
    let _ = writeln!(md, "|---|---|");
    let _ = writeln!(md, "| 인스턴스 | {} ({}) |", v.instance_id, v.env);
    let _ = writeln!(md, "| 상태 | {} |", v.state);
    let _ = writeln!(
        md,
        "| 실행시간 | {} ms ({}) |",
        v.duration_ms, v.duration_source
    );
    let _ = writeln!(md, "| 시작 (epoch ms) | {} |", v.started_at_ms);
    let _ = writeln!(md, "| 스레드 | {} |", v.thread_id);
    let _ = writeln!(
        md,
        "| 스키마 | {} |",
        v.schema_name.as_deref().unwrap_or("-")
    );
    let _ = writeln!(
        md,
        "| DB 사용자 | {} |",
        v.db_user.as_deref().unwrap_or("-")
    );
    let _ = writeln!(md, "| 유형 | {} |", v.statement_type);
    let _ = writeln!(md, "| 다이제스트 | `{}` |", v.app_digest);
    let _ = writeln!(
        md,
        "| 조사 행 / 반환 행 | {} / {} |",
        v.rows_examined.map_or("-".to_string(), |n| n.to_string()),
        v.rows_sent.map_or("-".to_string(), |n| n.to_string())
    );
    let _ = writeln!(md);
    let _ = writeln!(md, "## SQL");
    let _ = writeln!(md);
    match (&v.sql_text, v.sql_redacted_reason) {
        (Some(sql), _) => {
            let _ = writeln!(md, "```sql\n{sql}\n```");
        }
        (None, Some(reason)) => {
            let _ = writeln!(md, "> SQL 이 포함되지 않았다: `{reason}`");
        }
        (None, None) => {
            let _ = writeln!(md, "> SQL 이 없다.");
        }
    }

    let plan = plan_view(state.plan_blobs.as_deref(), &found).await;
    let _ = writeln!(md);
    let _ = writeln!(md, "## 실행계획");
    let _ = writeln!(md);
    if let Some(err) = &plan.error {
        let _ = writeln!(md, "> 수집 실패: `{err}`");
    }
    if let Some(tree) = &plan.tree_text {
        let _ = writeln!(md, "```text\n{tree}\n```");
    }
    if let Some(json) = &plan.normalized_json {
        let _ = writeln!(md, "```json\n{json}\n```");
    } else if let Some(key) = &plan.s3_key {
        let _ = writeln!(md, "> 본문은 S3 에 있지만 읽지 못했다: `{key}`");
    } else if plan.error.is_none() {
        let _ = writeln!(md, "> 저장된 계획이 없다.");
    }

    // **저장된 AI 권고를 문서 끝에 붙인다.** 없으면 아무것도 붙이지 않는다 —
    // "권고가 없다" 는 문장을 넣으면 티켓에 붙인 문서마다 그 줄이 남는다.
    if let Some(svc) = state.tuning.as_ref() {
        match svc.stored(&found.record_id).await {
            Ok(Some(advice)) => {
                let _ = writeln!(md);
                md.push_str(&dbmon_core::tuning::render_markdown(&advice));
            }
            Ok(None) => {}
            // 다운로드를 실패시키지 않는다 — 본문은 이미 완성돼 있다.
            Err(e) => tracing::warn!(
                error = %crate::telemetry::Scrubbed(&e),
                "마크다운에 붙일 튜닝 권고를 읽지 못했다"
            ),
        }
    }

    Ok((
        [
            (
                axum::http::header::CONTENT_TYPE,
                "text/markdown; charset=utf-8",
            ),
            (
                axum::http::header::CONTENT_DISPOSITION,
                "attachment; filename=\"slow-query.md\"",
            ),
        ],
        md,
    )
        .into_response())
}

// ═════════════════════════════════════════════════════════════════════════════
// 수집 제어 (참조 구현의 `POST /mysql/start|stop`, `POST /collectors/rds-instances`)
//
// **쓰기 경로다.** 조회는 `viewer` 도 하지만, 수집을 멈추는 것은 관측을 멈추는 것이고
// 그 사이의 슬로우 쿼리는 영구히 없다.
// ═════════════════════════════════════════════════════════════════════════════

/// 전역 수집 조작 권한.
///
/// # 왜 역할만으로는 부족한가
///
/// 이 제어는 **전역이다** — 멈추면 이 워커가 수집하는 모든 인스턴스가 멈춘다.
/// `dev` 스코프만 가진 `operator` 가 누르면 **prd 관측이 멈춘다.** 그래서 역할과
/// 함께 **전 환경 스코프**를 요구한다.
///
/// 스코프별 정지는 [`require_scope_control`] 이 더 좁게 판정한다. 즉시 탐색·백필은
/// 대상을 고를 수 없으므로(수집기 전체를 훑는다) 여전히 이 게이트를 쓴다.
fn require_global_control(ctx: &AuthContext) -> Result<(), ApiError> {
    use dbmon_core::rbac::Role;
    if !matches!(ctx.role, Role::Operator | Role::Admin) {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "role_required"));
    }
    // 스코프가 전 환경을 덮는가. 부분 스코프로 전역 스위치를 누를 수 없다.
    if !Env::ALL.iter().all(|e| ctx.is_env_allowed(*e)) {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "scope_required"));
    }
    Ok(())
}

/// 조작할 수 있는 환경들. **화면이 못 누를 옵션을 비활성화하는 근거다.**
///
/// 역할이 모자라면 빈 목록이다 — "환경은 보이는데 아무것도 못 누른다" 를 화면이
/// 스스로 알 수 있어야 한다.
fn controllable_envs(ctx: &AuthContext) -> Vec<Env> {
    use dbmon_core::rbac::Role;
    if !matches!(ctx.role, Role::Operator | Role::Admin) {
        return Vec::new();
    }
    Env::ALL
        .into_iter()
        .filter(|e| ctx.is_env_allowed(*e))
        .collect()
}

/// 이 스코프를 멈추거나 재개할 권한이 있는가.
///
/// # 왜 전역 게이트를 그대로 쓰지 않는가
///
/// 스코프가 생기면서 "dev 만 멈춘다" 가 표현 가능해졌다. `dev` 스코프 operator 에게
/// 그걸 금지할 이유가 없다 — 그 사람은 이미 dev 데이터를 다 볼 수 있다. 반대로
/// **전체(`*`) 는 여전히 전 환경 스코프를 요구한다**: prd 관측이 함께 멈추기 때문이다.
///
/// 인스턴스 스코프는 그 인스턴스의 **적용 환경**으로 판정한다. 등록부에 없는
/// 인스턴스는 `404` 다 — 없는 것을 멈춰 두면 나중에 그 이름으로 인스턴스가 생길 때
/// 조용히 수집되지 않는다.
pub(crate) async fn require_scope_control(
    state: &ApiState,
    ctx: &AuthContext,
    scope: &PauseScope,
) -> Result<(), ApiError> {
    use dbmon_core::rbac::Role;
    if !matches!(ctx.role, Role::Operator | Role::Admin) {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "role_required"));
    }
    let required = match scope {
        // 전체는 전 환경을 덮어야 한다.
        PauseScope::All => return require_global_control(ctx),
        PauseScope::Env(e) => *e,
        PauseScope::Instance(id) => {
            use dbmon_core::ports::InstanceRegistry as _;
            let found = state
                .registry
                .get(id)
                .await
                .map_err(|_| ApiError::new(StatusCode::BAD_GATEWAY, "store_unavailable"))?
                .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "instance_not_found"))?;
            found.env.effective
        }
    };
    if !ctx.is_env_allowed(required) {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "scope_required"));
    }
    Ok(())
}

/// 제어 요청에 **브라우저가 임의 오리진에서 보낼 수 없는 헤더**를 요구한다.
///
/// # 왜 필요한가
///
/// 로컬 개발에서는 루프백 바인드면 **토큰 없이 통과**한다(그게 그 모드의 목적이다).
/// 그러면 개발자가 방문한 아무 웹페이지가 `fetch("http://127.0.0.1:8080/api/collector/pause",
/// {method:"POST"})` 로 **수집을 멈출 수 있다** — 응답은 CORS 로 못 읽지만 부작용은
/// 이미 일어난다. 전형적인 CSRF 다.
///
/// 커스텀 헤더는 크로스 오리진에서 **preflight 를 통과해야** 보낼 수 있고, 우리는
/// CORS 를 열지 않으므로 preflight 가 실패한다. 그래서 이 헤더 하나가 방어가 된다.
pub(crate) fn require_control_header(headers: &HeaderMap) -> Result<(), ApiError> {
    if headers.get("x-dbmon-control").is_some() {
        Ok(())
    } else {
        Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "control_header_required",
        ))
    }
}

/// 이 프로세스가 실제로 수집을 도는가.
///
/// **아니면 즉시 실행 요청을 거부한다.** "지금 훑어"·"지금 백필" 은 프로세스 원자값을
/// 세우는 것이므로 `role=api` 워커에서 눌러도 수집 워커는 모른다 — 200 을 돌려주면
/// 화면이 "돌린다" 고 거짓말한다.
///
/// 정지·재개는 이 게이트를 쓰지 않는다. 저장소에 쓰므로 모든 워커가 본다.
fn require_collector_worker(state: &ApiState) -> Result<(), ApiError> {
    if state.runs_collector {
        Ok(())
    } else {
        Err(ApiError::new(StatusCode::CONFLICT, "not_a_collector"))
    }
}

/// 멈춰 있는 스코프 하나. 화면이 칩으로 그린다.
#[derive(Debug, serde::Serialize)]
struct PausedScope {
    /// 정규 키 (`*` · `env:prd` · `id:<account>/<region>/<identifier>`).
    scope: String,
    since_ms: i64,
}

#[derive(Debug, serde::Serialize)]
struct CollectorStatus {
    #[serde(flatten)]
    snapshot: crate::control::ControlSnapshot,
    /// **전체 정지 여부다** (`*` 스코프). 부분 정지는 `paused_scopes` 로 본다 —
    /// 여기에 부분 정지까지 넣으면 "멈췄다" 를 보고 전체가 멈춘 줄 알게 된다.
    paused: bool,
    /// 가장 먼저 멈춘 시각. 부분 정지에서도 "언제부터" 를 말할 수 있어야 한다.
    paused_since_ms: Option<i64>,
    /// 멈춰 있는 스코프 전부(`*` 포함). 키 순서다.
    paused_scopes: Vec<PausedScope>,
    worker_id: String,
    /// 정지 상태가 어디까지 적용되는가. 저장소에 있으므로 **배포 전체**다.
    scope: &'static str,
    /// 이 워커가 수집 루프를 도는가. 즉시 탐색·백필은 여기서만 받는다.
    runs_collector: bool,
    /// **전체(`*`) 를** 조작할 수 있는가. 화면이 "전체" 옵션을 비활성화하는 근거.
    can_control: bool,
    /// 환경·인스턴스 스코프를 조작할 수 있는 환경들. 그 밖은 누르면 403 이다 —
    /// 항상 실패하는 선택지를 보여주지 않으려면 화면이 이걸 알아야 한다.
    controllable_envs: Vec<Env>,
    role: String,
}

fn status_body(state: &ApiState, ctx: &AuthContext, pause: &PauseSet) -> CollectorStatus {
    CollectorStatus {
        snapshot: state.controls.snapshot(),
        paused: pause.is_all_paused(),
        paused_since_ms: pause.earliest_since_ms(),
        paused_scopes: pause
            .entries()
            .map(|(scope, since_ms)| PausedScope {
                scope: scope.to_string(),
                since_ms,
            })
            .collect(),
        worker_id: state.worker_id.clone(),
        scope: "deployment",
        runs_collector: state.runs_collector,
        can_control: require_global_control(ctx).is_ok(),
        controllable_envs: controllable_envs(ctx),
        role: ctx.role.as_str().to_string(),
    }
}

async fn collector_status(
    State(state): State<ApiState>,
    headers: HeaderMap,
) -> Result<Json<CollectorStatus>, ApiError> {
    let ctx = context_of(&state, &headers).await?;
    // **저장소가 진실이다.** 이 워커가 수집기가 아니어도 같은 정지 상태를 말한다.
    let pause = state.pause.load(SystemClock.now_ms()).await;
    Ok(Json(status_body(&state, &ctx, &pause)))
}

/// 정지·재개 요청 본문.
///
/// **기본값을 두지 않는다.** 빈 본문을 "전체" 로 해석하면 오래된 화면이나 잘못된
/// 스크립트가 실수로 전 환경 관측을 멈출 수 있다 — 이 요청은 그만큼 비싸다.
#[derive(Debug, serde::Deserialize)]
struct ScopeBody {
    scope: String,
}

fn parse_scope(body: &ScopeBody) -> Result<PauseScope, ApiError> {
    PauseScope::parse(&body.scope)
        .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "invalid_scope"))
}

/// 스코프를 멈춘다.
///
/// # 왜 `runs_collector` 를 요구하지 않는가
///
/// 정지 상태가 저장소에 있으므로 **어느 워커가 받아도 수집 워커가 다음 tick 에
/// 본다**(최대 `control::CACHE_TTL_MS`). 프로세스 원자값이던 시절에는 `role=api`
/// 워커에서 누르면 화면만 "멈춤" 이 되어 거짓말이었고, 그래서 409 로 거부했다.
async fn collector_pause(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Json(body): Json<ScopeBody>,
) -> Result<Json<CollectorStatus>, ApiError> {
    let ctx = context_of(&state, &headers).await?;
    require_control_header(&headers)?;
    let scope = parse_scope(&body)?;
    require_scope_control(&state, &ctx, &scope).await?;
    let pause = state
        .pause
        .pause(&scope, &ctx.subject, SystemClock.now_ms())
        .await
        .map_err(|_| ApiError::new(StatusCode::BAD_GATEWAY, "store_unavailable"))?;
    // **감사 로그를 남긴다.** 관측이 멈춘 구간은 나중에 반드시 질문거리가 된다.
    tracing::warn!(
        subject = %ctx.subject,
        worker = %state.worker_id,
        scope = %body.scope,
        "수집을 멈췄다 (화면 조작) — 이 스코프의 슬로우 쿼리는 기록되지 않는다"
    );
    Ok(Json(status_body(&state, &ctx, &pause)))
}

async fn collector_resume(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Json(body): Json<ScopeBody>,
) -> Result<Json<CollectorStatus>, ApiError> {
    let ctx = context_of(&state, &headers).await?;
    require_control_header(&headers)?;
    let scope = parse_scope(&body)?;
    require_scope_control(&state, &ctx, &scope).await?;
    let pause = state
        .pause
        .resume(&scope, SystemClock.now_ms())
        .await
        .map_err(|_| ApiError::new(StatusCode::BAD_GATEWAY, "store_unavailable"))?;
    tracing::warn!(
        subject = %ctx.subject,
        worker = %state.worker_id,
        scope = %body.scope,
        "수집을 재개했다 (화면 조작)"
    );
    Ok(Json(status_body(&state, &ctx, &pause)))
}

#[derive(Debug, serde::Serialize)]
struct FleetMetricsResponse {
    rows: Vec<crate::api::metrics::FleetRow>,
    /// **조회가 실패한 `계정/리전`.** 비어 있으면 전부 성공했다.
    ///
    /// 값 `null` 과 조회 실패는 화면에서 구분돼야 한다 — 실패를 빈 값으로만 두면
    /// 모니터링 장애가 "데이터 없음" 으로 읽힌다.
    failed_scopes: Vec<String>,
    /// 이 값들의 조회 주기(초). 화면이 "15분마다 갱신" 을 말할 수 있어야 한다.
    period_secs: i64,
    /// **CloudWatch 는 1~3분 지연된다.** 자체 수집 지표와 나란히 놓으면 값이 어긋나
    /// 보이므로 화면이 그 사실을 적어야 한다.
    lag_note: &'static str,
}

/// 플릿 메트릭 표.
///
/// **엔진별 최소 세트만** 15분 창으로 가져온다([06 §2.3] 비용 설계). 연결 수·QPS 는
/// 여기 없다 — 자체 수집이 더 신선하고 무료이므로 화면이 WS 스냅샷에서 받는다.
async fn metrics_fleet(
    State(state): State<ApiState>,
    headers: HeaderMap,
) -> Result<Json<FleetMetricsResponse>, ApiError> {
    use dbmon_core::ports::InstanceRegistry as _;

    let ctx = context_of(&state, &headers).await?;
    let svc = &state.metrics;

    let all = state
        .registry
        .list()
        .await
        .map_err(|_| ApiError::new(StatusCode::BAD_GATEWAY, "store_unavailable"))?;
    // **스코프 밖 인스턴스는 요청조차 하지 않는다.** 걸러서 표시만 하면 그 인스턴스의
    // 메트릭에 돈을 내면서 아무도 못 본다.
    let visible: Vec<_> = all
        .into_iter()
        .filter(|i| ctx.is_env_allowed(i.env.effective))
        .collect();

    let now_ms = SystemClock.now_ms();
    // 크로스 계정 인스턴스의 메트릭은 **그 계정에서** 읽어야 한다 — 역할 이름이
    // 설정에 있다.
    let discovery = state.settings.load(now_ms).await.discovery;
    let outcome = svc.fleet(&visible, &discovery, now_ms).await;
    Ok(Json(FleetMetricsResponse {
        rows: outcome.rows,
        // **조회 실패를 값 없음과 구분해 알린다.** 빈 값으로만 두면 모니터링 장애가
        // "데이터 없음" 으로 읽힌다.
        failed_scopes: outcome.failed_scopes,
        period_secs: dbmon_core::cw_metrics::FLEET_PERIOD_SECS,
        lag_note: "CloudWatch 는 1~3분 지연된다. 실시간 값은 자체 수집 열을 본다",
    }))
}

#[derive(Debug, serde::Deserialize)]
pub struct MetricRangeParams {
    from_ms: Option<i64>,
    to_ms: Option<i64>,
}

#[derive(Debug, serde::Serialize)]
struct InstanceMetricsResponse {
    /// 페이지 상한에 걸려 **뒤쪽 데이터를 못 읽었는가.**
    truncated: bool,
    /// 조회 자체가 실패했다 (스크럽된 사유). `None` 이면 성공했다.
    ///
    /// **빈 계열과 다르다.** 지표를 내보내지 않는 인스턴스도 계열이 비지만 그건 정상
    /// 이고, 이 값이 있으면 우리가 못 읽은 것이다.
    #[serde(skip_serializing_if = "Option::is_none")]
    failed: Option<String>,
    instance_id: String,
    engine: String,
    series: Vec<crate::api::metrics::MetricSeries>,
    period_secs: i64,
    /// **요청 범위 때문에 period 를 올려 잡았다.** CloudWatch 는 15~63일 전 구간에
    /// 60초를 허용하지 않는다 — 화면이 이걸 표시해야 "왜 해상도가 낮나" 를 답한다.
    period_adjusted: bool,
    from_ms: i64,
    to_ms: i64,
}

/// 인스턴스 상세 메트릭. **엔진에 맞는 전체 세트**를 시계열로.
///
/// 화면을 보고 있을 때만 호출되고 60초 창으로 캐시된다 — 여러 사람이 같은 화면을 봐도
/// 1회만 CloudWatch 를 때린다.
async fn metrics_instance(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(params): Query<MetricRangeParams>,
) -> Result<Json<InstanceMetricsResponse>, ApiError> {
    use dbmon_core::ports::InstanceRegistry as _;

    let ctx = context_of(&state, &headers).await?;
    let svc = &state.metrics;

    let instance_id = dbmon_core::ids::InstanceId::parse(&id)
        .map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "invalid_instance_id"))?;
    let found = state
        .registry
        .get(&instance_id)
        .await
        .map_err(|_| ApiError::new(StatusCode::BAD_GATEWAY, "store_unavailable"))?
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "instance_not_found"))?;
    // 조회 권한은 목록과 같은 규칙이다 — 스코프 밖이면 존재를 알려주지 않는다.
    if !ctx.is_env_allowed(found.env.effective) {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "instance_not_found"));
    }

    let now = SystemClock.now_ms();
    let to_ms = params.to_ms.unwrap_or(now);
    // 기본 3시간. 그 범위는 60초 period 를 쓸 수 있는 구간이다.
    let from_ms = params.from_ms.unwrap_or(to_ms - 3 * 3_600_000);
    let range = checked_range(from_ms, to_ms)?;

    let discovery = state.settings.load(now).await.discovery;
    let out = svc
        .detail(&found, &discovery, range.from_ms(), range.to_ms(), now)
        .await;
    Ok(Json(InstanceMetricsResponse {
        instance_id: found.id.as_str().to_string(),
        engine: format!("{:?}", found.engine).to_lowercase(),
        series: out.series,
        period_secs: out.choice.period_secs,
        period_adjusted: out.choice.adjusted,
        // **못 읽은 것과 값이 없는 것을 구분한다.** 전에는 조회가 실패해도 200 에 빈
        // 계열이 실려 나가서, IAM 거부·스로틀링이 "이 지표를 안 내보내는 인스턴스" 와
        // 같아 보였다. 플릿 경로의 `failed_scopes` 와 같은 역할이다.
        failed: out.failed,
        // **다 읽지 못했으면 말한다.** 긴 구간(400일 × 27메트릭)은 페이지 상한에
        // 걸릴 수 있고, 그때 뒤쪽은 "값이 없는 것" 이 아니라 "안 읽은 것" 이다.
        truncated: out.truncated,
        from_ms: range.from_ms(),
        to_ms: range.to_ms(),
    }))
}

/// **수집을 시작한다** (`Pending` → `Collecting`).
///
/// # 왜 사람이 눌러야 하는가
///
/// 수집 시작은 대상 DB 에 매초 쿼리를 날리기 시작하는 일이다. 탐색이 새 인스턴스를
/// 자동으로 켜면 운영자가 모르는 접속이 생기고, 모니터링 계정이 아직 없으면 실패 로그가
/// 쏟아진다(실측). 그래서 **등록은 자동, 시작은 명시적**이다
/// ([`InstanceState::should_collect`](dbmon_core::instance::InstanceState::should_collect)).
///
/// # 무엇을 켜지 않는가
///
/// `Disabled`(태그 `dbmon:enabled=false`)·`Unsupported`(버전 미달)·`Excluded`(탐색 필터)·
/// `Deleted` 는 **거부한다.** 그 상태의 근거는 AWS 쪽 사실이므로 화면 버튼으로 덮으면
/// 다음 탐색이 되돌린다 — 눌리는데 5분 뒤 풀리는 버튼은 고장으로 읽힌다.
/// 각각 태그·엔진 업그레이드·필터 설정을 고쳐야 한다.
async fn instance_start(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<InstanceView>, ApiError> {
    use dbmon_core::instance::InstanceState as S;
    use dbmon_core::ports::InstanceRegistry as _;

    let ctx = context_of(&state, &headers).await?;
    require_control_header(&headers)?;
    let instance_id = dbmon_core::ids::InstanceId::parse(&id)
        .map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "invalid_instance_id"))?;
    // 정지·재개와 **같은 권한 규칙**을 쓴다 — 그 인스턴스의 환경 권한이 필요하다.
    require_scope_control(&state, &ctx, &PauseScope::Instance(instance_id.clone())).await?;

    let found = state
        .registry
        .get(&instance_id)
        .await
        .map_err(|_| ApiError::new(StatusCode::BAD_GATEWAY, "store_unavailable"))?
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "instance_not_found"))?;

    match found.state {
        // 이미 돌고 있거나 스스로 움직이는 상태다 — 멱등하게 통과시킨다.
        S::Collecting | S::Degraded | S::Unreachable => {}
        S::Pending => {
            state
                .registry
                .set_state(&instance_id, S::Collecting)
                .await
                .map_err(|e| match e {
                    // **그 사이 탐색이 수집 대상에서 뺐다.** 저장소 장애가 아니다 —
                    // `GET` 과 조건부 갱신 사이의 경합이고, 화면은 다시 읽어야 한다.
                    dbmon_core::error::DomainError::Conflict(_) => {
                        ApiError::new(StatusCode::CONFLICT, "state_not_startable")
                    }
                    _ => ApiError::new(StatusCode::BAD_GATEWAY, "store_unavailable"),
                })?;
            // **즉시 반영시킨다.** `reconcile` 은 탐색 주기(기본 5분)에만 도는데,
            // 그때까지 태스크가 안 뜨면 누르고 5분 기다리는 버튼이 된다 — 고장으로 읽힌다.
            //
            // ⚠ 이 요청은 **프로세스 원자값**이다(`Controls`). 워커가 여럿이고 이 요청이
            // 수집 리더가 아닌 워커에 닿으면 반영이 다음 탐색 주기로 밀린다. 상태 자체는
            // 저장소에 있으므로 결과가 틀리지는 않는다 — 늦어질 뿐이다.
            state.controls.request_discovery();
            // **감사 로그를 남긴다.** 대상 DB 에 접속이 시작되는 시점이다.
            tracing::warn!(
                subject = %ctx.subject,
                instance = %instance_id.as_str(),
                "수집을 시작했다 (화면 조작) — 이 인스턴스에 접속이 시작된다"
            );
        }
        // 근거가 AWS 쪽 사실인 상태는 버튼으로 덮지 않는다.
        S::Disabled | S::Unsupported | S::Excluded | S::Deleted => {
            return Err(ApiError::new(StatusCode::CONFLICT, "state_not_startable"));
        }
    }

    // 방금 쓴 상태를 반영해 돌려준다 — 화면이 다시 조회하지 않아도 버튼이 바뀐다.
    let fresh = state
        .registry
        .get(&instance_id)
        .await
        .map_err(|_| ApiError::new(StatusCode::BAD_GATEWAY, "store_unavailable"))?
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "instance_not_found"))?;
    Ok(Json(instance_view(&fresh)))
}

/// 탐색을 즉시 돌린다. 참조 구현의 "인스턴스 수집" 버튼.
async fn discovery_run(
    State(state): State<ApiState>,
    headers: HeaderMap,
) -> Result<Json<CollectorStatus>, ApiError> {
    let ctx = context_of(&state, &headers).await?;
    require_control_header(&headers)?;
    require_global_control(&ctx)?;
    require_collector_worker(&state)?;
    state.controls.request_discovery();
    tracing::info!(subject = %ctx.subject, "탐색을 요청했다 (화면 조작)");
    collector_status(State(state), headers).await
}

/// 슬로우로그 백필을 즉시 돌린다. 참조 구현의 "데이터 수집" 버튼.
///
/// ⚠ **임의 구간을 지정할 수는 없다.** 백필은 체크포인트부터 현재까지를 읽는
/// 구조이고, 지난달을 다시 훑으려면 별도 작업(잡 큐)이 필요하다. 지금 할 수 있는
/// 것은 "다음 주기를 기다리지 말고 지금 돌려라" 다.
async fn backfill_run(
    State(state): State<ApiState>,
    headers: HeaderMap,
) -> Result<Json<CollectorStatus>, ApiError> {
    let ctx = context_of(&state, &headers).await?;
    require_control_header(&headers)?;
    require_global_control(&ctx)?;
    require_collector_worker(&state)?;
    state.controls.request_backfill();
    tracing::info!(subject = %ctx.subject, "백필을 요청했다 (화면 조작)");
    collector_status(State(state), headers).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 오프로드된 본문은 읽어 채우고, 못 읽으면 **응답은 살리고 사유를 적는다.**
    #[tokio::test]
    async fn an_offloaded_plan_is_read_back_or_explained() {
        use dbmon_core::fakes::FakePlanBlobStore;
        use dbmon_core::ports::PlanBlobStore;

        let mut record = crate::store::tests::sample();
        let key = dbmon_core::slow_query::plan_blob_key(&record.record_id, "{}");
        record.plan = dbmon_core::slow_query::PlanBundle {
            s3_key: Some(key.clone()),
            ..Default::default()
        };
        let blobs = FakePlanBlobStore::new();

        let missing = plan_view(Some(&blobs), &record).await;
        assert_eq!(missing.error.as_deref(), Some("s3_object_missing"));

        blobs.put(&key, "{}").await.expect("put");
        let found = plan_view(Some(&blobs), &record).await;
        assert_eq!(found.normalized_json.as_deref(), Some("{}"));
        assert_eq!(found.error, None);

        blobs.deny_gets(true);
        let denied = plan_view(Some(&blobs), &record).await;
        assert_eq!(denied.error.as_deref(), Some("s3_denied_or_missing"));
        blobs.deny_gets(false);

        let unset = plan_view(None, &record).await;
        assert_eq!(unset.error.as_deref(), Some("s3_not_configured"));

        // 접두 밖의 키는 읽지 않는다.
        blobs.put("other/x.json", "{}").await.expect("put");
        record.plan.s3_key = Some("other/x.json".into());
        let outside = plan_view(Some(&blobs), &record).await;
        assert_eq!(outside.error.as_deref(), Some("s3_key_invalid"));
        assert_eq!(outside.normalized_json, None);
    }

    fn ctx(role: dbmon_core::rbac::Role, envs: &[Env]) -> AuthContext {
        AuthContext {
            subject: "tester".into(),
            role,
            env_scope: envs.to_vec(),
            can_see_literals: false,
            claims_version: 1,
        }
    }

    /// 화면이 **누를 수 있는 것만** 제시할 수 있어야 한다.
    ///
    /// 이 목록이 없으면 dev 스코프 사용자에게 `prd` 옵션을 보여주고, 그걸 고르면
    /// 서버가 403 으로 거부한다 — **항상 실패하는 선택지**다(`Filters.tsx` 규칙 1과 같은 이유).
    #[test]
    fn controllable_envs_follows_role_and_scope() {
        use dbmon_core::rbac::Role;
        assert_eq!(
            controllable_envs(&ctx(Role::Operator, &[Env::Dev, Env::Stg])),
            vec![Env::Stg, Env::Dev],
            "Env::ALL 순서를 따른다"
        );
        assert_eq!(
            controllable_envs(&ctx(Role::Admin, &Env::ALL)),
            Env::ALL.to_vec()
        );
        assert!(
            controllable_envs(&ctx(Role::Viewer, &Env::ALL)).is_empty(),
            "역할이 모자라면 빈 목록이다 — 스코프가 있어도 못 누른다"
        );
    }

    /// **본문이 없거나 모르는 키면 거부한다.** 빈 본문을 "전체" 로 접으면 오래된
    /// 화면이나 스크립트가 실수로 전 환경 관측을 멈출 수 있다.
    #[test]
    fn a_scope_body_must_name_a_known_scope() {
        let ok = |s: &str| {
            parse_scope(&ScopeBody { scope: s.into() })
                .map(|x| x.as_key())
                .ok()
        };
        assert_eq!(ok("*"), Some("*".to_string()));
        assert_eq!(ok("env:prd"), Some("env:prd".to_string()));
        let id = "123456789012/ap-northeast-2/orders-prd-01";
        assert_eq!(ok(&format!("id:{id}")), Some(format!("id:{id}")));

        for bad in ["", "all", "env:", "env:prod", "id:nope", "prd"] {
            assert!(ok(bad).is_none(), "{bad} 는 거부해야 한다");
        }
    }

    /// **균등 분배만 쓰면 바쁜 인스턴스의 최근 데이터가 표본에서 사라진다.**
    ///
    /// 500대 등록부에 천장 501이면 1차 몫이 1이다. 그 상태로 끝내면 "최근 50건" 을
    /// 요청한 사람은 바쁜 1대의 1건 + 다른 499대의 오래된 최신값을 본다 — 표는
    /// 최신순이라고 말하면서 가운데가 비어 있고, 화면은 그 사실을 알 수 없다.
    #[test]
    fn a_busy_instance_gets_the_leftover_budget_back() {
        // 1차: 500대에 501을 나누면 1건씩이다.
        assert_eq!(even_share(501, 500, 501), 1);
        // 3대만 데이터가 있었다(각 1건). 남은 498을 그 3대에 몰아준다.
        let bigger = redistributed(501, 3, 3, 1, 501).expect("재분배가 있어야 한다");
        assert_eq!(bigger, 1 + 498 / 3);

        // 전부 꽉 찼으면 남는 예산이 없다 — 2차를 돌리지 않는다(무의미한 재조회 금지).
        assert_eq!(redistributed(501, 501, 500, 1, 501), None);
        // 꽉 채운 인스턴스가 없으면(=다 읽었다) 2차가 없다.
        assert_eq!(redistributed(501, 20, 0, 1, 501), None);
        // 인스턴스별 상한을 넘지 않는다.
        assert_eq!(redistributed(20_000, 0, 1, 5_000, 5_000), None);
        // 인스턴스 하나면 1차부터 인스턴스 상한까지 받는다.
        assert_eq!(even_share(20_000, 1, 5_000), 5_000);
    }

    /// **재분배 한 번으로는 부족하다.**
    ///
    /// 재분배받은 인스턴스가 몫을 덜 채우면 그 남은 몫이 또 놀고, 그 사이 다른
    /// 바쁜 인스턴스의 더 새로운 행이 빠진 채로 표가 그려진다. 라운드를 반복하면
    /// 남는 예산이 실제로 줄어든다 — 그 산술을 고정한다.
    #[test]
    fn each_round_hands_the_still_unused_budget_to_whoever_filled_it() {
        // 100대·천장 500 → 1차 몫 5. 2대만 꽉 채웠고(10건) 나머지는 90건뿐이라 치면
        let share = even_share(500, 100, 500);
        assert_eq!(share, 5);
        let round2 = redistributed(500, 100, 2, share, 500).expect("2라운드");
        assert_eq!(round2, 5 + 200); // 남은 400을 2대가 나눈다

        // 2라운드에서 한 대가 덜 채웠다(합계 300) → 3라운드가 남은 200을 준다.
        let round3 = redistributed(500, 300, 1, round2, 500).expect("3라운드");
        assert_eq!(round3, 205 + 200);
        // 예산을 다 쓰면 멈춘다 — 무의미한 재조회를 하지 않는다.
        assert_eq!(redistributed(500, 500, 1, round3, 500), None);
    }

    /// **일수 상한은 인스턴스 수가 곱해지는 것을 막지 못한다.**
    ///
    /// 400일 × 500대 = 20만 회 질의. 예산을 넘으면 **최신 쪽을 남기고** 자른다 —
    /// 조사 도구에서 과거를 남기고 현재를 버리면 쓸 수 없다.
    #[test]
    fn a_wide_fan_out_clips_the_range_to_the_newest_days() {
        const DAY: i64 = 86_400_000;
        let to = 1_760_000_000_000;
        let long = TimeRange::new(to - 399 * DAY, to).expect("구간");

        // 인스턴스 하나면 예산(4000)이 일수 상한(400)보다 크므로 손대지 않는다.
        let (kept, clipped) = clip_to_partition_budget(long, 1);
        assert!(!clipped);
        assert_eq!(kept.from_ms(), long.from_ms());

        // 500대면 예산이 8일이다. 끝은 그대로, 시작만 당긴다.
        let (cut, clipped) = clip_to_partition_budget(long, 500);
        assert!(clipped, "잘랐으면 잘랐다고 말해야 한다");
        assert_eq!(cut.to_ms(), to);
        let parts = cut.date_parts().len();
        assert_eq!(parts, 8, "파티션 수가 예산 몫과 같아야 한다");
        assert!(cut.from_ms() > long.from_ms());

        // 짧은 구간은 인스턴스가 많아도 그대로다 — 기본 24시간 조회가 잘리면 안 된다.
        let day = TimeRange::new(to - DAY, to).expect("구간");
        let (kept, clipped) = clip_to_partition_budget(day, 500);
        assert!(!clipped);
        assert_eq!(kept.from_ms(), day.from_ms());
    }

    /// **이름 조각으로 여러 대를 묶는다.** 계정·리전 조각에는 걸리지 않아야 한다.
    ///
    /// 전체 `InstanceId`(`계정/리전/이름`)를 매칭하면 `ap-northeast-2` 같은 조각이 모든
    /// 인스턴스에 걸려 필터가 아무 일도 하지 않는다 — 그건 필터가 있다고 믿게 만드는
    /// 쪽이 더 나쁘다.
    #[test]
    fn a_name_fragment_groups_instances_without_matching_account_or_region() {
        assert!(name_matches("orders-prd-01", "orders"));
        assert!(name_matches("orders-prd-02", "orders"));
        assert!(
            name_matches("ORDERS-PRD-01", "orders"),
            "대소문자를 무시한다"
        );
        assert!(name_matches("orders-prd-01", "PRD"));
        assert!(!name_matches("billing-prd-01", "orders"));
        // 이름 안의 조각이면 어디든 걸린다(접두만이 아니다).
        assert!(name_matches("api-orders-01", "orders"));
        // 계정·리전은 `identifier()` 에 없으므로 애초에 매칭 대상이 아니다.
        assert!(!name_matches("orders-prd-01", "ap-northeast-2"));
        assert!(!name_matches("orders-prd-01", "123456789012"));
    }

    #[test]
    fn limit_is_clamped_to_a_sane_range() {
        // 상한을 넘겨도 잘린다 — 클라이언트가 1만 건을 요구할 수 없다.
        assert_eq!(usize::MAX.clamp(1, MAX_LIMIT), MAX_LIMIT);
        assert_eq!(0usize.clamp(1, MAX_LIMIT), 1);
    }

    /// **필터 해시가 벽시계에 의존하면 커서는 한 번도 쓰이지 못한다.**
    ///
    /// 실배포에서 2페이지가 전부 `invalid_cursor` 였다. `to_ms` 기본값이 `now_ms` 였고 그게
    /// 해시에 들어가 있었다 — 같은 요청을 1초 뒤에 보내면 다른 해시가 나온다. 페이지네이션
    /// 테스트도 프론트 테스트도 이걸 놓쳤다(둘 다 핸들러의 파라미터 기본값을 안 거쳤다).
    ///
    /// 그래서 **해시 입력에 시각이 없다**는 것을 여기서 못 박는다.
    #[test]
    fn the_filters_hash_does_not_depend_on_the_wall_clock() {
        let params = |from: Option<i64>, to: Option<i64>| ListParams {
            limit: Some(50),
            cursor: None,
            instance: Some("acct/region/db".into()),
            instance_like: None,
            from_ms: from,
            to_ms: to,
            env: Some("dev".into()),
        };
        // 요청이 구간을 주지 않았을 때 핸들러가 넣는 것은 `now_ms` 다 — 그게 해시에
        // 들어가면 같은 필터가 매 초 다른 해시를 낸다.
        assert_eq!(
            list_filters_hash(&params(None, None), 50),
            list_filters_hash(&params(Some(1), Some(2)), 50),
            "구간이 해시에 섞였다 — 커서가 다음 요청에서 무효가 된다"
        );
        // 권한에 걸리는 필터는 반드시 남아야 한다.
        let mut other = params(None, None);
        other.env = Some("prd".into());
        assert_ne!(
            list_filters_hash(&params(None, None), 50),
            list_filters_hash(&other, 50),
            "env 가 해시에서 빠졌다 — 커서로 다른 환경을 읽을 수 있다"
        );
        // 페이지 크기가 바뀌면 위치의 뜻이 달라진다.
        assert_ne!(
            list_filters_hash(&params(None, None), 50),
            list_filters_hash(&params(None, None), 100)
        );
    }

    /// **페이지네이션이 모든 행을 정확히 한 번 낸다.**
    ///
    /// `MAX_LIMIT` 은 페이지 크기이고 천장이 아니다 — 커서로 그 뒤까지 간다. 이 테스트가
    /// 없으면 경계에서 행이 중복되거나 사라지는 것을 아무도 모른다(둘 다 조용하다).
    ///
    /// 함정 세 개를 데이터에 심어 뒀다:
    ///
    /// | 함정 | 심은 행 |
    /// |---|---|
    /// | 사전순 ≠ 숫자순 | 같은 ms 의 `thread_id` 6·50, 그리고 99·100 |
    /// | 인스턴스 간 동률 | 같은 `(ms, thread_id)` 를 A·B 양쪽에 |
    /// | 구간을 커서 시점으로 좁혀도 그 ms 의 동률이 살아야 한다 | 위 동률이 마지막 ms 에 |
    ///
    /// 저장소는 **프로덕션 구현 중 하나**(페이크)를 그대로 쓴다. 순회 규칙을 테스트가
    /// 다시 쓰면 어댑터만 틀렸을 때 통과한다.
    #[tokio::test]
    async fn paging_covers_every_row_exactly_once() {
        use dbmon_core::fakes::FakeSlowQueryStore;
        use dbmon_core::ids::{InstanceId, RecordId};
        use dbmon_core::ports::SlowQueryStore;
        use dbmon_core::slow_query::{
            CaptureSource, DurationSource, LiteralPolicy, SlowQuery, SlowQueryState,
        };

        const T: i64 = 1_787_000_000_000;

        fn inst(name: &str) -> InstanceId {
            InstanceId::new("123456789012", "ap-northeast-2", name).expect("id")
        }

        fn rec(instance: &InstanceId, thread_id: u64, started_at_ms: i64) -> SlowQuery {
            SlowQuery {
                record_id: RecordId::new(instance, thread_id, started_at_ms),
                instance_id: instance.clone(),
                cluster_id: None,
                env: Env::Dev,
                engine: dbmon_core::instance::Engine::Mysql,
                engine_version: "8.4.6".into(),
                state: SlowQueryState::Finalized,
                thread_id,
                schema_name: None,
                db_user: None,
                db_host: None,
                started_at_ms,
                started_at_ms_precise: None,
                ended_at_ms: Some(started_at_ms + 3_000),
                captured_at_ms: started_at_ms + 3_100,
                duration_ms: 3_000,
                duration_source: DurationSource::Span,
                sql_text: Some("SELECT 1".into()),
                sql_text_truncated: false,
                sql_text_lossy: false,
                literal_policy: LiteralPolicy::Masked,
                literal_policy_at_ms: started_at_ms,
                app_digest: "d".into(),
                digest_algo_version: 1,
                mysql_digest: None,
                statement_type: dbmon_normalize::StatementType::Select,
                is_nested: false,
                stats: Default::default(),
                plan: Default::default(),
                capture_source: CaptureSource::Processlist,
                owner_worker: None,
                owner_epoch: None,
                last_seen_at_ms: None,
                abandoned_reason: None,
                long_running: false,
                lock_wait: None,
            }
        }

        let (a, b) = (inst("inst-a"), inst("inst-b"));
        let store = FakeSlowQueryStore::new();
        // (인스턴스, thread_id, ms) — 넣는 순서는 결과에 영향을 주지 않아야 한다.
        let rows = [
            (&a, 6u64, T),
            (&a, 50, T),
            (&a, 42, T),
            (&b, 42, T),
            (&b, 7, T - 1),
            (&a, 100, T - 2),
            (&b, 99, T - 2),
        ];
        for (instance, thread_id, ms) in rows {
            store
                .upsert_merged(&rec(instance, thread_id, ms))
                .await
                .expect("저장");
        }

        // 기대 순서 — 순서 키 사전순 내림, 동률이면 인스턴스 id 오름.
        // 사전순이라 `#6` > `#50` > `#42` 이고 `#99` > `#100` 이다.
        let expected: Vec<String> = [
            (&a, 6u64, T),
            (&a, 50, T),
            (&a, 42, T),
            (&b, 42, T),
            (&b, 7, T - 1),
            (&b, 99, T - 2),
            (&a, 100, T - 2),
        ]
        .iter()
        .map(|(i, t, ms)| RecordId::new(i, *t, *ms).as_str().to_string())
        .collect();

        let auth = ctx(dbmon_core::rbac::Role::Admin, &Env::ALL);
        let full = TimeRange::new(T - 10_000, T + 10_000).expect("구간");
        const LIMIT: usize = 2;

        let mut seen: Vec<String> = Vec::new();
        let mut seek: Option<cursor::Position> = None;
        // 페이지 수 상한. 진전이 없으면 무한 루프이므로 **테스트가 멈춰야 한다.**
        for _ in 0..rows.len() + 2 {
            // 핸들러와 같다: 재개하면 구간의 위쪽을 커서 시점으로 좁히고 한 자리 더 읽는다.
            let read_range = match &seek {
                Some(s) => TimeRange::new(full.from_ms(), s.started_at_ms).expect("구간"),
                None => full,
            };
            let extra = 1 + usize::from(seek.is_some());
            let before = seek.as_ref().map(|s| s.order_key());

            let mut page: Vec<SlowQueryView> = Vec::new();
            for instance in [&a, &b] {
                let found = store
                    .list_by_instance(instance, read_range, LIMIT + extra, before.as_deref())
                    .await
                    .expect("조회");
                page.extend(
                    found
                        .iter()
                        .filter(|q| {
                            seek.as_ref().is_none_or(|s| {
                                s.is_before(&q.list_order_key(), q.instance_id.as_str())
                            })
                        })
                        .map(|q| SlowQueryView::from_record(q, &auth)),
                );
            }
            page.sort_by_cached_key(sort_position);
            let has_more = page.len() > LIMIT;
            page.truncate(LIMIT);
            if page.is_empty() {
                break;
            }
            seen.extend(page.iter().map(|v| v.record_id.clone()));
            let Some(last) = page.last().filter(|_| has_more) else {
                break;
            };
            seek = Some(cursor::Position {
                from_ms: full.from_ms(),
                to_ms: full.to_ms(),
                started_at_ms: last.started_at_ms,
                thread_id: last.thread_id,
                instance_id: last.instance_id.clone(),
            });
        }

        assert_eq!(
            seen, expected,
            "페이지를 이어 붙인 결과가 전역 순서와 달라졌다 — 경계에서 행이 빠졌거나 겹쳤다"
        );
    }

    /// **`viewer` 는 수집을 멈출 수 없다.** 관측을 멈추는 것은 그 구간의 슬로우
    /// 쿼리를 영구히 잃는 것이고, 조회 권한과 같은 급이 아니다.
    #[test]
    fn only_operators_may_control_collection() {
        use dbmon_core::rbac::Role;
        let ctx = |role| AuthContext {
            subject: "u".into(),
            role,
            env_scope: vec![Env::Dev],
            can_see_literals: false,
            claims_version: 0,
        };
        // 전 환경 스코프를 가진 operator·admin 만 통과한다.
        let all = |role| AuthContext {
            subject: "u".into(),
            role,
            env_scope: Env::ALL.to_vec(),
            can_see_literals: false,
            claims_version: 0,
        };
        assert!(require_global_control(&all(Role::Admin)).is_ok());
        assert!(require_global_control(&all(Role::Operator)).is_ok());
        assert!(require_global_control(&all(Role::Viewer)).is_err());

        // **부분 스코프는 전역 스위치를 누를 수 없다.** dev 만 보는 operator 가
        // 누르면 prd 관측이 멈춘다.
        assert!(
            require_global_control(&ctx(Role::Operator)).is_err(),
            "dev 스코프 operator 가 전역 수집을 멈출 수 있다"
        );
        assert!(require_global_control(&ctx(Role::Admin)).is_err());
    }

    /// 월 경계는 **KST** 다. UTC 로 자르면 매월 초 9시간이 이전 달로 간다.
    #[test]
    fn month_boundaries_are_kst() {
        let r = month_range("2026-08").expect("유효한 월");
        // 2026-08-01 00:00 KST = 2026-07-31 15:00 UTC
        assert_eq!(r.from_ms(), 1_785_510_000_000);
        // **다음 달 0시의 1ms 전**이다. 그대로 두면 그 시각 레코드가 두 달에 잡힌다.
        assert_eq!(r.to_ms(), 1_788_188_400_000 - 1);

        // 두 달이 겹치지 않는다 — 경계가 딱 맞물린다.
        let next = month_range("2026-09").expect("유효한 월");
        assert_eq!(next.from_ms(), r.to_ms() + 1);

        // 12월은 이듬해 1월 0시에서 끊긴다.
        let dec = month_range("2026-12").expect("유효한 월");
        let jan = month_range("2027-01").expect("유효한 월");
        // 2027-01-01 00:00 KST = 2026-12-31 15:00 UTC
        assert_eq!(jan.from_ms(), 1_798_729_200_000);
        assert_eq!(dec.to_ms(), jan.from_ms() - 1);

        assert!(month_range("2026-13").is_none());
        assert!(month_range("2026-00").is_none());
        assert!(month_range("nope").is_none());
        assert!(month_range("2026").is_none());
    }

    #[test]
    fn env_parsing_rejects_unknown_values() {
        assert_eq!(parse_env("prd"), Some(Env::Prd));
        assert_eq!(parse_env("dev"), Some(Env::Dev));
        assert_eq!(
            parse_env("PRD"),
            None,
            "대소문자를 관용하면 스코프가 흐려진다"
        );
        assert_eq!(parse_env("'; DROP"), None);
    }
}
