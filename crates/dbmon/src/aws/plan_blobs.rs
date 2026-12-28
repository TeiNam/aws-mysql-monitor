//! 큰 실행계획 본문의 S3 어댑터.
//!
//! 본문은 **마스킹이 끝난** 플랜 JSON 이다. 암호화는 버킷 기본값(SSE-KMS)이 맡는다 — 여기서
//! 키를 지정하면 버킷 설정과 갈릴 자리가 하나 늘어난다.
//!
//! 버킷 정책은 VPC 엔드포인트를 거치지 않은 객체 요청을 거부한다(`docs/install.md` §2). 그래서
//! **라우트 테이블에 S3 게이트웨이 엔드포인트가 빠지면 IAM 이 맞아도 `AccessDenied` 다.**

use std::time::Duration;

use aws_sdk_s3::Client;
use aws_sdk_s3::config::timeout::TimeoutConfig;
use aws_sdk_s3::error::{ProvideErrorMetadata, SdkError};
use aws_sdk_s3::primitives::ByteStream;
use dbmon_core::error::{DomainError, Result, classify_aws_error};
use dbmon_core::ports::PlanBlobStore;
use dbmon_core::slow_query::PLAN_BLOB_PREFIX;

/// 재시도까지 합친 요청 상한. 수집 tick 안에서 쓰므로 짧다 — 플랜 예산은 항목 사이에서만
/// 확인되니 S3 가 멎었을 때 tick 이 늘어나는 양이 이 값이다.
const OPERATION_TIMEOUT: Duration = Duration::from_secs(2);

pub struct S3PlanBlobStore {
    client: Client,
    bucket: String,
    /// 버킷 소유 계정. 이름이 같은 **남의 버킷**에 쓰지 않도록 요청마다 확인시킨다.
    account_id: String,
}

impl S3PlanBlobStore {
    pub async fn connect(region: &str, bucket: &str, account_id: &str) -> Self {
        let sdk = aws_config::defaults(aws_config::BehaviorVersion::latest())
            .region(aws_config::Region::new(region.to_string()))
            .timeout_config(
                TimeoutConfig::builder()
                    .operation_timeout(OPERATION_TIMEOUT)
                    .build(),
            )
            .load()
            .await;
        Self {
            client: Client::new(&sdk),
            bucket: bucket.to_string(),
            account_id: account_id.to_string(),
        }
    }

    /// 쓸 수 있는지 실제로 써 본다. 엔드포인트·IAM·KMS 중 하나만 빠져도 여기서 드러난다 —
    /// 안 그러면 큰 플랜이 처음 나온 날에야 알게 된다.
    pub async fn probe(&self) -> Result<()> {
        self.put(&format!("{PLAN_BLOB_PREFIX}_probe.json"), "{}")
            .await
    }
}

fn map_s3_err<E, R>(e: SdkError<E, R>) -> DomainError
where
    E: ProvideErrorMetadata + std::fmt::Debug,
    R: std::fmt::Debug,
{
    let code = e.code().unwrap_or_default().to_string();
    classify_aws_error(&code, "s3", crate::telemetry::scrub(&format!("{e:?}")))
}

#[async_trait::async_trait]
impl PlanBlobStore for S3PlanBlobStore {
    async fn put(&self, key: &str, json: &str) -> Result<()> {
        self.client
            .put_object()
            .bucket(&self.bucket)
            .expected_bucket_owner(&self.account_id)
            .key(key)
            .content_type("application/json")
            .body(ByteStream::from(json.as_bytes().to_vec()))
            .send()
            .await
            .map(|_| ())
            .map_err(map_s3_err)
    }

    async fn get(&self, key: &str) -> Result<Option<String>> {
        let res = self
            .client
            .get_object()
            .bucket(&self.bucket)
            .expected_bucket_owner(&self.account_id)
            .key(key)
            .send()
            .await;
        let object = match res {
            Ok(o) => o,
            // `s3:ListBucket` 이 없는 롤에는 없는 키도 403 으로 온다 — 그때는 아래로 간다.
            Err(e) if e.code() == Some("NoSuchKey") => return Ok(None),
            Err(e) => return Err(map_s3_err(e)),
        };
        let bytes = object
            .body
            .collect()
            .await
            .map_err(|e| DomainError::Unavailable {
                dependency: "s3",
                reason: crate::telemetry::scrub(&e.to_string()),
            })?
            .into_bytes();
        String::from_utf8(bytes.to_vec())
            .map(Some)
            .map_err(|_| DomainError::Internal("플랜 본문이 UTF-8 이 아니다".into()))
    }
}
