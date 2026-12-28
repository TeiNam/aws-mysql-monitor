/**
 * MySQL `EXPLAIN FORMAT=JSON` → 그래프.
 *
 * # 왜 순수 함수인가
 *
 * 참조 대시보드는 캔버스에 그리면서 파싱까지 같은 `useEffect` 안에서 했다. 그래서
 * 플랜 모양이 조금만 달라도(테이블 셋 이상, `grouping_operation`, `union`) 화면이
 * 조용히 비었다 — 노드가 안 그려지는지 파싱이 실패했는지 구분할 수 없다.
 *
 * 여기서는 **그래프를 먼저 만들고** 그리기는 컴포넌트에 맡긴다. 그래서 모양별로
 * 테스트할 수 있고, 모르는 구조를 만나면 그 사실을 노드로 남길 수 있다.
 *
 * # 신뢰하지 않는다
 *
 * 입력은 저장된 문자열이다. 오래된 레코드나 다른 MySQL 버전의 형식이 올 수 있으므로
 * 모든 필드를 좁혀서 읽는다.
 *
 * # 모르는 키도 따라간다
 *
 * 아는 키만 읽으면 그 아래 테이블이 **말없이 사라져** 단순한 계획처럼 보인다(윈도 함수가 든
 * v1 계획이 `Select` 하나로 그려졌다). 그래서 계획 조각을 품은 키는 이름을 몰라도 그 이름
 * 그대로 노드로 만들고 내려간다. 비용·열 목록처럼 조각이 없는 키만 무시한다.
 */

export type NodeKind = "select" | "operation" | "loop" | "table" | "subquery" | "message";

export interface PlanNode {
  id: string;
  kind: NodeKind;
  label: string;
  /** 라벨 아래 줄들 (`Cost: …`, `Rows: …`). 그래프 카드가 쓴다. */
  details: string[];
  depth: number;
  children: string[];

  // ── 표(Simple) 뷰가 쓰는 **구조화된 값** ─────────────────────────────────
  //
  // 그래프는 문자열 몇 줄로 충분하지만 표는 열마다 정렬·비교를 해야 한다. 문자열을
  // 다시 파싱하는 것은 같은 정보를 두 번 해석하는 것이고, 형식이 바뀌면 한쪽만 깨진다.
  /** 대상 테이블·CTE 이름. 연산 노드에는 없다. */
  entity?: string;
  /** 이 노드까지의 비용. v1 은 `cost_info`, v2 는 `estimated_total_cost`. */
  cost?: number;
  /** 예상 행 수. */
  rows?: number;
  /** 실제 소요 시간(ms). **`EXPLAIN ANALYZE`(v2) 에만 있다** — 없으면 표에 `—`. */
  timeMs?: number;
  /** 붙은 조건(`attached_condition`)·인덱스 조건. */
  condition?: string;
  /** 사용한 인덱스. */
  key?: string;
  /** 실제 테이블을 처음부터 끝까지 읽나. 임시 테이블을 읽는 것은 정상이라 뺀다. */
  fullScan?: boolean;
}

export interface PlanGraph {
  nodes: PlanNode[];
  edges: Array<{ from: string; to: string }>;
}

function isRecord(v: unknown): v is Record<string, unknown> {
  return v !== null && typeof v === "object" && !Array.isArray(v);
}

function str(v: unknown): string | null {
  return typeof v === "string" ? v : null;
}

function num(v: unknown): number | null {
  if (typeof v === "number" && Number.isFinite(v)) return v;
  // MySQL 은 `cost_info` 값을 문자열로 준다 ("353891.58").
  if (typeof v === "string") {
    const n = Number(v);
    return Number.isFinite(n) ? n : null;
  }
  return null;
}

/** 문자열 하나 또는 문자열 배열을 배열로. */
function strs(v: unknown): string[] {
  return (Array.isArray(v) ? v : [v]).filter((x): x is string => typeof x === "string");
}

function records(v: unknown): Record<string, unknown>[] {
  return (Array.isArray(v) ? v : [v]).filter(isRecord);
}

const PLAN_MARKS = ["table_name", "query_block", "nested_loop", "message", "operation"];

/** 안쪽 어딘가에 계획 조각이 있나. */
function holdsPlan(v: unknown): boolean {
  if (Array.isArray(v)) return v.some(holdsPlan);
  if (!isRecord(v)) return false;
  return PLAN_MARKS.some((k) => k in v) || Object.values(v).some(holdsPlan);
}

/**
 * v1 에서 자식을 담는 키와 라벨. **순서가 그리는 순서다** — MySQL JSON 의 키 순서에 기대면
 * 같은 플랜이 실행마다 다르게 그려진다. 여기 없는 키는 이름순으로 뒤에 붙는다.
 */
const V1_LABELS: ReadonlyMap<string, string> = new Map([
  ["ordering_operation", "Ordering"],
  ["duplicates_removal", "Duplicates removal"],
  ["windowing", "Window"],
  ["grouping_operation", "Grouping"],
  ["buffer_result", "Buffer result"],
  ["insert_from", "Insert from"],
  ["nested_loop", "Nested loop"],
  ["table", "Table"],
  ["union_result", "Union result"],
  ["intersect_result", "Intersect result"],
  ["except_result", "Except result"],
  ["unary_result", "Unary result"],
  ["query_specifications", "Select"],
  ["query_block", "Select"],
  ["materialized_from_subquery", "Subquery"],
  ["attached_subqueries", "Subquery"],
  ["select_list_subqueries", "Subquery (SELECT list)"],
  ["group_by_subqueries", "Subquery (GROUP BY)"],
  ["having_subqueries", "Subquery (HAVING)"],
  ["order_by_subqueries", "Subquery (ORDER BY)"],
  ["insert_values_subqueries", "Subquery (VALUES)"],
  ["insert_update_subqueries", "Subquery (ON DUPLICATE KEY)"],
  ["update_value_subqueries", "Subquery (SET)"],
  ["optimized_away_subqueries", "Subquery (optimized away)"],
]);

/** `query_block` 을 하나 이상 담는 키. */
const isBlockHolder = (key: string) =>
  key === "query_block" ||
  key === "query_specifications" ||
  key === "materialized_from_subquery" ||
  key.endsWith("_subqueries");

/** 계획 조각이 든 키를 `known` 의 순서로, 나머지는 이름순으로. */
function planKeys(obj: Record<string, unknown>, known: readonly string[]): string[] {
  const rank = (k: string) => (known.includes(k) ? known.indexOf(k) : known.length);
  return Object.keys(obj)
    .filter((k) => holdsPlan(obj[k]))
    .sort((a, b) => rank(a) - rank(b) || (a < b ? -1 : 1));
}

const V1_KEYS = [...V1_LABELS.keys()];
const V2_KEYS = ["inputs", "inputs_from_select_list"];

/** 서브쿼리가 몇 번 도는지. 비용이 행 수만큼 곱해지는 경우라 눈에 띄어야 한다. */
const DEPENDENT = "행마다 다시 실행 (dependent)";

const INT = new Intl.NumberFormat("ko-KR", { maximumFractionDigits: 0 });
const COST = new Intl.NumberFormat("ko-KR", { maximumFractionDigits: 2 });

/**
 * 플랜 JSON 문자열을 그래프로. 파싱 자체가 실패하면 `null`.
 *
 * `null` 과 "노드가 없는 그래프" 는 다르다 — 호출부가 "형식을 못 읽었다" 와
 * "계획이 비어 있다" 를 구분해 말해야 한다.
 */
export function parsePlan(json: string): PlanGraph | null {
  let root: unknown;
  try {
    root = JSON.parse(json);
  } catch {
    return null;
  }
  if (!isRecord(root)) return null;

  const nodes: PlanNode[] = [];
  const edges: Array<{ from: string; to: string }> = [];

  const add = (
    kind: NodeKind,
    label: string,
    details: string[],
    depth: number,
    fields: Partial<PlanNode> = {},
  ): string => {
    const id = `n${nodes.length}`;
    nodes.push({ id, kind, label, details, depth, children: [], ...fields });
    return id;
  };
  const link = (from: string, to: string) => {
    edges.push({ from, to });
    // id 가 곧 순번이다. 큰 계획은 노드가 수만 개라 매번 찾으면 느리다.
    nodes[Number(from.slice(1))]?.children.push(to);
  };

  /** `table` 객체 하나를 노드로. */
  const walkTable = (table: Record<string, unknown>, depth: number): string => {
    // 상수로 접힌 파생 테이블은 이름 없이 온다.
    const entity = str(table.table_name);
    const name = entity ?? "Derived table";
    const access = str(table.access_type);
    const details: string[] = [];
    const rows = num(table.rows_examined_per_scan);
    if (rows !== null) details.push(`Rows: ${INT.format(rows)}`);
    const filtered = num(table.filtered);
    if (filtered !== null) details.push(`Filtered: ${filtered}%`);
    const key = str(table.key);
    details.push(key === null ? "Key: (없음)" : `Key: ${key}`);
    let cost: number | null = null;
    if (isRecord(table.cost_info)) {
      cost = num(table.cost_info.prefix_cost) ?? num(table.cost_info.read_cost);
      if (cost !== null) details.push(`Cost: ${COST.format(cost)}`);
    }
    // **조건은 표의 마지막 열이다.** 인덱스 조건이 있으면 그게 더 구체적이다.
    const condition =
      str(table.index_condition) ?? str(table.attached_condition) ?? str(table.message);
    const id = add(
      "table",
      access === null ? name : `${name} (${access})`,
      details,
      depth,
      {
        ...(entity === null ? {} : { entity }),
        ...(cost === null ? {} : { cost }),
        ...(rows === null ? {} : { rows }),
        ...(condition === null ? {} : { condition }),
        ...(key === null ? {} : { key }),
        ...(access === "ALL" && !("materialized_from_subquery" in table) ? { fullScan: true } : {}),
      },
    );

    // 파생 테이블·서브쿼리는 이 테이블 아래로 이어진다.
    linkChildren(table, id, depth + 1);
    return id;
  };

  /** `{ query_block: … }` 또는 그 자체가 블록인 객체. */
  const walkQueryBlockContainer = (
    obj: Record<string, unknown>,
    depth: number,
    label: string,
  ): string => {
    const block = isRecord(obj.query_block) ? obj.query_block : obj;
    return walkBlock(block, depth, label, obj.dependent === true ? [DEPENDENT] : []);
  };

  /** 연산 노드(`ordering_operation` 등)의 공통 처리. */
  const walkOperation = (
    op: Record<string, unknown>,
    depth: number,
    label: string,
  ): string => {
    const details: string[] = [];
    const windows = records(op.windows);
    const functions = windows.flatMap((w) => strs(w.functions));
    if (functions.length > 0) details.push(functions.join(", "));
    if ([op, ...windows].some((o) => o.using_filesort === true)) details.push("using filesort");
    const buffers = windows.flatMap((w) => records(w.frame_buffer));
    if ([op, ...windows, ...buffers].some((o) => o.using_temporary_table === true)) {
      details.push("using temporary");
    }
    // 표의 조건 열에는 이 연산이 왜 비싼지를 적는다 — `using filesort` 는 정렬 버퍼를
    // 넘겼다는 신호이고, 그게 이 행을 보는 이유다.
    const kind = label.endsWith(" result") && !label.startsWith("Buffer") ? "subquery" : "operation";
    const id = add(kind, label, details, depth, {
      ...(details.length === 0 ? {} : { condition: details.join(", ") }),
    });
    linkMessage(op, id, depth + 1);
    linkChildren(op, id, depth + 1);
    return id;
  };

  /**
   * `message` 는 "테이블을 쓰지 않는다" 처럼 옵티마이저가 남긴 설명이다. **버리지 않는다** —
   * 이게 유일한 내용인 플랜이 실제로 있다. 라벨이 이미 그 문장이므로 조건 열에는 넣지 않는다.
   */
  const linkMessage = (obj: Record<string, unknown>, parent: string, depth: number) => {
    const message = str(obj.message);
    if (message !== null) link(parent, add("message", message, [], depth));
  };

  /** 객체 안의 계획 조각을 전부 `parent` 에 잇는다. */
  const linkChildren = (obj: Record<string, unknown>, parent: string, depth: number) => {
    for (const key of planKeys(obj, V1_KEYS)) {
      const value = obj[key];
      const label = V1_LABELS.get(key) ?? key;
      if (key === "nested_loop") {
        // ⚠ **자식 수를 `rows` 에 넣지 않는다.** 표의 `Rows` 열은 "이 노드가 다룰 행 수"
        // 이고, 거기에 조인 단계 수(3)를 넣으면 **3행짜리 조인**으로 읽힌다 —
        // 화면에서 `Nested loop (3) … Rows 3` 이 나오는 것을 보고 잡았다. 단계 수는
        // 라벨에만 남긴다.
        const steps = records(value);
        const loopId = add("loop", `${label} (${steps.length})`, [], depth);
        link(parent, loopId);
        // 단계가 늘 테이블은 아니다 — 세미조인은 `duplicates_removal` 이 단계로 온다.
        for (const step of steps) linkChildren(step, loopId, depth + 1);
      } else if (isBlockHolder(key)) {
        for (const one of records(value)) {
          link(parent, walkQueryBlockContainer(one, depth, label));
        }
      } else {
        // 집합 연산의 결과(`<union1,2>`)도 `table_name` 이 있지만 테이블 접근이 아니다.
        const isTable = (one: Record<string, unknown>) =>
          key === "table" || ("table_name" in one && !V1_LABELS.has(key));
        for (const one of records(value)) {
          link(parent, isTable(one) ? walkTable(one, depth) : walkOperation(one, depth, label));
        }
      }
    }
  };

  const walkBlock = (
    block: Record<string, unknown>,
    depth: number,
    label: string,
    notes: string[],
  ): string => {
    const details: string[] = [];
    const selectId = num(block.select_id);
    if (selectId !== null) details.push(`select_id: ${selectId}`);
    let cost: number | null = null;
    if (isRecord(block.cost_info)) {
      cost = num(block.cost_info.query_cost);
      if (cost !== null) details.push(`Cost: ${COST.format(cost)}`);
    }
    const id = add("select", label, [...details, ...notes], depth, {
      ...(cost === null ? {} : { cost }),
      ...(notes.length === 0 ? {} : { condition: notes.join(", ") }),
    });
    linkMessage(block, id, depth + 1);
    linkChildren(block, id, depth + 1);
    return id;
  };

  /**
   * v2 (`explain_json_format_version=2`, MySQL 8.3+) 트리.
   *
   * v1 과 **키 이름이 완전히 다르다** — `operation`·`inputs`·`estimated_*`. v1 만
   * 읽으면 v2 계획이 노드 하나짜리 그래프로 그려져 **그럴싸하게 비어 있다.**
   *
   * # 실제 출력으로 고쳤다 (8.4.11 실측)
   *
   * 처음 판은 루트를 `{ query_plan: … }` 로, 시간을 `actual_total_time_ms` 로 가정했다.
   * 둘 다 **실제 출력과 다르다.** 진짜 루트는 계획 노드 자신이고
   * (`{ query, inputs, operation, … }`), 시간은 `actual_last_row_ms` 다:
   *
   * ```json
   * { "query": "select …", "inputs": [ { "operation": "Nested loop inner join",
   *   "actual_rows": 10.0, "actual_loops": 1, "actual_last_row_ms": 0.046,
   *   "estimated_total_cost": 4919.6, "inputs": [ … ] } ] }
   * ```
   *
   * # 루프를 곱한다
   *
   * `actual_rows`·`actual_last_row_ms` 는 **루프 1회 평균**이다(`actual_loops` 가 횟수).
   * 표에는 그 노드가 실제로 다룬 총량이 나와야 하므로 곱한다 — 안 그러면 4번 돌며
   * 매번 2.5행을 읽은 노드가 "2.5행" 으로 보인다.
   */
  const walkV2 = (node: Record<string, unknown>, depth: number): string => {
    const operation = str(node.operation);
    const table = str(node.table_name);
    const alias = str(node.alias);
    const access = str(node.access_type);
    const label =
      operation ??
      (table === null ? "Operation" : access === null ? table : `${table} (${access})`);

    const details: string[] = [];
    const estRows = num(node.estimated_rows);
    const loops = num(node.actual_loops) ?? 1;
    const actualRows = num(node.actual_rows);
    // 루프 평균 × 루프 수 = 그 노드가 실제로 다룬 행.
    const rows = actualRows === null ? estRows : actualRows * loops;
    if (rows !== null) details.push(`Rows: ${INT.format(rows)}`);
    const cost = num(node.estimated_total_cost);
    if (cost !== null) details.push(`Cost: ${COST.format(cost)}`);
    if (table !== null && operation !== null) details.push(`Table: ${table}`);
    const key = str(node.index_name) ?? str(node.covering_index) ?? str(node.key);
    if (key !== null) details.push(`Key: ${key}`);
    // **`EXPLAIN ANALYZE` 만 시간을 준다.** 없으면 비워 둔다 — 비용으로 시간을
    // 추정해 채우면 운영자가 측정값으로 읽는다.
    const lastRowMs = num(node.actual_last_row_ms);
    const timeMs = lastRowMs === null ? null : lastRowMs * loops;
    if (timeMs !== null) {
      details.push(loops > 1 ? `Time: ${COST.format(timeMs)}ms (${loops}회)` : `Time: ${COST.format(timeMs)}ms`);
    }
    const notes: string[] = [];
    const location = str(node.subquery_location);
    if (location !== null) notes.push(`서브쿼리 (${location})`);
    if (node.dependent === true) notes.push(DEPENDENT);
    details.push(...notes);
    const conditions = [
      ...notes,
      ...strs(node.lookup_condition),
      ...strs(node.condition),
      ...strs(node.pushed_index_condition),
      ...strs(node.hash_condition),
      ...strs(node.extra_condition),
    ];

    // 테이블 접근인지 연산인지로 색을 나눈다. v2 는 테이블 접근에도 `operation` 이
    // 있으므로(`Covering index scan on c using PRIMARY`) **테이블 이름 유무**로 본다.
    const kind: NodeKind = table === null ? "operation" : "table";
    const id = add(kind, label, details, depth, {
      // 별칭이 있으면 그걸 보여준다 — 조인에서 같은 테이블이 두 번 나오면 별칭만이 구분이다.
      ...(table === null ? {} : { entity: alias === null ? table : `${table} (${alias})` }),
      ...(cost === null ? {} : { cost }),
      ...(rows === null ? {} : { rows }),
      ...(timeMs === null ? {} : { timeMs }),
      ...(key === null ? {} : { key }),
      ...(access === "table" && table !== null && !table.startsWith("<") ? { fullScan: true } : {}),
      ...(conditions.length === 0 ? {} : { condition: conditions.join(" · ") }),
    });

    for (const childKey of planKeys(node, V2_KEYS)) {
      for (const child of records(node[childKey])) link(id, walkV2(child, depth + 1));
    }
    return id;
  };

  // **v2 판정: 루트가 계획 노드다.** `query_plan` 래퍼는 없다(8.4 실측).
  // `inputs` 나 `operation` 이 있으면 v2 로 읽는다 — v1 에는 그 키가 없다.
  if (Array.isArray(root.inputs) || typeof root.operation === "string") {
    walkV2(root, 0);
    return { nodes, edges };
  }

  if (isRecord(root.query_plan)) {
    walkV2(root.query_plan, 0);
    return { nodes, edges };
  }

  const start = isRecord(root.query_block) ? root.query_block : root;
  walkBlock(start, 0, "Select", []);

  return { nodes, edges };
}

/** 종류별 색(표의 점, 그래프 카드의 아이콘). 다크 모드에서 뒤집히는 계단만 쓴다. */
export const NODE_STYLE: Record<NodeKind, { dot: string; tile: string }> = {
  select: { dot: "bg-violet-500", tile: "bg-violet-50 text-violet-700" },
  operation: { dot: "bg-gray-500", tile: "bg-gray-100 text-gray-700" },
  loop: { dot: "bg-emerald-500", tile: "bg-emerald-50 text-emerald-700" },
  table: { dot: "bg-blue-500", tile: "bg-blue-50 text-blue-700" },
  subquery: { dot: "bg-orange-500", tile: "bg-orange-50 text-orange-700" },
  message: { dot: "bg-gray-400", tile: "bg-gray-100 text-gray-500" },
};

export interface PlacedNode extends PlanNode {
  x: number;
  y: number;
  width: number;
  height: number;
}

export interface PlanLayout {
  nodes: PlacedNode[];
  edges: Array<{ from: string; to: string }>;
  width: number;
  height: number;
}

const NODE_W = 228;
const NODE_H = 92;
const GAP_X = 44;
const GAP_Y = 20;
const PAD = 24;

/**
 * 깊이 = x, 잎 순서 = y. 부모는 자식들의 가운데로 올린다.
 *
 * 참조 구현은 노드 **라벨 문자열로** 좌표를 정했다(`case 'Nested_Loop#2'`). 그래서
 * 세 번째 루프나 세 번째 테이블은 좌표가 없어 같은 자리에 겹쳐 그려졌다.
 */
export function layoutPlan(graph: PlanGraph): PlanLayout {
  const byId = new Map(graph.nodes.map((n) => [n.id, n]));
  const placed = new Map<string, PlacedNode>();
  let cursorY = PAD;

  const place = (id: string): PlacedNode => {
    const existing = placed.get(id);
    if (existing !== undefined) return existing;
    const node = byId.get(id);
    if (node === undefined) throw new Error(`알 수 없는 노드: ${id}`);

    const childBoxes = node.children.map(place);
    const y =
      childBoxes.length === 0
        ? (() => {
            const at = cursorY;
            cursorY += NODE_H + GAP_Y;
            return at;
          })()
        : (childBoxes[0]!.y + childBoxes[childBoxes.length - 1]!.y) / 2;

    const box: PlacedNode = {
      ...node,
      x: PAD + node.depth * (NODE_W + GAP_X),
      y,
      width: NODE_W,
      height: NODE_H,
    };
    placed.set(id, box);
    return box;
  };

  for (const node of graph.nodes) place(node.id);

  const nodes = [...placed.values()];
  const width = Math.max(...nodes.map((n) => n.x + n.width), NODE_W) + PAD;
  const height = Math.max(...nodes.map((n) => n.y + n.height), NODE_H) + PAD;
  return { nodes, edges: graph.edges, width, height };
}
