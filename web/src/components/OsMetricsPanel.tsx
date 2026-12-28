/**
 * OS 지표 탭 — Enhanced Monitoring 이 호스트에서 직접 잰 값.
 *
 * CloudWatch 메트릭에는 없는 것(프로세스별 CPU, 디스크 대기 시간, 스왑)이 여기 있다.
 * 로그를 읽는 일이라 **탭이 열려 있을 때만** 묻고, 서버가 30초 캐시한다.
 */

import { useQuery } from "@tanstack/react-query";
import { type ReactNode, useMemo, useState } from "react";
import { fetchInstanceOsMetrics, queryKeys } from "../lib/api";
import { EMPTY, fmtClock, fmtInt } from "../lib/format";
import { fillGaps, formatMetric, gapIndexes } from "../lib/metrics";
import type { OsFileSystem, OsMetricsResponse, OsProcess, OsSeries, OsSnapshot } from "../lib/types";
import { EmptyRow, ErrorNotice, Note, Pending } from "./Notices";
import { Sparkline } from "./Sparkline";
import { COL_GROW, LABEL, SELECT, TABLE, TBODY, TD, TD_NUM, TH, TH_NUM, TR } from "./ui";

const REFRESH_MS = 60_000;

/** 서버 상한이 180분이다. 1초 주기면 긴 범위는 앞쪽이 잘린다(서버가 알려 준다). */
const RANGES = [
  { label: "15분", minutes: 15 },
  { label: "1시간", minutes: 60 },
  { label: "3시간", minutes: 180 },
] as const;

export function OsMetricsPanel({ instanceId }: { instanceId: string }) {
  const [minutes, setMinutes] = useState<number>(RANGES[0].minutes);
  const os = useQuery({
    queryKey: queryKeys.instanceOsMetrics(instanceId, minutes),
    queryFn: ({ signal }) => fetchInstanceOsMetrics(instanceId, minutes, signal),
    refetchInterval: REFRESH_MS,
  });

  return (
    <div className="space-y-6">
      <label className={LABEL}>
        범위
        <select
          className={SELECT}
          value={String(minutes)}
          onChange={(e) => setMinutes(Number(e.target.value))}
          aria-label="OS 지표 범위"
        >
          {RANGES.map((r) => (
            <option key={r.minutes} value={r.minutes}>
              {r.label}
            </option>
          ))}
        </select>
      </label>
      {os.error !== null ? (
        <ErrorNotice error={os.error} onRetry={() => void os.refetch()} />
      ) : os.data === undefined ? (
        <Pending label="Enhanced Monitoring 로그를 읽는 중…" />
      ) : (
        <OsMetrics data={os.data} />
      )}
    </div>
  );
}

function OsMetrics({ data }: { data: OsMetricsResponse }) {
  const gaps = useMemo(
    () => gapIndexes(data.timestamps_ms, data.interval_secs),
    [data.timestamps_ms, data.interval_secs],
  );
  const times = useMemo(
    () => fillGaps(data.timestamps_ms, gaps, (i) => data.timestamps_ms[i] ?? 0),
    [data.timestamps_ms, gaps],
  );
  if (data.status === "disabled") {
    return (
      <Note>
        이 인스턴스는 <strong>Enhanced Monitoring 이 꺼져 있다.</strong> RDS 콘솔의 수정 화면이나{" "}
        <span className="font-mono">
          aws rds modify-db-instance --monitoring-interval 60 --monitoring-role-arn …
        </span>{" "}
        로 켠다. 켠 뒤 다음 탐색이 돌면 여기에 나온다. 로그 저장 비용은 주기가 짧을수록 커진다.
      </Note>
    );
  }
  if (data.status === "stream_missing") {
    return (
      <Note>
        <span className="font-mono">RDSOSMetrics</span> 로그 그룹에 이 인스턴스의 스트림이 없다 —
        Enhanced Monitoring 이 꺼져 있거나, 방금 켜서 아직 첫 기록이 오지 않았다.
      </Note>
    );
  }
  if (data.status === "failed") {
    return (
      <p className="text-sm font-medium text-red-700" role="alert">
        ⚠ Enhanced Monitoring 로그를 읽지 못했다 — 값이 없는 것이 아니다. 사유:{" "}
        <span className="font-mono">{data.failed}</span>
      </p>
    );
  }
  return (
    <>
      <ReadNote data={data} />
      {groupSeries(data.series).map(([group, series]) => (
        <section key={group}>
          <h3 className="mb-2 text-sm font-medium text-gray-900">{group}</h3>
          <div className="grid grid-cols-1 gap-3 sm:grid-cols-2 lg:grid-cols-4 xl:grid-cols-5">
            {series.map((s) => (
              <SeriesTile key={s.name} series={s} times={times} gaps={gaps} />
            ))}
          </div>
        </section>
      ))}
      {data.latest === null ? null : <Snapshot snap={data.latest} />}
    </>
  );
}

function ReadNote({ data }: { data: OsMetricsResponse }) {
  const first = data.timestamps_ms[0];
  return (
    <Note>
      {data.interval_secs === null ? "주기 미확인" : `${data.interval_secs}초 주기`} · 표본{" "}
      {fmtInt(data.timestamps_ms.length)}개
      {data.latest === null ? (
        <strong className="ml-2 text-amber-700">이 구간에는 기록이 없다.</strong>
      ) : (
        <>
          {" "}
          · 마지막 기록 {fmtClock(data.latest.at_ms, "KST")} (KST)
          {data.latest.vcpus === null ? null : ` · vCPU ${data.latest.vcpus}개`}
          {data.latest.memory_total_bytes === null
            ? null
            : ` · 메모리 ${formatMetric(data.latest.memory_total_bytes, "bytes")}`}
          {data.latest.uptime === null ? null : ` · 가동 ${data.latest.uptime}`}
        </>
      )}
      {data.truncated && first !== undefined ? (
        <strong className="ml-2 text-amber-700">
          ⚠ 끝까지 읽지 못해 {fmtClock(first, "KST")} 이후만 보여 준다. 범위를 좁힌다.
        </strong>
      ) : null}
      {data.foreign_events > 0 ? (
        <strong className="ml-2 text-amber-700">
          ⚠ 다른 이름으로 찍힌 기록 {fmtInt(data.foreign_events)}건을 뺐다 — 이름 변경이나
          블루/그린 전환 직후에 생긴다.
        </strong>
      ) : null}
      {data.unparsed_events > 0 ? (
        <strong className="ml-2 text-amber-700">
          ⚠ 해석하지 못한 기록 {fmtInt(data.unparsed_events)}건을 뺐다.
        </strong>
      ) : null}
    </Note>
  );
}

function SeriesTile({
  series,
  times,
  gaps,
}: {
  series: OsSeries;
  times: readonly number[];
  gaps: ReadonlySet<number>;
}) {
  const known = series.values.filter((v) => v !== null);
  // 평균에 묻히는 순간 부하를 보려고 켜는 기능이라 최댓값을 함께 적는다.
  const max = known.length === 0 ? null : known.reduce((a, b) => Math.max(a, b));
  return (
    <div className="rounded-lg border border-gray-200 bg-white p-3">
      <div className="text-xs font-medium text-gray-600" title={series.name}>
        {series.label}
      </div>
      <div className="mt-1 flex items-baseline justify-between gap-2">
        <span className="text-lg font-semibold text-gray-900 tabular-nums">
          {formatMetric(series.values.at(-1) ?? null, series.unit)}
        </span>
        <span className="text-xs text-gray-500 tabular-nums">
          최대 {formatMetric(max, series.unit)}
        </span>
      </div>
      <div className="mt-1">
        <Sparkline
          values={fillGaps(series.values, gaps, () => null)}
          times={times}
          label={`${series.label} 추이`}
          width={180}
          height={32}
        />
      </div>
    </div>
  );
}

function Snapshot({ snap }: { snap: OsSnapshot }) {
  return (
    <>
      <Table
        title={`프로세스·스레드 (${fmtInt(snap.processes.length)})`}
        hint="마지막 기록의 값, CPU 많이 쓰는 순. 같은 프로세스(TGID)의 스레드는 메모리를 함께 쓰므로 더하지 않는다."
        head={
          <tr>
            <th className={`${TH} ${COL_GROW}`}>이름</th>
            <th className={TH_NUM}>PID</th>
            <th className={TH_NUM}>TGID</th>
            <th className={TH_NUM}>CPU</th>
            <th className={TH_NUM}>메모리</th>
            <th className={TH_NUM}>RSS</th>
            <th className={TH_NUM}>VSS</th>
          </tr>
        }
      >
        {snap.processes.length === 0 ? (
          <EmptyRow colSpan={7}>프로세스 목록이 기록에 없다.</EmptyRow>
        ) : (
          snap.processes.map((p, i) => <ProcessRow key={p.id ?? `${p.name}-${i}`} process={p} />)
        )}
      </Table>
      <Table
        title="파일시스템"
        head={
          <tr>
            <th className={`${TH} ${COL_GROW}`}>마운트</th>
            <th className={TH_NUM}>사용</th>
            <th className={TH_NUM}>전체</th>
            <th className={TH_NUM}>사용률</th>
            <th className={TH_NUM}>inode 사용률</th>
          </tr>
        }
      >
        {snap.file_systems.length === 0 ? (
          <EmptyRow colSpan={5}>파일시스템 정보가 기록에 없다.</EmptyRow>
        ) : (
          snap.file_systems.map((f) => (
            <FileSystemRow key={`${f.name}-${f.mount_point}`} fileSystem={f} />
          ))
        )}
      </Table>
    </>
  );
}

function ProcessRow({ process: p }: { process: OsProcess }) {
  return (
    <tr className={TR}>
      <td className={TD}>
        {p.name}
        {p.id === null ? <span className="ml-2 text-xs text-gray-500">합계</span> : null}
      </td>
      <td className={TD_NUM}>{p.id ?? EMPTY}</td>
      <td className={TD_NUM}>{p.tgid ?? EMPTY}</td>
      <td className={TD_NUM}>{formatMetric(p.cpu_pct, "percent")}</td>
      <td className={TD_NUM}>{formatMetric(p.memory_pct, "percent")}</td>
      <td className={TD_NUM}>{formatMetric(p.rss_bytes, "bytes")}</td>
      <td className={TD_NUM}>{formatMetric(p.vss_bytes, "bytes")}</td>
    </tr>
  );
}

function FileSystemRow({ fileSystem: f }: { fileSystem: OsFileSystem }) {
  return (
    <tr className={TR}>
      <td className={TD} title={f.name}>
        {f.mount_point}
      </td>
      <td className={TD_NUM}>{formatMetric(f.used_bytes, "bytes")}</td>
      <td className={TD_NUM}>{formatMetric(f.total_bytes, "bytes")}</td>
      <td className={TD_NUM}>{formatMetric(f.used_pct, "percent")}</td>
      <td className={TD_NUM}>{formatMetric(f.used_inode_pct, "percent")}</td>
    </tr>
  );
}

interface TableProps {
  title: string;
  hint?: string;
  head: ReactNode;
  children: ReactNode;
}

function Table({ title, hint, head, children }: TableProps) {
  return (
    <section>
      <h3 className="text-sm font-medium text-gray-900">{title}</h3>
      {hint === undefined ? null : <Note>{hint}</Note>}
      <div className="mt-2 overflow-x-auto">
        <table className={TABLE}>
          <thead>{head}</thead>
          <tbody className={TBODY}>{children}</tbody>
        </table>
      </div>
    </section>
  );
}

/** 서버가 준 순서를 지키며 묶는다. */
function groupSeries(series: readonly OsSeries[]): [string, OsSeries[]][] {
  return [...new Set(series.map((s) => s.group))].map((group) => [
    group,
    series.filter((s) => s.group === group),
  ]);
}
