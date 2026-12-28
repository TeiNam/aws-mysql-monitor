import { useMemo } from "react";
import {
  Info,
  Layers,
  ListTree,
  Repeat2,
  Settings2,
  Table2,
  type LucideIcon,
} from "lucide-react";
import {
  NODE_STYLE,
  layoutPlan,
  parsePlan,
  type NodeKind,
  type PlacedNode,
} from "../lib/plan-graph";
import { costShare, maxCost } from "../lib/plan-rows";

interface PlanGraphProps {
  /** 저장된 플랜 JSON(마스킹됨). */
  json: string;
}

/** 종류는 색과 **아이콘 둘 다**로 구분한다 — 색만으로는 못 읽는 사람이 있다. */
const NODE_ICON: Record<NodeKind, LucideIcon> = {
  select: ListTree,
  operation: Settings2,
  loop: Repeat2,
  table: Table2,
  subquery: Layers,
  message: Info,
};

const INT = new Intl.NumberFormat("en-US", { maximumFractionDigits: 0 });
const COST = new Intl.NumberFormat("en-US", { maximumFractionDigits: 2 });

const EDGE_MIN = 1.5;
const EDGE_MAX = 8;

/** 자식이 넘기는 행 수의 자릿수만큼 굵게. 1억 행이어도 카드보다 굵어지지 않는다. */
function edgeWidth(rows: number | undefined): number {
  return Math.min(EDGE_MAX, EDGE_MIN + Math.log10(Math.max(1, rows ?? 1)));
}

/**
 * 실행계획 그래프.
 *
 * 선만 SVG 로 그리고 카드는 HTML 이다. 긴 이름을 폭에 맞춰 줄이는 일을 CSS 가 하고,
 * 테마 색(다크 모드 포함)을 다른 화면과 같은 클래스로 쓰며, 텍스트가 DOM 에 남아
 * **검색·복사·스크린리더**가 된다.
 */
export function PlanGraph({ json }: PlanGraphProps) {
  const layout = useMemo(() => {
    const graph = parsePlan(json);
    return graph === null ? null : layoutPlan(graph);
  }, [json]);

  if (layout === null) {
    return (
      <p className="rounded-md bg-amber-50 p-3 text-sm text-amber-800">
        계획 JSON 을 읽지 못했다. 아래 원문을 확인한다 — 형식이 예상과 다르다.
      </p>
    );
  }

  const byId = new Map(layout.nodes.map((n) => [n.id, n]));
  const max = maxCost(layout.nodes.map((node) => ({ node })));

  return (
    <figure>
      <div
        tabIndex={0}
        role="region"
        aria-label="실행계획 그래프"
        className="overflow-x-auto rounded-xl border border-gray-200 bg-gray-50 bg-[radial-gradient(var(--color-gray-200)_1px,transparent_1px)] bg-size-[20px_20px] focus-visible:ring-2 focus-visible:ring-blue-500 focus-visible:outline-none"
      >
        <div className="relative" style={{ width: layout.width, height: layout.height }}>
          <svg
            aria-hidden="true"
            width={layout.width}
            height={layout.height}
            className="absolute inset-0 fill-none stroke-gray-300"
          >
            {layout.edges.map(({ from, to }) => {
              const a = byId.get(from);
              const b = byId.get(to);
              if (a === undefined || b === undefined) return null;
              const x1 = a.x + a.width;
              const y1 = a.y + a.height / 2;
              const y2 = b.y + b.height / 2;
              const mid = (x1 + b.x) / 2;
              return (
                <path
                  key={`${from}-${to}`}
                  d={`M ${x1} ${y1} C ${mid} ${y1}, ${mid} ${y2}, ${b.x} ${y2}`}
                  strokeWidth={edgeWidth(b.rows)}
                />
              );
            })}
          </svg>
          <ol aria-label={`실행계획 노드 ${layout.nodes.length}개`}>
            {layout.nodes.map((node) => (
              <PlanNodeCard key={node.id} node={node} share={costShare(max, node)} />
            ))}
          </ol>
        </div>
      </div>
      <figcaption className="mt-2 text-xs text-gray-500">
        카드 아래 막대는 가장 큰 비용 대비 누적 비용, 선 굵기는 다음 단계로 넘기는 예상 행 수다.
      </figcaption>
    </figure>
  );
}

function PlanNodeCard({ node, share }: { node: PlacedNode; share: number | null }) {
  const Icon = NODE_ICON[node.kind];
  // 행 수와 비용은 아래 줄에 따로 크게 보여준다.
  const notes = node.details.filter((d) => !/^(Rows|Cost): /.test(d)).join(" · ");
  return (
    <li
      // 잘린 글자의 전문은 툴팁으로 남긴다 — 숨기지 않고 좁힌다.
      title={[node.label, ...node.details, node.condition].filter(Boolean).join("\n")}
      style={{ left: node.x, top: node.y, width: node.width, height: node.height }}
      className={`absolute flex flex-col overflow-hidden rounded-xl border bg-white shadow-sm transition-shadow hover:shadow-md ${
        node.kind === "message" ? "border-dashed border-gray-300" : "border-gray-200"
      }`}
    >
      <div className="flex min-h-0 flex-1 items-center gap-2.5 px-3">
        <span
          className={`flex size-8 shrink-0 items-center justify-center rounded-lg ${NODE_STYLE[node.kind].tile}`}
        >
          <Icon className="size-4" aria-hidden="true" />
        </span>
        <div className="min-w-0 flex-1">
          <div className="flex items-center gap-1.5">
            <span className="truncate text-sm font-semibold text-gray-900">{node.label}</span>
            {node.fullScan === true ? (
              <span className="ml-auto shrink-0 rounded-full bg-amber-100 px-1.5 text-xs font-medium text-amber-800">
                풀스캔
              </span>
            ) : null}
          </div>
          {notes === "" ? null : <p className="truncate text-xs text-gray-500">{notes}</p>}
        </div>
      </div>
      {node.rows === undefined && node.cost === undefined ? null : (
        <dl className="flex justify-between gap-3 px-3 pb-2 text-xs tabular-nums">
          {node.rows === undefined ? null : <Metric label="행" value={INT.format(node.rows)} />}
          {node.cost === undefined ? null : <Metric label="비용" value={COST.format(node.cost)} />}
        </dl>
      )}
      {share === null ? null : (
        <div className="h-1 shrink-0 bg-gray-100" aria-hidden="true">
          <div className="h-full bg-blue-500" style={{ width: `${share}%` }} />
        </div>
      )}
    </li>
  );
}

function Metric({ label, value }: { label: string; value: string }) {
  return (
    <div className="flex min-w-0 gap-1">
      <dt className="shrink-0 text-gray-500">{label}</dt>
      <dd className="truncate font-medium text-gray-800">{value}</dd>
    </div>
  );
}
