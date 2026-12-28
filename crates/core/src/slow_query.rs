//! 개별 슬로우 쿼리 레코드 ([04 §2.3](../../../.claude/docs/04-data-model.md)).

use crate::env::Env;
use crate::ids::{ClusterId, DurBucket, InstanceId, RecordId};
use crate::instance::Engine;
use crate::time::EpochMs;
use dbmon_normalize::StatementType;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// 리터럴 저장·노출 정책 ([08 §6.1](../../../.claude/docs/08-security-auth.md)).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiteralPolicy {
    /// 원문 저장, 권한에 따라 노출.
    Full,
    /// 원문 저장, operator 이상 + 감사 로그. **prd 기본값** (OPEN-Q-15).
    FullRestricted,
    /// `?` 치환 저장. **되돌릴 수 없다.**
    Masked,
    /// SQL 텍스트 미저장.
    Off,
}

impl LiteralPolicy {
    /// 제한 강도. 큰 값이 더 제한적이다.
    ///
    /// **선언 순서에 의존하지 않는다.** derive 한 `Ord` 는 선언 순서를 따르는데
    /// 이 enum 은 `Full` 이 먼저라 `min()` 이 **가장 느슨한** 값을 준다. 보안 결정을
    /// 선언 순서에 맡기면 누가 variant 를 재배치하는 순간 fail-open 이 된다.
    pub fn restrictiveness(self) -> u8 {
        match self {
            Self::Full => 0,
            Self::FullRestricted => 1,
            Self::Masked => 2,
            Self::Off => 3,
        }
    }

    /// 둘 중 **더 제한적인** 쪽. 정책이 갈렸을 때의 안전한 방향이다.
    pub fn more_restrictive(self, other: Self) -> Self {
        if other.restrictiveness() > self.restrictiveness() {
            other
        } else {
            self
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::FullRestricted => "full_restricted",
            Self::Masked => "masked",
            Self::Off => "off",
        }
    }

    /// 원문(리터럴 포함)을 저장하는 정책인가.
    pub fn stores_literals(self) -> bool {
        matches!(self, Self::Full | Self::FullRestricted)
    }

    /// SQL 텍스트를 아예 저장하지 않는가.
    pub fn stores_nothing(self) -> bool {
        self == Self::Off
    }

    /// 마스킹 후조건 검증이 필수인 정책인가.
    ///
    /// `masked` 는 보안 통제이므로 리터럴 잔존 0 을 강제해야 한다(T-36).
    pub fn requires_postcondition(self) -> bool {
        self == Self::Masked
    }

    /// 후조건 검증 실패 시 강등 대상. 마스킹을 신뢰할 수 없으면 저장하지 않는다.
    pub fn degrade(self) -> Self {
        Self::Off
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureSource {
    /// 실시간 processlist 캡처.
    Processlist,
    /// CloudWatch 슬로우로그.
    Slowlog,
    /// 두 소스가 병합됨.
    Merged,
    /// 31일 초과 백필 — DynamoDB 를 거치지 않고 Iceberg 로 직접 간 행 (F12).
    Backfill,
}

impl CaptureSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Processlist => "processlist",
            Self::Slowlog => "slowlog",
            Self::Merged => "merged",
            Self::Backfill => "backfill",
        }
    }
}

/// 실행계획 출처. 순서가 **우선순위**다 (병합 시 큰 쪽이 이긴다).
///
/// # M1-4 실측이 우선순위를 뒤집었다
///
/// `ForConnection` 이 가장 정확하지만 **RDS 에서는 쓸 수 없다.**
/// `EXPLAIN ... FOR CONNECTION` 은 타인 커넥션에 대해 **정적 전역 권한 전체**를 요구하고,
/// RDS 는 마스터 유저에게도 `SUPER`·`FILE`·`SHUTDOWN` 을 주지 않는다
/// ([19-m1-findings.md](../../../.claude/docs/19-m1-findings.md) B).
/// → 실질 기본 경로는 `Rerun` 이다.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanSource {
    /// 플랜 없음.
    #[default]
    None,
    /// **근사 플랜.** DML 의 대상·조건절을 `SELECT` 로 바꿔 얻었다.
    ///
    /// 읽기 전용 계정은 `EXPLAIN UPDATE` 를 실행할 수 없다(`ERROR 1142`).
    /// 행을 찾아가는 접근 경로는 같으므로 튜닝에 필요한 정보는 보존되지만,
    /// 쓰기 단계(인덱스 갱신·트리거)는 플랜에 나타나지 않는다.
    RerunAsSelect,
    /// 원문을 그대로 `EXPLAIN` 재실행. `SELECT` 권한만으로 된다. **기본 경로.**
    Rerun,
    /// 실행 중 `EXPLAIN FOR CONNECTION`. 가장 정확하지만 RDS 에서는 권한이 나오지 않는다.
    ForConnection,
}

impl PlanSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::RerunAsSelect => "rerun_as_select",
            Self::Rerun => "rerun",
            Self::ForConnection => "for_connection",
        }
    }

    /// 실제 실행된 문장의 플랜인가. `false` 면 UI 에 "근사" 배지를 붙여야 한다.
    pub fn is_exact(self) -> bool {
        matches!(self, Self::ForConnection | Self::Rerun)
    }
}

/// `duration_ms` 를 어디서 얻었는가. 정확도 순서가 **우선순위**다.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DurationSource {
    /// `PROCESSLIST.TIME` — 초 단위 근사. 최대 1초 오차.
    Polled,
    /// `events_statements_current.TIMER_WAIT` — 피코초 정밀.
    Timer,
    /// **관측된 시작·종료 시각의 차**에서 유도했다.
    ///
    /// `polled`·`timer` 는 실행 **도중** 관측이라 하한이다. 종료를 관측하면 구간이
    /// 그것들보다 정확하다 — 단, 시작 시각 추정의 오차를 물려받는다.
    ///
    /// 따로 두는 이유: 구간에서 유도한 값을 `timer` 로 표시하면 `TIMER_WAIT` 정밀도를
    /// 가진 것처럼 보인다. 실제로는 시작 시각 추정의 오차가 섞여 있다.
    Span,
    /// 슬로우로그 `Query_time` — 완료 후 기록된 정확값.
    Slowlog,
}

impl DurationSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Polled => "polled",
            Self::Timer => "timer",
            Self::Span => "span",
            Self::Slowlog => "slowlog",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlowQueryState {
    /// 실행 중. 선행 저장된 상태 ([05 §4.3](../../../.claude/docs/05-collector.md)).
    InFlight,
    /// 종료를 관측해 확정됨.
    Finalized,
    /// 소유 워커가 사라져 추적이 끊김 (F4). 유령 쿼리가 아니라 **관측 중단 사실**이다.
    Abandoned,
}

impl SlowQueryState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InFlight => "in_flight",
            Self::Finalized => "finalized",
            Self::Abandoned => "abandoned",
        }
    }
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Finalized | Self::Abandoned)
    }
}

/// `events_statements_current` 에서 온 정확 지표.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ExecStats {
    pub rows_examined: Option<u64>,
    pub rows_sent: Option<u64>,
    pub rows_affected: Option<u64>,
    pub lock_time_ms: Option<i64>,
    pub tmp_tables: Option<u64>,
    pub tmp_disk_tables: Option<u64>,
    pub sort_merge_passes: Option<u64>,
    pub no_index_used: Option<bool>,
    pub no_good_index_used: Option<bool>,
    pub full_join: Option<bool>,
}

/// 실행계획 관련 필드 묶음.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct PlanBundle {
    /// **리터럴이 마스킹된** 플랜 JSON (FR-PLN-09).
    pub normalized_json: Option<String>,
    /// 인라인 상한(150KB) 초과 시 S3 오프로드 키. 만료 티어를 접두에 포함한다 (F27).
    pub s3_key: Option<String>,
    pub format_version: Option<String>,
    pub tree_text: Option<String>,
    pub source: PlanSource,
    pub error: Option<String>,
    pub fingerprint: Option<String>,
    pub referenced_tables: Vec<String>,
}

impl PlanBundle {
    pub fn has_plan(&self) -> bool {
        self.normalized_json.is_some() || self.s3_key.is_some()
    }
}

/// 오프로드한 플랜의 S3 키 접두. 버킷 수명주기 규칙(`ttl35`, 40일)이 이 접두로 만료시킨다 —
/// 바꾸면 그 규칙과 어긋나 객체가 영구히 남는다.
pub const PLAN_BLOB_PREFIX: &str = "ttl35/";

/// 플랜 본문의 키. **본문이 다르면 키도 다르다** — 같은 초에 시작한 중첩 문장은 `record_id` 가
/// 같아서, 그것만 쓰면 한 문장의 레코드가 다른 문장의 플랜을 가리키게 된다. 본문이 같으면 키도
/// 같으므로 재시도는 같은 객체를 덮어쓴다.
///
/// `record_id` 의 `:` 는 S3 키에서 특수 처리가 필요한 문자라 `_` 로 바꾼다. 인스턴스 id 의
/// `/` 는 그대로 둔다(계정/리전/이름 접두가 생겨 콘솔에서 찾기 쉽다).
pub fn plan_blob_key(record_id: &crate::ids::RecordId, json: &str) -> String {
    let hash: String = Sha256::digest(json.as_bytes())
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect();
    format!(
        "{PLAN_BLOB_PREFIX}{}_{hash}.json",
        record_id.as_str().replace(':', "_")
    )
}

/// 이 실행이 **행 락을 기다리는 중에** 관측됐다 — 그때 막고 있던 세션(블로커).
///
/// 실행 중에는 `LOCK_TIME` 이 0 이고(행 락 대기는 문장이 끝나야 더해진다) 처리목록 상태도
/// `updating` 같은 평범한 값이라 피해자라는 단서가 이것뿐이다. 블로커는 대개 커밋을 잊은
/// 유휴 세션이라 **그때 붙잡지 않으면 다시는 알 수 없다.**
///
/// **API 가 그대로 내보낸다**(`SlowQueryView`) — 리터럴이 살아 있는 값을 넣지 않는다. 블로커
/// 문장은 정책과 무관하게 정규 텍스트만 담고, 정책이 `off` 면 담지 않는다.
///
/// 필드 순서가 병합 순서다(`Ord`) — **나중 관측**이 이긴다.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct LockWaitCapture {
    pub observed_at_ms: EpochMs,
    /// `스키마.테이블`.
    pub locked_table: Option<String>,
    pub locked_index: Option<String>,
    pub lock_mode: Option<String>,
    pub blocking_pid: Option<u64>,
    pub blocking_user: Option<String>,
    pub blocking_host: Option<String>,
    pub blocking_command: Option<String>,
    pub blocking_time_s: Option<u64>,
    /// 블로커 트랜잭션이 실행한 문장(정규 텍스트), 오래된 순.
    #[serde(default)]
    pub blocking_statements: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SlowQuery {
    pub record_id: RecordId,
    pub instance_id: InstanceId,
    pub cluster_id: Option<ClusterId>,
    pub env: Env,
    pub engine: Engine,
    pub engine_version: String,
    pub state: SlowQueryState,

    pub thread_id: u64,
    pub schema_name: Option<String>,
    pub db_user: Option<String>,
    pub db_host: Option<String>,

    pub started_at_ms: EpochMs,
    /// `TIMER_WAIT` 기반 정밀 시각. 있으면 표시·정렬에 쓴다.
    pub started_at_ms_precise: Option<EpochMs>,
    pub ended_at_ms: Option<EpochMs>,
    pub captured_at_ms: EpochMs,
    pub duration_ms: i64,
    pub duration_source: DurationSource,

    /// 정책이 적용된 SQL 텍스트. `Off` 정책이면 `None`.
    pub sql_text: Option<String>,
    pub sql_text_truncated: bool,
    /// 4바이트 문자가 `?` 로 **손실됐을 수 있다.**
    ///
    /// `information_schema.PROCESSLIST.INFO` 는 `utf8mb3` 라 이모지·확장 CJK 를
    /// `?` 한 바이트로 치환한다([19 §A-2](../../../.claude/docs/19-m1-findings.md) 실측).
    /// 무손실 소스(`events_statements_current.SQL_TEXT`)는 1,024바이트에서 잘리므로,
    /// 긴 SQL 에서는 **손실본을 쓸 수밖에 없다.**
    ///
    /// 이 플래그가 없으면 운영자가 저장된 SQL 을 복사해 재현할 때 **다른 쿼리**가 되고
    /// 왜 다른지 알 수 없다. UI 는 이 값이 참이면 경고를 붙인다.
    ///
    /// `default` 를 두는 이유: 이 필드가 없던 시절의 레코드가 아카이브·DynamoDB 에 남아
    /// 있을 수 있다. 없으면 역직렬화가 통째로 실패한다 (스키마 버전 하위호환).
    #[serde(default)]
    pub sql_text_lossy: bool,
    /// **선행 저장 시점의 정책을 고정한다** (F2 / A3-2). 확정 시에도 이 정책을 쓴다.
    pub literal_policy: LiteralPolicy,
    pub literal_policy_at_ms: EpochMs,

    pub app_digest: String,
    pub digest_algo_version: u32,
    pub mysql_digest: Option<String>,
    pub statement_type: StatementType,
    /// 프로시저 내부 문장이다 (`NESTING_EVENT_TYPE = STATEMENT`).
    pub is_nested: bool,

    pub stats: ExecStats,
    pub plan: PlanBundle,
    pub capture_source: CaptureSource,

    /// 소유 워커 — 고아 `in_flight` 정리의 기준 (F4).
    pub owner_worker: Option<String>,
    pub owner_epoch: Option<u64>,
    pub last_seen_at_ms: Option<EpochMs>,
    pub abandoned_reason: Option<String>,
    /// `TRACKING` 최대 지속시간을 넘겨 강제 확정됨.
    pub long_running: bool,
    /// 행 락 대기 중에 관측한 블로커 ([`LockWaitCapture`]).
    ///
    /// `default`: 이 필드가 없던 시절의 레코드가 남아 있다. `skip`: 대부분의 실행은 락과
    /// 무관하다 — 레코드마다 빈 속성을 쓰지 않는다.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock_wait: Option<LockWaitCapture>,
}

impl SlowQuery {
    pub fn dur_bucket(&self) -> DurBucket {
        DurBucket::from_duration_ms(self.duration_ms)
    }

    /// 정렬·표시에 쓰는 시각. 정밀값이 있으면 그쪽을 쓴다.
    pub fn display_started_at_ms(&self) -> EpochMs {
        self.started_at_ms_precise.unwrap_or(self.started_at_ms)
    }

    /// 목록 정렬·페이지 재개의 총순서 키 ([`list_order_key`]).
    pub fn list_order_key(&self) -> String {
        list_order_key(self.started_at_ms, self.thread_id)
    }
}

/// 목록의 **총순서 키**. `(started_at_ms, thread_id)` 를 사전순 문자열 하나로 접는다.
///
/// # 왜 숫자가 아니라 문자열인가
///
/// 저장소의 정렬 키가 `<started_at_ms:013>#<thread_id>` 이고 `S` 타입이라 **사전순**
/// 이다. `thread_id` 는 0 패딩이 아니므로 사전순과 숫자순이 갈린다:
///
/// ```text
/// 사전순:  "…#6" > "…#50"
/// 숫자순:   6    <  50
/// ```
///
/// 목록 조회는 이 키로 전역 정렬하고, 페이지 재개는 **같은 키로 저장소의 범위를 좁힌다**
/// (`SK <= 커서`). 두 순서가 갈리면 경계에서 행이 조용히 사라진다 — 커서가
/// `thread_id=50` 일 때 같은 밀리초의 `thread_id=6` 은 숫자로는 다음 페이지인데
/// 사전순으로는 커서보다 커서 범위에서 빠진다.
///
/// 그래서 **화면의 정렬이 저장소의 사전순을 따른다.** 같은 밀리초 안의 `thread_id`
/// 순서는 사용자에게 의미가 없고, 행이 사라지는 것은 의미가 있다.
///
/// 어댑터의 키 조립은 [`crate::time::sort_key_ms`] 와 이 함수만 쓴다 — 문자열을 두 곳에서
/// 만들면 한쪽만 바뀔 때 조회가 조용히 0건이 된다.
pub fn list_order_key(started_at_ms: EpochMs, thread_id: u64) -> String {
    format!("{}#{thread_id}", crate::time::sort_key_ms(started_at_ms))
}

/// 다이제스트를 계산할 수 없을 때 쓰는 **자리표** 접두어.
///
/// 심층 조회가 상한(`deep_probe_limit`)에 걸리거나 실패하면 SQL 텍스트가 없어
/// `app_digest` 를 계산할 수 없다. 그때 `unknown-<thread_id>` 를 넣는다.
///
/// **병합에서 이 값은 "없음" 과 같이 취급해야 한다.** 값으로 취급하면 나중에 도착한
/// 슬로우로그의 진짜 다이제스트를 이겨 그 실행이 영구히 어느 그룹에도 속하지 않는다.
pub const UNKNOWN_DIGEST_PREFIX: &str = "unknown-";

/// 두 레코드가 **같은 실행인가** 판정할 때 쓰는 구간.
///
/// 저장소(±2초 병합)와 조회(중복 접기)가 **같은 규칙을 써야 한다.** 한쪽만 고치면
/// 저장소가 먼저 두 실행을 합쳐 버려 조회는 볼 기회조차 없거나, 반대로 저장소가
/// 못 합친 쌍둥이를 조회가 그대로 두 줄로 낸다. 페이크 저장소도 이걸 쓴다 —
/// 계약이 갈리면 단위 테스트가 통과하면서 실제만 틀린다(이미 한 번 겪었다).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecutionSpan<'a> {
    pub digest: &'a str,
    pub started_at_ms: EpochMs,
    pub duration_ms: i64,
}

impl<'a> ExecutionSpan<'a> {
    pub fn of(q: &'a SlowQuery) -> Self {
        Self {
            digest: &q.app_digest,
            started_at_ms: q.started_at_ms,
            duration_ms: q.duration_ms,
        }
    }

    /// 이 둘이 같은 실행인가.
    ///
    /// # 두 조건
    ///
    /// 1. **다이제스트가 같다.** 단 `unknown-<thread>` 자리표는 "없음" 으로 본다 —
    ///    심층 조회가 상한에 걸리면 실시간 캡처는 SQL 이 없어 다이제스트를 만들 수
    ///    없고, 그걸 값으로 취급하면 같은 실행이 영구히 갈린다.
    /// 2. **구간이 겹친다.** 커넥션 하나는 한 번에 한 문장만 실행하므로, 겹치면 같은
    ///    실행이다. 시간 창만 보면 `long_query_time` 이 창보다 작을 때 **연속한 두
    ///    실행**이 합쳐져 하나가 사라진다.
    ///
    /// ⚠ **겹침은 완벽한 증거가 아니다.** 종료 시각은 **마지막으로 본 시각**이므로
    /// (교차 리뷰 28라운드에 "알아챈 시각" 에서 바꿨다) 실제 종료보다 최대 한 폴링 주기
    /// 짧다. 그래서 연속한 두 실행이 겹쳐 보이지는 않게 됐지만, 반대로 **한 실행이
    /// 갈려 보일** 수 있다. 조회 경로는 그래서 시작 시각 차이까지 함께 본다
    /// ([`Self::is_same_execution_within`]).
    pub fn is_same_execution(&self, other: &Self) -> bool {
        let placeholder = |d: &str| d.starts_with(UNKNOWN_DIGEST_PREFIX);
        let digest_ok =
            self.digest == other.digest || placeholder(self.digest) || placeholder(other.digest);
        if !digest_ok {
            return false;
        }
        let a_end = self.started_at_ms.saturating_add(self.duration_ms);
        let b_end = other.started_at_ms.saturating_add(other.duration_ms);
        self.started_at_ms < b_end && other.started_at_ms < a_end
    }

    /// 같은 실행이고 **시작 시각 차이가 `spread_ms` 이내**인가.
    ///
    /// 쌍둥이의 시작 시각 차이는 추정 오차(폴링의 정수 초 절단)로 한정된다. 연속한 두
    /// 실행은 임계값만큼 떨어져 있으므로 이 조건이 둘을 가른다 — 겹침만으로는
    /// 종료 미관측 레코드의 늘어난 끝 때문에 붙을 수 있다.
    pub fn is_same_execution_within(&self, other: &Self, spread_ms: i64) -> bool {
        (self.started_at_ms - other.started_at_ms).abs() <= spread_ms
            && self.is_same_execution(other)
    }
}

/// `duration_source` 별 정확도 순위. 병합 시 큰 쪽이 이긴다.
pub fn duration_rank(s: DurationSource) -> u8 {
    match s {
        DurationSource::Polled => 0,
        DurationSource::Timer => 1,
        // 구간은 실행 전체를 덮으므로 도중 관측보다 낫다.
        DurationSource::Span => 2,
        DurationSource::Slowlog => 3,
    }
}

#[cfg(test)]
mod tests {

    /// 플랜 키는 수명주기 접두 아래에 있고, `:` 가 없고, 본문이 다르면 갈린다.
    #[test]
    fn plan_blob_key_separates_bodies_under_the_lifecycle_prefix() {
        let inst = crate::ids::InstanceId::new("123456789012", "ap-northeast-2", "orders-prd-01")
            .expect("id");
        let id = crate::ids::RecordId::new(&inst, 42, 1_755_500_400_123);
        let key = super::plan_blob_key(&id, "{}");
        assert_eq!(
            key,
            "ttl35/123456789012/ap-northeast-2/orders-prd-01_42_1755500400_44136fa355b3678a.json"
        );
        assert!(key.starts_with(super::PLAN_BLOB_PREFIX));
        assert_eq!(key, super::plan_blob_key(&id, "{}"));
        assert_ne!(key, super::plan_blob_key(&id, "[]"));
    }

    /// **겹침이 판정이다 — 창만 보면 연속한 두 실행이 합쳐진다.**
    ///
    /// `long_query_time` 이 병합 창(2초)보다 작으면 같은 스레드에서 같은 쿼리가 창 안에
    /// 두 번 시작할 수 있다. 그 둘을 합치면 **실행 하나가 영구히 사라진다.**
    #[test]
    fn the_same_execution_needs_overlapping_intervals() {
        use crate::slow_query::ExecutionSpan;
        let first = ExecutionSpan {
            digest: "d1",
            started_at_ms: 1_000_000,
            duration_ms: 1_200,
        };
        // 앞 실행이 끝난 뒤 시작 → 다른 실행이다.
        let after = ExecutionSpan {
            digest: "d1",
            started_at_ms: 1_001_300,
            duration_ms: 1_100,
        };
        assert!(!first.is_same_execution(&after), "연속한 두 실행을 합쳤다");
        // 도는 중에 관측 → 같은 실행이다.
        let during = ExecutionSpan {
            digest: "d1",
            started_at_ms: 1_000_500,
            duration_ms: 700,
        };
        assert!(first.is_same_execution(&during));
        assert!(during.is_same_execution(&first), "대칭이어야 한다");
        // 다이제스트가 다르면 아니다 (중첩 문장).
        let nested = ExecutionSpan {
            digest: "d2",
            started_at_ms: 1_000_500,
            duration_ms: 700,
        };
        assert!(!first.is_same_execution(&nested));
        // **자리표는 "없음" 이다** — 실시간 캡처가 SQL 을 못 얻은 경우.
        let placeholder = ExecutionSpan {
            digest: "unknown-42",
            started_at_ms: 1_000_500,
            duration_ms: 700,
        };
        assert!(first.is_same_execution(&placeholder));
        assert!(placeholder.is_same_execution(&first));

        // 시작 시각 차이 상한을 함께 보는 판정(조회 경로가 쓴다).
        assert!(first.is_same_execution_within(&during, 1_000));
        assert!(
            !first.is_same_execution_within(&during, 100),
            "시작 차이가 상한을 넘으면 같은 실행으로 보지 않는다"
        );
    }
    use super::*;

    /// **선언 순서에 의존하지 않는다는 것**을 고정한다.
    #[test]
    fn restrictiveness_order_is_explicit_not_declaration_order() {
        use LiteralPolicy::*;
        assert!(Off.restrictiveness() > Masked.restrictiveness());
        assert!(Masked.restrictiveness() > FullRestricted.restrictiveness());
        assert!(FullRestricted.restrictiveness() > Full.restrictiveness());

        // derive 한 Ord 는 **반대 방향**이다. 이 단정이 그 함정을 기록한다.
        assert!(Full < Masked, "선언 순서상 Full 이 작다");
        assert_eq!(
            Full.min(Masked),
            Full,
            "min() 은 가장 느슨한 값을 준다 — 보안 결정에 쓰면 안 된다"
        );

        // 교환법칙.
        for (a, b) in [
            (Full, Masked),
            (Masked, Full),
            (Off, Full),
            (FullRestricted, Masked),
        ] {
            assert_eq!(a.more_restrictive(b), b.more_restrictive(a));
        }
        assert_eq!(Full.more_restrictive(Masked), Masked);
        assert_eq!(Off.more_restrictive(Full), Off);
    }

    #[test]
    fn literal_policy_semantics() {
        assert!(LiteralPolicy::Full.stores_literals());
        assert!(LiteralPolicy::FullRestricted.stores_literals());
        assert!(!LiteralPolicy::Masked.stores_literals());
        assert!(!LiteralPolicy::Off.stores_literals());

        assert!(LiteralPolicy::Masked.requires_postcondition());
        assert!(!LiteralPolicy::Full.requires_postcondition());
        assert_eq!(LiteralPolicy::Masked.degrade(), LiteralPolicy::Off);
        assert!(LiteralPolicy::Off.stores_nothing());
    }

    #[test]
    fn plan_source_priority_ordering() {
        // 병합이 이 순서에 의존한다.
        assert!(PlanSource::ForConnection > PlanSource::Rerun);
        assert!(PlanSource::Rerun > PlanSource::RerunAsSelect);
        assert!(PlanSource::RerunAsSelect > PlanSource::None);
    }

    #[test]
    fn only_real_statement_plans_are_exact() {
        assert!(PlanSource::ForConnection.is_exact());
        assert!(PlanSource::Rerun.is_exact());
        assert!(
            !PlanSource::RerunAsSelect.is_exact(),
            "DML→SELECT 변환은 근사다"
        );
        assert!(!PlanSource::None.is_exact());
    }

    #[test]
    fn duration_source_priority_ordering() {
        assert!(duration_rank(DurationSource::Slowlog) > duration_rank(DurationSource::Timer));
        assert!(duration_rank(DurationSource::Timer) > duration_rank(DurationSource::Polled));
    }

    #[test]
    fn state_terminality() {
        assert!(!SlowQueryState::InFlight.is_terminal());
        assert!(SlowQueryState::Finalized.is_terminal());
        assert!(SlowQueryState::Abandoned.is_terminal());
    }
}
