/**
 * 화면 통합 테스트.
 *
 * # 왜 DOM 까지 내려와서 보는가
 *
 * 단위 테스트로는 두 부류의 결함을 못 잡는다.
 *
 * 1. **인증이 거부됐는데 표에 데이터가 남는다.** 스냅샷과 캐시를 비웠는데도 이미
 *    마운트된 화면이 마지막 결과를 계속 그렸다(`queryClient.clear()` 는 관찰자를
 *    되돌리지 않는다). 브라우저에서 토큰을 무효화해 확인한 실제 결함이다.
 * 2. **표가 백엔드 응답의 필드를 실제로 읽는지.** 타입만 맞으면 컴파일은 통과한다.
 */

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { MemoryRouter } from "react-router";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { FakeSocket } from "./lib/fake-socket";

const INSTANCE = "000000000000/ap-northeast-2/mysql84-local";
const SQL = "SELECT count ( * ) FROM orders WHERE id = ?";

const realWebSocket = globalThis.WebSocket;
const realFetch = globalThis.fetch;

/** 401 로 뒤집을 수 있는 가짜 백엔드. */
let unauthorized = false;
let authMode = "local-token";
/** 서버가 조회 상한에 걸려 **0건**을 준 상황. */
let emptyButTruncated = false;
/** 서버가 커서로 두 창을 나눠 주는 상황. 첫 창이 상한이고 두 번째가 끝이다. */
let pagedWindows = false;
let nextWindowFails = false;
/** 사람이 이 인스턴스의 수집을 멈춘 상황. */
let pausedThisInstance = false;
/** 설정을 읽지 못한 상황(손상된 문서·저장소 장애). */
let settingsLoadError: string | null = null;
/** 락 조회가 실패한 상황 — 오류 코드. */
let locksError: string | null = null;
let osOverride: Record<string, unknown> = {};
/** 목록의 쿼리가 행 락 대기 중에 관측된 상황(블로커가 붙어 있다). */
let lockVictim = false;
/** 화면이 보낸 요청. **묻지 말아야 할 것을 묻지 않았는지** 보려고 남긴다. */
let requested: string[] = [];

function json(body: unknown): Response {
  return new Response(JSON.stringify(body), {
    status: 200,
    headers: { "content-type": "application/json" },
  });
}

/** 서버가 응답을 만든 시각. 진행 중 경과 시간의 기준점이다(`lib/elapsed.ts`). */
const NOW_MS = Date.now();

const RECORD = {
  record_id: `${INSTANCE}:12:1700000000`,
  instance_id: INSTANCE,
  env: "dev",
  state: "finalized",
  thread_id: 12,
  started_at_ms: Date.now(),
  duration_ms: 7002,
  duration_source: "slowlog",
  capture_source: "merged",
  app_digest: "d1",
  statement_type: "select",
  schema_name: "shop",
  db_user: "loadgen",
  sql_text: SQL,
  sql_redacted_reason: null,
  sql_text_truncated: false,
  rows_examined: 20001,
  rows_sent: 1,
  lock_time_ms: 0,
  has_plan: true,
  abandoned_reason: null,
};

/** 창 이어 붙이기 테스트용 행. `thread_id` 로 어느 창에서 왔는지 구분한다. */
const pagedRecord = (threadId: number) => ({
  ...RECORD,
  record_id: `${INSTANCE}:${threadId}:1700000000`,
  thread_id: threadId,
});

/** 유휴 블로커 하나가 행 하나를 쥐고, 다른 세션이 그 행을 기다린다. */
const BLOCKER_STATEMENTS = [
  "SELECT * FROM orders WHERE id = ? FOR UPDATE",
  "UPDATE orders SET memo = ? WHERE id = ?",
];
const OS_METRICS = {
  instance_id: INSTANCE,
  status: "ok",
  failed: null,
  interval_secs: 60,
  from_ms: NOW_MS - 900_000,
  to_ms: NOW_MS,
  truncated: false,
  timestamps_ms: [NOW_MS - 60_000, NOW_MS],
  series: [
    { group: "CPU·부하", name: "cpu.total", label: "CPU 전체", unit: "percent", values: [91.5, 12] },
    { group: "디스크 rdsdev", name: "disk.rdsdev.await", label: "I/O 대기 시간", unit: "milliseconds", values: [null, 0.9] },
  ],
  latest: {
    at_ms: NOW_MS,
    uptime: "3 days, 01:02:03",
    vcpus: 2,
    memory_total_bytes: 2 * 1024 ** 3,
    processes: [
      { name: "mysqld: ib_log", id: 996, tgid: 993, cpu_pct: 9.5, memory_pct: 27, rss_bytes: 1024, vss_bytes: 2048 },
      { name: "OS processes", id: null, tgid: null, cpu_pct: 0.1, memory_pct: 1, rss_bytes: 1024, vss_bytes: 2048 },
    ],
    file_systems: [
      { name: "rdsfilesys", mount_point: "/rdsdbdata", total_bytes: 2048, used_bytes: 1024, used_pct: 50, used_inode_pct: 0.1 },
    ],
  },
  foreign_events: 0,
  unparsed_events: 0,
};

const LOCKS = {
  instance_id: INSTANCE,
  captured_at_ms: NOW_MS,
  lock_waits: [
    {
      waiting_pid: 34,
      waiting_time_s: 12,
      waiting_sql: "UPDATE orders SET status = ? WHERE id = ?",
      locked_table: "shop.orders",
      locked_index: "PRIMARY",
      lock_mode: "X,REC_NOT_GAP",
      blocking_pid: 31,
      blocking_user: "app",
      blocking_host: "10.0.1.5",
      blocking_command: "Sleep",
      blocking_time_s: 40,
      blocking_idle: true,
      blocking_statements: BLOCKER_STATEMENTS,
    },
  ],
  transactions: [
    {
      pid: 31,
      state: "RUNNING",
      age_s: 45,
      rows_locked: 1,
      rows_modified: 1,
      user: "app",
      host: "10.0.1.5",
      db: "shop",
      command: "Sleep",
      time_s: 40,
      idle: true,
      current_sql: null,
      statements: BLOCKER_STATEMENTS,
    },
  ],
  metadata_locks: [],
  truncated: false,
  sql_withheld: 1,
  sql_hidden: null,
};

/** 수집기가 실행 중에 붙잡은 블로커 (`LockWaitCapture`). */
const LOCK_WAIT = {
  observed_at_ms: NOW_MS,
  locked_table: "shop.orders",
  locked_index: "PRIMARY",
  lock_mode: "X,REC_NOT_GAP",
  blocking_pid: 31,
  blocking_user: "app",
  blocking_host: "10.0.1.5",
  blocking_command: "Sleep",
  blocking_time_s: 40,
  blocking_statements: BLOCKER_STATEMENTS,
};

function fakeBackend(input: RequestInfo | URL): Promise<Response> {
  const url = typeof input === "string" ? input : input.toString();
  requested = [...requested, url];
  // **`/api/auth/config` 는 401 이 되지 않는다.** 서버에서 인증 없이 답하는 세 경로 중
  // 하나다(`/healthz`·`/readyz`·이것) — 로그인하기 전에 로그인 방법을 알아야 하기
  // 때문이다. 이걸 막아 두면 토큰 안내가 `mode` 를 못 받아 **항상 기본 문구**로
  // 떨어지고, 모드별 안내가 틀려도 테스트가 통과한다.
  if (unauthorized && !url.startsWith("/api/auth/config")) {
    return Promise.resolve(
      new Response(JSON.stringify({ error: "unauthorized" }), {
        status: 401,
        headers: { "content-type": "application/json" },
      }),
    );
  }
  if (url.startsWith("/api/aws/info")) {
    return Promise.resolve(
      json({ account_id: "000000000000", region: "ap-northeast-2", deployment_env: "dev" }),
    );
  }
  // **목록보다 먼저 본다** — `/api/instances` 접두에 걸리면 목록이 락 응답으로 간다.
  if (url.startsWith(`/api/instances/${encodeURIComponent(INSTANCE)}/locks`)) {
    if (locksError !== null) {
      return Promise.resolve(
        new Response(JSON.stringify({ error: locksError }), {
          // 서버는 재시도로 낫지 않는 거부를 4xx(424)로 준다.
          status: 424,
          headers: { "content-type": "application/json" },
        }),
      );
    }
    return Promise.resolve(json(LOCKS));
  }
  if (url.startsWith(`/api/instances/${encodeURIComponent(INSTANCE)}/os-metrics`)) {
    return Promise.resolve(json({ ...OS_METRICS, ...osOverride }));
  }
  if (url.startsWith("/api/instances")) {
    return Promise.resolve(
      json([
        {
          id: INSTANCE,
          name: "mysql84-local",
          env: "dev",
          env_from_tags: "dev",
          env_override: null,
          state: "collecting",
          engine: "mysql",
          engine_version: "8.4.6",
          endpoint: "127.0.0.1",
          port: 3306,
          instance_class: "db.t4g.micro",
          allocated_storage_gb: 20,
          monitoring_interval_secs: 60,
          cluster_id: null,
          is_cluster_writer: false,
          iam_auth_enabled: false,
          vpc_id: "vpc-local",
          availability_zone: "ap-northeast-2a",
          collectible: true,
          tags: { env: "dev", team: "dba" },
          first_seen_ms: Date.now() - 86_400_000,
          last_seen_ms: Date.now(),
          deleted_at_ms: null,
          cert_valid_till_ms: null,
        },
      ]),
    );
  }
  if (url.startsWith("/api/slow-queries") || url.startsWith("/api/plans")) {
    if (lockVictim) {
      const victim = { ...RECORD, lock_wait: LOCK_WAIT };
      return Promise.resolve(json({ items: [victim], next_cursor: null, has_more: false, total: 1, server_now_ms: NOW_MS }));
    }
    if (emptyButTruncated) {
      return Promise.resolve(json({ items: [], next_cursor: null, has_more: true, total: 0, server_now_ms: NOW_MS }));
    }
    if (pagedWindows) {
      // 커서가 붙어 왔으면 **두 번째 창**이다. 여기서 끝난다.
      const resumed = url.includes("cursor=");
      if (resumed && nextWindowFails) {
        return Promise.resolve(new Response('{"error":"store_unavailable"}', { status: 502 }));
      }
      const rows = resumed ? [pagedRecord(987654)] : [pagedRecord(111111), pagedRecord(222222)];
      return Promise.resolve(
        json({
          items: rows,
          next_cursor: resumed ? null : "signed-cursor-1",
          has_more: !resumed,
          total: rows.length,
          server_now_ms: NOW_MS,
        }),
      );
    }
    return Promise.resolve(json({ items: [RECORD], next_cursor: null, has_more: false, total: 1, server_now_ms: NOW_MS }));
  }
  if (url.includes("/plan")) {
    return Promise.resolve(
      json({
        record_id: RECORD.record_id,
        instance_id: INSTANCE,
        started_at_ms: RECORD.started_at_ms,
        duration_ms: RECORD.duration_ms,
        statement_type: "select",
        normalized_json: '{"query_block":{"select_id":1,"message":"No tables used"}}',
        tree_text: null,
        format_version: "json_v1",
        s3_key: null,
        fingerprint: "e3b0c44298fc1c14",
        referenced_tables: [],
        source: "rerun",
        error: null,
      }),
    );
  }
  if (url.startsWith("/api/digests")) {
    return Promise.resolve(
      json({
        items: [
          {
            instance_id: INSTANCE,
            app_digest: "d1",
            digest_query: SQL,
            digest_query_redacted_reason: null,
            users: ["loadgen"],
            statement_type: "select",
            schema_name: "shop",
            exec_count: 21,
            total_time_ms: 186_774,
            avg_time_ms: 8_894,
            max_time_ms: 11_002,
            avg_rows_examined: 1_234,
            first_seen_ms: Date.now() - 1000,
            last_seen_ms: Date.now(),
          },
        ],
        scanned: 83,
        truncated: false,
        from_ms: Date.now() - 86_400_000,
        to_ms: Date.now(),
        month: "2026-08",
      }),
    );
  }
  if (url.startsWith("/api/statistics/users")) {
    return Promise.resolve(
      json({
        items: [
          {
            instance_id: INSTANCE,
            user: "loadgen",
            total_queries: 51,
            unique_digest_count: 6,
            total_exec_time_ms: 1_580_312,
            avg_execution_time_ms: 30_987,
            max_execution_time_ms: 1_287_986,
            read_query_count: 47,
            write_query_count: 4,
            ddl_query_count: 0,
            commit_query_count: 0,
            other_query_count: 0,
          },
        ],
        scanned: 83,
        truncated: false,
        from_ms: 0,
        to_ms: 1,
        month: "2026-08",
      }),
    );
  }
  if (url.startsWith("/api/statistics")) {
    return Promise.resolve(
      json({
        items: [
          {
            instance_id: INSTANCE,
            unique_digest_count: 8,
            total_slow_query_count: 83,
            total_execution_count: 83,
            total_execution_time_ms: 1_687_477,
            avg_execution_time_ms: 20_331,
            max_execution_time_ms: 1_287_986,
            total_rows_examined: 85_574,
            read_query_count: 58,
            write_query_count: 4,
            ddl_query_count: 0,
            commit_query_count: 0,
            other_query_count: 21,
            first_seen_ms: 0,
            last_seen_ms: 1,
          },
        ],
        scanned: 83,
        truncated: true,
        from_ms: 0,
        to_ms: 1,
        month: "2026-08",
      }),
    );
  }
  if (url.startsWith("/api/metrics/fleet")) {
    return Promise.resolve(
      json({
        rows: [
          {
            instance_id: INSTANCE,
            metrics: [
              { name: "CPUUtilization", label: "CPU", unit: "percent", stat: "Average", value: 12.5 },
              {
                name: "FreeableMemory",
                label: "여유 메모리",
                unit: "bytes",
                stat: "Average",
                value: 100_663_296,
              },
              // 값이 **없는** 메트릭. `0` 으로 접히면 "스토리지가 꽉 찼다" 가 된다.
              { name: "FreeStorageSpace", label: "여유 스토리지", unit: "bytes", stat: "Minimum", value: null },
            ],
          },
        ],
        failed_scopes: [],
        period_secs: 900,
        lag_note: "CloudWatch 는 1~3분 지연된다",
      }),
    );
  }
  if (url.startsWith("/api/settings")) {
    return Promise.resolve(
      json({
        settings: {
          version: 3,
          notify: {
            slack_enabled: false,
            slack_mode: "webhook",
            slack_channel: "",
            slack_secret: "",
            message_template: "{emoji} [{env}] {title} · {instance}\n{detail}",
          },
          discovery: { regions: ["ap-northeast-2"], multi_account_enabled: false, accounts: [] },
          auth: {
            mode: "token",
            cognito: { user_pool_id: "", client_id: "", region: "", domain: "" },
          },
          ai: {
            enabled: true,
            model_id: "global.anthropic.claude-sonnet-5",
            region: "",
            max_output_tokens: 4000,
          },
          updated_at_ms: Date.now(),
          updated_by: "admin",
        },
        problems: [],
        can_edit: true,
        allow_auth_disable: false,
        cognito_ready: false,
        effective_auth_mode: "token",
        own_region: "ap-northeast-2",
        known_regions: ["ap-northeast-2"],
        load_error: settingsLoadError,
      }),
    );
  }
  if (url.startsWith("/api/collector/status")) {
    return Promise.resolve(
      json({
        paused: false,
        paused_since_ms: null,
        paused_scopes: pausedThisInstance
          ? [{ scope: `id:${INSTANCE}`, since_ms: Date.now() }]
          : [],
        is_leader: true,
        collecting: 1,
        last_tick_ms: Date.now(),
        last_discovery_ms: Date.now() - 60_000,
        last_backfill_ms: Date.now() - 30_000,
        discovery_requested: false,
        backfill_requested: false,
        worker_id: "all-local",
        scope: "deployment",
        runs_collector: true,
        can_control: true,
        controllable_envs: ["prd", "stg", "dev", "unknown"],
        role: "admin",
      }),
    );
  }
  if (url.startsWith("/api/auth/config")) {
    return Promise.resolve(
      json({
        mode: authMode,
        cognito_configured: false,
        cognito: { user_pool_id: "", client_id: "", region: null, domain: "" },
        deployment_env: "dev",
      }),
    );
  }
  return Promise.resolve(new Response("not found", { status: 404 }));
}

beforeEach(() => {
  unauthorized = false;
  authMode = "local-token";
  emptyButTruncated = false;
  pagedWindows = false;
  nextWindowFails = false;
  pausedThisInstance = false;
  settingsLoadError = null;
  locksError = null;
  osOverride = {};
  lockVictim = false;
  requested = [];
  FakeSocket.install();
  // **모듈 상태를 리셋한다.** `liveClient` 는 싱글턴이라 한 테스트에서
  // `unauthorized` 가 되면 다음 테스트에서 아예 접속하지 않는다(그게 프로덕션
  // 에서는 올바른 동작이다).
  vi.resetModules();
  globalThis.fetch = fakeBackend as typeof fetch;
  sessionStorage.setItem("dbmon.token", "test-token");
});

afterEach(() => {
  // ⚠ **자동 정리에 기대지 않는다.** RTL 의 auto-cleanup 은 `afterEach` 가
  // 전역일 때만 붙는데 이 프로젝트는 `globals: false` 다 — 정리하지 않으면 앞
  // 테스트의 DOM 이 남아 조회 결과가 조용히 어긋난다.
  cleanup();
  globalThis.WebSocket = realWebSocket;
  globalThis.fetch = realFetch;
  sessionStorage.clear();
});

async function renderApp(path: string) {
  // 리셋한 모듈 그래프에서 새로 가져온다 — 정적 import 는 옛 싱글턴을 붙든다.
  const { App } = await import("./App");
  // 재시도를 끄는 이유: 401 재시도 정책은 `main.tsx` 의 관심사이고, 여기서는
  // 화면 전이만 본다.
  const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  return render(
    <QueryClientProvider client={queryClient}>
      <MemoryRouter initialEntries={[path]}>
        <App />
      </MemoryRouter>
    </QueryClientProvider>,
  );
}

describe("MySQL Monitor", () => {
  it("슬로우 쿼리 표와 AWS 계정을 보여준다", async () => {
    await renderApp("/mysql");
    expect(await screen.findByText(SQL)).toBeDefined();
    // 계정 착각을 막는 머리말. `<strong>Account:</strong>` 와 값이 형제라서
    // 머리말 전체(`role=banner`)를 본다.
    expect(screen.getByRole("banner").textContent).toContain("000000000000");
    expect(screen.getByRole("banner").textContent).toContain("ap-northeast-2");
    // 조사 행이 표에 실제로 들어간다.
    expect(screen.getByText(/20,001/)).toBeDefined();
    // **이 화면에는 배지만 있다.** 조작은 RDS 화면 한 곳에서 한다 — 여기 버튼이
    // 남아 있으면 "어느 화면에서 누른 것이 무엇에 적용되나" 를 되묻게 된다.
    expect(await screen.findByText("수집 중")).toBeDefined();
    expect(screen.queryByText("수집 정지")).toBeNull();
    expect(screen.queryByLabelText("정지 대상 선택")).toBeNull();
    // 상태를 표에 보여준다 — 진행 중·추적 끊김·확정이 같아 보이면 하한을
    // 확정값으로 읽는다.
    expect(screen.getByText("확정")).toBeDefined();
    // 워커 식별자는 상태 줄과 사실 표 두 곳에 나온다 — 어느 워커를 멈추는지
    // 헷갈리면 안 되는 값이라 일부러 두 번 적는다.
    expect(screen.getAllByText(/all-local/).length).toBeGreaterThanOrEqual(1);
  });

  /**
   * **인스턴스 목록은 이 화면에 없다.** Metrics 탭이 같은 목록에 CloudWatch 열까지
   * 붙여 보여주므로, 두 화면에 같은 표를 두면 한쪽만 고치게 된다.
   */
  it("인스턴스 지표 표를 여기 두지 않는다", async () => {
    await renderApp("/mysql");
    expect(await screen.findByText(SQL)).toBeDefined();
    expect(screen.queryByText("QPS 추이")).toBeNull();
    // 수집기 사실(워커·리더·마지막 tick)은 남는다 — 슬로우 쿼리를 보다가
    // "지금 수집이 도는가" 를 묻게 되는 곳이 여기다.
    expect(screen.getAllByText(/all-local/).length).toBeGreaterThanOrEqual(1);
  });

  /**
   * **0건이 "없다" 로 읽히면 안 된다.**
   *
   * 서버는 인스턴스가 많거나 구간이 길면 표본을 잘라 읽고 `has_more=true` 로
   * 말한다. 그 표본이 환경 필터에서 전부 빠지면 0건이 온다. 상한 표시는
   * `Pagination` 이 하는데 그건 0건에서 렌더되지 않으므로, 표 안에서 말해야 한다 —
   * 안 그러면 조사하던 사람이 "문제 없음" 으로 결론 낸다.
   */
  /**
   * **느린 이유가 쿼리가 아니라 남의 락이면** 플랜을 들여다볼 일이 아니다. 목록에서 가르고,
   * 막고 있던 세션과 그 문장을 행에서 바로 본다.
   */
  it("락 대기 피해자는 목록에 표시되고, 행을 누르면 블로커가 보인다", async () => {
    lockVictim = true;
    await renderApp("/mysql");
    const badge = await screen.findByText("락 대기");
    expect(badge.getAttribute("title")).toContain("PID 31");

    fireEvent.click(screen.getByText(SQL));
    const dialog = await screen.findByRole("dialog");
    expect(dialog.textContent).toContain("shop.orders");
    expect(dialog.textContent).toContain("app@10.0.1.5");
    expect(dialog.textContent).toContain("memo");
    expect(within(dialog).getByRole("link", { name: /락 탭/ }).getAttribute("href")).toBe(
      `/instance?instance=${encodeURIComponent(INSTANCE)}&tab=locks`,
    );
  });

  it("서버가 상한에 걸려 0건을 주면 '기록이 없다' 로 말하지 않는다", async () => {
    emptyButTruncated = true;
    await renderApp("/mysql");
    expect(await screen.findByText(/조회 상한에 걸려/)).toBeDefined();
    expect(screen.queryByText(/조회 구간\(최근 24시간\)에 기록이 없다/)).toBeNull();
  });

  /**
   * **한 창이 끝이 아니다.**
   *
   * 예전에는 `limit=500` 이 천장이라 표가 그 지점에서 멈췄고, 화면은 그걸 "이게 전부" 로
   * 보여줬다. 서버가 `next_cursor` 를 주므로 끝에 다가가면 다음 창을 이어 붙여야 한다 —
   * 커서를 안 보내면 이 테스트가 1창(2건)에서 멈춘다.
   */
  it("서버가 커서를 주면 다음 창을 이어 붙인다", async () => {
    pagedWindows = true;
    await renderApp("/mysql");
    // 첫 창의 행.
    expect(await screen.findByText("111111")).toBeDefined();
    // 두 번째 창의 행이 **같은 표에** 이어 붙는다. 커서를 안 보내면 여기서 멈춘다.
    expect(await screen.findByText("987654")).toBeDefined();
    // 다 읽었으면 상한 경고를 지운다 — 계속 띄우면 "더 있다" 가 늑대소년이 된다.
    await waitFor(() => {
      expect(screen.queryByText(/조회 상한에 걸렸다/)).toBeNull();
    });
  });

  it("다음 창을 못 읽으면 같은 요청을 되풀이하지 않는다", async () => {
    pagedWindows = true;
    nextWindowFails = true;
    await renderApp("/mysql");
    const attempts = () => requested.filter((u) => u.includes("cursor=")).length;
    await waitFor(() => expect(attempts()).toBe(1));
    await new Promise((resolve) => setTimeout(resolve, 300));
    expect(attempts()).toBe(1);
  });
});

/**
 * 푸터. **공개 저장소로 전환할 것을 전제로 둔다** — 스크린샷만 돌아다닐 때 이름·출처·
 * 라이선스를 읽을 수 있는 유일한 자리다.
 */
describe("푸터", () => {
  it("제품명·저장소 링크·라이선스를 보여준다", async () => {
    await renderApp("/mysql");
    const footer = document.querySelector("footer");
    if (footer === null) throw new Error("푸터가 없다");

    expect(footer.textContent).toContain(
      "AWS Aurora & RDS MySQL Slow Query Monitor",
    );
    expect(footer.textContent).toContain("TeiNam");

    // 저장소 링크는 **개인 프로필이 아니라 이 저장소**를 가리켜야 한다.
    const repo = footer.querySelector<HTMLAnchorElement>(
      'a[href="https://github.com/TeiNam/aws-mysql-monitor"]',
    );
    if (repo === null) {
      throw new Error(`저장소 링크가 없다: ${footer.innerHTML}`);
    }
    // 새 탭으로 열면서 opener 를 넘기지 않는다(탭 탈취 방지).
    expect(repo.rel).toContain("noopener");

    // **없는 허가를 준 것처럼 적지 않는다.** `LICENSE` 가 없는 동안은 README 의 문구와
    // 같아야 한다 — 화면에 `MIT` 가 뜨면 공개 저장소에서 되돌리기 어렵다.
    expect(footer.textContent).toContain("All rights reserved");
    expect(footer.textContent).not.toMatch(/\bMIT\b|Apache/);
  });
});

/**
 * 플릿 메트릭 화면. **한 줄에 두 출처가 섞인다** — CloudWatch(15분)와 자체 수집(5초).
 * 타입만 맞으면 컴파일은 통과하므로, 표가 두 응답의 필드를 실제로 읽는지 DOM 에서 본다.
 */
describe("플릿 메트릭", () => {
  /**
   * **정지를 눌렀으면 이 표도 정지라고 말해야 한다.**
   *
   * `InstanceView.state` 는 등록부 생애 주기이고 정지는 그 위에 겹치는 별개의 사실이다.
   * 이 표가 `state` 만 찍고 있어서, RDS 화면에서 수집을 멈춰도 계속 `collecting` 으로
   * 보였다 — 표가 거짓말을 하면 사람이 "안 멈췄다" 고 판단하고 다시 누른다.
   */
  it("사람이 멈춘 인스턴스를 collecting 으로 보여주지 않는다", async () => {
    await renderApp("/metrics");
    expect(await screen.findByText("mysql84-local")).toBeDefined();
    expect(await screen.findByText("수집")).toBeDefined();
    cleanup();

    pausedThisInstance = true;
    await renderApp("/metrics");
    expect(await screen.findByText("mysql84-local")).toBeDefined();
    expect(await screen.findByText("정지")).toBeDefined();
    expect(screen.queryByText("collecting")).toBeNull();
  });

  it("CloudWatch 값과 실시간 지표를 한 행에 채운다", async () => {
    await renderApp("/metrics");
    expect(await screen.findByText("mysql84-local")).toBeDefined();
    // CloudWatch 열: 단위는 서버가 알려준 것을 따른다(퍼센트 / 이진 바이트).
    expect(screen.getByText("12.5%")).toBeDefined();
    expect(screen.getByText("96MB")).toBeDefined();

    const socket = FakeSocket.latest();
    socket.makeReady();
    socket.deliver({
      t: "status",
      instance_id: INSTANCE,
      metrics: {
        at_ms: Date.now(),
        qps: 13.4,
        slow_per_sec: 0,
        threads_running: 3,
        threads_connected: 5,
        max_connections: 60,
        lock_waits: 0,
        rate_gap_reason: null,
      },
    });

    expect(await screen.findByText("13.4")).toBeDefined();
    // **연결은 모수와 함께 적는다.** 개수만 보면 `5` 가 한가한지 포화 직전인지 알 수 없다.
    expect(await screen.findByText("5 / 60")).toBeDefined();
  });

  /** 모수가 없으면 **개수만** 적는다 — `5 / —` 는 "모수가 0" 으로 읽힌다. */
  it("모수를 모르면 연결 개수만 적는다", async () => {
    await renderApp("/metrics");
    expect(await screen.findByText("mysql84-local")).toBeDefined();

    const socket = FakeSocket.latest();
    socket.makeReady();
    socket.deliver({
      t: "status",
      instance_id: INSTANCE,
      metrics: {
        at_ms: Date.now(),
        qps: 1,
        slow_per_sec: 0,
        threads_running: 3,
        threads_connected: 5,
        // 옛 서버는 이 값을 보내지 않는다.
        max_connections: null,
        lock_waits: 0,
        rate_gap_reason: null,
      },
    });

    expect(await screen.findByText("5")).toBeDefined();
    expect(screen.queryByText(/5 \//)).toBeNull();
  });

  /**
   * **락 대기가 있으면 "누가 막는가" 로 바로 간다.** 숫자만 있으면 다음 질문을 하러 다른
   * 화면을 찾아야 한다. 데드락은 RDS MySQL 의 CloudWatch 에 없어서 직접 센 값을 보여 준다.
   */
  it("락 대기 숫자는 락 탭으로 가고 데드락/초를 보여 준다", async () => {
    await renderApp("/metrics");
    expect(await screen.findByText("mysql84-local")).toBeDefined();

    const socket = FakeSocket.latest();
    socket.makeReady();
    socket.deliver({
      t: "status",
      instance_id: INSTANCE,
      metrics: {
        at_ms: Date.now(),
        qps: 1,
        slow_per_sec: 0,
        threads_running: 3,
        threads_connected: 5,
        max_connections: 60,
        lock_waits: 2,
        deadlocks_per_sec: 0.2,
        lock_timeouts_per_sec: 0,
        rate_gap_reason: null,
      },
    });

    const link = await screen.findByRole("link", { name: "2" });
    expect(link.getAttribute("href")).toBe(
      `/instance?instance=${encodeURIComponent(INSTANCE)}&tab=locks`,
    );
    expect(screen.getByText("0.2")).toBeDefined();
  });
});

describe("인증 거부", () => {
  it("스트림이 거부되면 표에 남아 있던 SQL 이 사라지고 토큰 안내가 나온다", async () => {
    await renderApp("/mysql");
    expect(await screen.findByText(SQL)).toBeDefined();

    // 서버가 재인증에서 거부한다(T-33: 권한이 줄었거나 토큰이 만료됐다).
    unauthorized = true;
    FakeSocket.latest().accept();
    FakeSocket.latest().deliver({ t: "error", code: "unauthorized" });

    await waitFor(() => {
      expect(screen.queryByText(SQL)).toBeNull();
    });
    expect(screen.getByText("접속 토큰이 필요하다")).toBeDefined();
    // 거부된 토큰은 버려야 한다 — 남겨 두면 계속 401 을 만든다.
    expect(sessionStorage.getItem("dbmon.token")).toBeNull();
  });

  /**
   * **안내가 모드마다 달라야 한다.**
   *
   * 배포에 공유 토큰이 있는데 "도커 로그를 보라" 를 말하면 운영자는 존재하지 않는
   * 로그 줄을 찾는다. 토큰이 아예 없으면 찾을 것 자체가 없으므로 "설정에 넣어라" 를
   * 말해야 한다. 셋을 한 문구로 묶었던 것이 이 테스트가 막는 회귀다.
   */
  it.each([
    ["local-token", "docker compose logs dbmon | grep token=", "접속 토큰이 필요하다"],
    ["shared-token", "값을 붙여넣는다", "접속 토큰이 필요하다"],
    [
      "unconfigured",
      "DBMON__HTTP__AUTH_TOKEN=$(openssl rand -hex 32)",
      "이 배포에는 인증 수단이 없다",
    ],
  ])("%s 모드는 그 모드에 맞는 안내를 보여준다", async (mode, hint, heading) => {
    authMode = mode;
    await renderApp("/mysql");
    unauthorized = true;
    FakeSocket.latest().accept();
    FakeSocket.latest().deliver({ t: "error", code: "unauthorized" });

    // **힌트를 기다린다, 머리말이 아니다.** `local-token`·`shared-token`·모드 미도착이
    // 같은 머리말을 쓰므로 머리말은 쿼리가 해결되기 전에도 통과한다 — 그 뒤의 동기
    // 검사가 아직 기본 문구를 보고 실패했다.
    expect(await screen.findByText((t) => t.includes(hint))).toBeDefined();
    expect(screen.getByText(heading)).toBeDefined();
  });

  /**
   * **붙여넣기 칸이 실제로 토큰을 저장한다.**
   *
   * 이게 없으면 배포에서 `?token=…` 이 유일한 경로가 되고, 그 값은 첫 요청이 나간
   * 뒤에야 주소창에서 지워진다 — 그 사이 ALB 액세스 로그에 admin 자격증명이 남는다.
   */
  it("shared-token 모드에서 토큰을 붙여넣으면 세션에 저장된다", async () => {
    authMode = "shared-token";
    // 새로고침을 가로챈다 — jsdom 에서 실제로 다시 읽을 수는 없다.
    let reloaded = false;
    const loc = window.location;
    Object.defineProperty(window, "location", {
      configurable: true,
      value: { ...loc, reload: () => { reloaded = true; } },
    });

    await renderApp("/mysql");
    unauthorized = true;
    FakeSocket.latest().accept();
    FakeSocket.latest().deliver({ t: "error", code: "unauthorized" });

    // 401 을 받으면 낡은 토큰을 버린다 — 여기서 시작점이 비어 있어야 한다.
    await waitFor(() => {
      expect(sessionStorage.getItem("dbmon.token")).toBeNull();
    });

    const input = await screen.findByLabelText("접속 토큰");
    fireEvent.change(input, { target: { value: "  " + "z".repeat(32) + "  " } });
    fireEvent.click(screen.getByRole("button", { name: "저장하고 다시 읽기" }));

    // **공백을 잘라서 저장한다.** 헤더에 공백이 들어가면 서버가 못 맞춘다.
    expect(sessionStorage.getItem("dbmon.token")).toBe("z".repeat(32));
    expect(reloaded).toBe(true);

    Object.defineProperty(window, "location", { configurable: true, value: loc });
  });
});

describe("다이제스트·통계·플랜·인스턴스 화면", () => {
  it("다이제스트 표가 집계 값을 읽는다", async () => {
    await renderApp("/cloudwatch");
    expect(await screen.findByText("21")).toBeDefined(); // exec count
    expect(screen.getByText("186.77")).toBeDefined(); // total time (s)
    expect(screen.getByText("loadgen")).toBeDefined();
  });

  it("천장에 걸리면 통계 화면이 그 사실을 말한다", async () => {
    await renderApp("/statistics");
    // 조용히 자르지 않는다 — 이 문구가 없으면 "그만큼만 실행됐다" 로 읽힌다.
    expect(await screen.findByText(/조회 상한에 걸려/)).toBeDefined();
    expect(screen.getByText(/읽기 58/)).toBeDefined();
  });

  /**
   * **기본은 표(plan) 탭이다.** 그래프는 한 번 눌러야 나온다.
   *
   * 탭 순서를 바꿨을 때 이 테스트가 "그래프가 없다" 로 깨졌다 — 기본 뷰가 무엇인지를
   * 고정하고 있었다는 뜻이고, 그건 고정해 둘 값어치가 있다. 그래서 둘 다 확인한다.
   */
  it("플랜 화면은 표를 먼저 보여주고, 그래프 탭으로 바꿀 수 있다", async () => {
    await renderApp("/plan");
    // 표: `message` 만 있는 계획도 행으로 나온다(조건 열에 그대로).
    expect(await screen.findByRole("columnheader", { name: "Node Type" })).toBeDefined();
    expect(await screen.findAllByText("No tables used")).toHaveLength(1);
    // 아직 계획 그래프는 없다.
    expect(screen.queryByRole("img", { name: /실행계획 노드/ })).toBeNull();

    // 그래프 탭으로. **`fireEvent` 로 누른다** — DOM 의 `.click()` 은 상태 갱신이
    // `act()` 밖에서 일어나 다음 단정까지 렌더가 반영되지 않을 수 있다(실제로 그래서
    // 표가 그대로 보였다).
    fireEvent.click(await screen.findByRole("tab", { name: "그래프" }));
    // SVG 는 `<text>` 와 툴팁 `<title>` 둘에 같은 문자열을 담으므로 둘 다 세어 준다.
    expect(await screen.findAllByText("No tables used")).toHaveLength(2);
    expect(screen.getByRole("img", { name: /실행계획 노드/ })).toBeDefined();
  });

  /**
   * 옵션 탭이 실제로 테마를 바꾸는지 — nav → 화면 → `<html class="dark">` 배선을 본다.
   * 조각마다 테스트가 있어도 이 사슬이 끊기면 "눌러도 안 바뀐다" 가 된다.
   */
  /**
   * **설정 화면이 서버 값을 실제로 읽는지.** 타입만 맞으면 컴파일은 통과한다 —
   * 필드 이름이 어긋나면 화면이 빈 입력을 보여주고, 그건 "설정이 비어 있다" 로 읽힌다.
   */
  it("설정 화면이 저장된 값을 그린다", async () => {
    await renderApp("/options");
    // AI 절: 모델 ID 가 입력값으로 들어와야 한다.
    expect(
      await screen.findByDisplayValue("global.anthropic.claude-sonnet-5"),
    ).toBeDefined();
    // 탐색 범위: 리전 목록이 텍스트 영역에 들어오고 칩에 이름이 붙는다.
    expect(screen.getByDisplayValue("ap-northeast-2")).toBeDefined();
    // 리전 이름은 여러 곳에 붙는다(칩·머리말·힌트) — 하나라도 있으면 된다.
    expect(screen.getAllByText("ap-northeast-2 (서울)").length).toBeGreaterThan(0);
    // 인증: 파일 설정이 허용하지 않으면 "인증 없음" 을 고를 수 없다.
    expect(screen.getByText(/배포 설정이 허용하지 않는다/)).toBeDefined();
  });

  /**
   * **읽기 실패를 정상으로 보여주지 않는다.** 이 경고가 없으면 관리자가 빈 설정을
   * 정상으로 보고 저장을 눌러 실제 설정을 지우려 한다.
   */
  it("설정을 읽지 못하면 저장하지 말라고 말한다", async () => {
    settingsLoadError = "설정 문서(version 3)를 읽을 수 없다";
    await renderApp("/options");
    expect(await screen.findByText(/설정을 읽지 못했다/)).toBeDefined();
    expect(screen.getByText(/저장하지 말고/)).toBeDefined();
  });

  it("옵션 화면에서 다크를 고르면 문서에 적용된다", async () => {
    await renderApp("/options");
    const dark = (await screen.findByLabelText(/다크/)) as HTMLInputElement;
    expect(document.documentElement.classList.contains("dark")).toBe(false);
    dark.click();
    expect(document.documentElement.classList.contains("dark")).toBe(true);

    (screen.getByLabelText(/라이트/) as HTMLInputElement).click();
    expect(document.documentElement.classList.contains("dark")).toBe(false);
  });

  it("RDS 화면이 태그와 수집 여부를 보여준다", async () => {
    await renderApp("/rds");
    expect(await screen.findByText("env=dev")).toBeDefined();
    expect(screen.getByText("team=dba")).toBeDefined();
    expect(screen.getByText("수집")).toBeDefined();
  });

  /**
   * 정지 조작은 **이 화면에만** 있다. 위쪽 셀렉터는 전체·환경만 담고, 개별 인스턴스는
   * 표의 행 버튼이 맡는다 — 500대 등록부에서 셀렉터가 500줄이 되지 않게 한다.
   */
  it("RDS 화면에서 전체·환경은 셀렉터로, 개별 인스턴스는 행 버튼으로 정지한다", async () => {
    await renderApp("/rds");
    const select = (await screen.findByLabelText("정지 대상 선택")) as HTMLSelectElement;
    // **상태가 오기 전에는 전부 비활성이다** — 권한을 모르는 채로 누를 수 있게 두면
    // 403 을 받는다. 그래서 상태가 온 뒤에 판정한다.
    await screen.findByText("수집 중");
    const options = [...select.options].map((o) => ({ value: o.value, disabled: o.disabled }));

    // 전체는 전 환경 스코프 admin 이므로 누를 수 있다.
    expect(options[0]).toEqual({ value: "*", disabled: false });
    // 등록부에 보이는 환경(`env=dev` 태그 하나)이 선택지가 된다. 코드에 박은 목록이
    // 아니라 응답에서 만들므로 스코프 밖 환경이 제시되지 않는다.
    expect(options.map((o) => o.value)).toContain("env:dev");
    // **인스턴스는 셀렉터에 없다.**
    expect(options.some((o) => o.value.startsWith("id:"))).toBe(false);

    // 멈춘 것이 없으므로 상단 버튼은 "정지" 다.
    expect(screen.getByText("수집 정지")).toBeDefined();
    // 표의 행마다 개별 정지 버튼이 있다.
    expect(screen.getByRole("button", { name: /^정지$/ })).toBeDefined();
  });
});

describe("인스턴스 락 탭", () => {
  const LOCKS_PATH = `/instance?instance=${encodeURIComponent(INSTANCE)}&tab=locks`;

  /**
   * **블로커가 무엇을 실행했는지가 이 탭의 이유다.** 처리목록에서 블로커는 `Sleep` 일 뿐이고
   * Database Insights 도 MySQL 에서는 쥐고 있는 쪽을 보여주지 않는다.
   */
  it("유휴 블로커와 그 트랜잭션 문장을 보여 주고, CloudWatch 는 묻지 않는다", async () => {
    await renderApp(LOCKS_PATH);
    expect(await screen.findByText("shop.orders")).toBeDefined();
    // 대기 표의 블로커와 트랜잭션 표의 같은 세션 — 두 곳 모두 유휴다.
    expect(screen.getAllByText("유휴")).toHaveLength(2);
    expect(screen.getByText(/1건은 숨겼다/)).toBeDefined();
    // 메트릭 전용 조작은 숨고, **CloudWatch 를 부르지 않는다**(요청 수로 과금된다).
    expect(screen.queryByLabelText("조회 범위")).toBeNull();
    expect(requested.some((u) => u.startsWith("/api/metrics/instance"))).toBe(false);

    // 대기 표의 블로커와 트랜잭션 표의 같은 세션 — 같은 문장 목록이다.
    const statementButtons = screen.getAllByRole("button", { name: "문장 2개" });
    expect(statementButtons).toHaveLength(2);
    fireEvent.click(statementButtons[0] as HTMLElement);
    const dialog = await screen.findByRole("dialog");
    // 포매터가 줄을 바꿔 놓으므로 공백 종류는 보지 않는다.
    expect(dialog.textContent).toMatch(/FOR\s+UPDATE/);
    expect(dialog.textContent).toContain("memo");
    fireEvent.click(screen.getByRole("button", { name: "닫기" }));

    // 메트릭 탭으로 돌아가면 범위 고르기가 다시 나온다.
    fireEvent.click(screen.getByRole("tab", { name: "메트릭" }));
    expect(await screen.findByLabelText("조회 범위")).toBeDefined();
  });

  it("대상 DB 가 거부하면 무엇을 확인할지 말한다", async () => {
    locksError = "target_forbidden";
    await renderApp(LOCKS_PATH);
    expect(await screen.findByText(/모니터링 계정을 거부했다/)).toBeDefined();
    expect(screen.getByText("target_forbidden")).toBeDefined();
  });
});

describe("인스턴스 OS 지표 탭", () => {
  const OS_PATH = `/instance?instance=${encodeURIComponent(INSTANCE)}&tab=os`;

  it("계열의 최댓값과 프로세스·파일시스템을 보여 주고, CloudWatch 메트릭은 묻지 않는다", async () => {
    await renderApp(OS_PATH);
    expect(await screen.findByText("mysqld: ib_log")).toBeDefined();
    expect(screen.getByText("최대 91.5%")).toBeDefined();
    expect(screen.getByRole("heading", { name: "디스크 rdsdev" })).toBeDefined();
    expect(screen.getByText("/rdsdbdata")).toBeDefined();
    expect(screen.getByText("합계")).toBeDefined();
    expect(requested.some((u) => u.startsWith("/api/metrics/instance"))).toBe(false);

    fireEvent.change(screen.getByLabelText("OS 지표 범위"), { target: { value: "60" } });
    await waitFor(() => expect(requested.some((u) => u.endsWith("os-metrics?minutes=60"))).toBe(true));
  });

  it("꺼짐과 못 읽음을 다르게 말한다", async () => {
    osOverride = { status: "disabled", interval_secs: 0, series: [], timestamps_ms: [], latest: null };
    await renderApp(OS_PATH);
    expect(await screen.findByText(/Enhanced Monitoring 이 꺼져 있다/)).toBeDefined();
    cleanup();

    osOverride = { ...osOverride, status: "failed", failed: "접근 거부" };
    await renderApp(OS_PATH);
    expect(await screen.findByText(/로그를 읽지 못했다/)).toBeDefined();
    expect(screen.getByText("접근 거부")).toBeDefined();
  });
});
