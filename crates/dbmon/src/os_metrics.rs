//! Enhanced Monitoring 이벤트(JSON) → 시계열과 최신 스냅샷.
//!
//! **I/O 를 모른다.** CloudWatch Logs 를 읽는 것은 [`crate::aws::os_metrics`] 다.
//!
//! 필드와 단위는 AWS 문서의 *OS metrics in Enhanced Monitoring* 을 따른다. 메모리·파일시스템은
//! KB, 네트워크와 Aurora 볼륨 처리량은 바이트다 — 화면이 단위를 추측하지 않게 여기서 바이트로
//! 맞춘다.
//!
//! 필드 하나가 없거나 형식이 달라도 이벤트를 버리지 않는다. 그 칸만 `null` 이 된다(엔진마다
//! 필드가 다르고, `vmlimit` 처럼 숫자와 문자열이 섞여 오는 필드가 실제로 있다).

use dbmon_core::time::EpochMs;
use serde::Serialize;
use serde_json::Value;

const KB: f64 = 1024.0;

/// `(이름, 라벨, 단위, 위치, 배율)`.
type Spec = (&'static str, &'static str, &'static str, &'static str, f64);

/// 부하 평균은 단위가 `number` 다 — `count` 는 화면이 정수로 반올림해 `1.6` 이 `2` 가 된다.
const HOST: &[(&str, &[Spec])] = &[
    (
        "CPU·부하",
        &[
            (
                "cpu.total",
                "CPU 전체",
                "percent",
                "/cpuUtilization/total",
                1.0,
            ),
            (
                "cpu.user",
                "CPU user",
                "percent",
                "/cpuUtilization/user",
                1.0,
            ),
            (
                "cpu.system",
                "CPU system",
                "percent",
                "/cpuUtilization/system",
                1.0,
            ),
            (
                "cpu.wait",
                "CPU I/O 대기",
                "percent",
                "/cpuUtilization/wait",
                1.0,
            ),
            (
                "cpu.steal",
                "CPU steal",
                "percent",
                "/cpuUtilization/steal",
                1.0,
            ),
            (
                "load.one",
                "부하 평균 (1분)",
                "number",
                "/loadAverageMinute/one",
                1.0,
            ),
            (
                "tasks.running",
                "실행 중 태스크",
                "count",
                "/tasks/running",
                1.0,
            ),
            (
                "tasks.blocked",
                "막힌 태스크",
                "count",
                "/tasks/blocked",
                1.0,
            ),
        ],
    ),
    (
        "메모리·스왑",
        &[
            ("memory.free", "빈 메모리", "bytes", "/memory/free", KB),
            ("memory.cached", "파일 캐시", "bytes", "/memory/cached", KB),
            (
                "memory.active",
                "활성 메모리",
                "bytes",
                "/memory/active",
                KB,
            ),
            ("memory.dirty", "더티 페이지", "bytes", "/memory/dirty", KB),
            ("swap.free", "남은 스왑", "bytes", "/swap/free", KB),
            ("swap.in", "스왑 인", "bytes_per_second", "/swap/in", KB),
            ("swap.out", "스왑 아웃", "bytes_per_second", "/swap/out", KB),
        ],
    ),
];

const NETWORK: &[Spec] = &[
    ("rx", "수신", "bytes_per_second", "/rx", 1.0),
    ("tx", "송신", "bytes_per_second", "/tx", 1.0),
];

/// RDS 와 Aurora 볼륨은 필드가 다르다. **이벤트에 있는 것만** 계열이 된다.
const DISK: &[Spec] = &[
    (
        "read_iops",
        "읽기 IOPS",
        "count_per_second",
        "/readIOsPS",
        1.0,
    ),
    (
        "write_iops",
        "쓰기 IOPS",
        "count_per_second",
        "/writeIOsPS",
        1.0,
    ),
    (
        "read_bytes",
        "읽기 처리량",
        "bytes_per_second",
        "/readKbPS",
        KB,
    ),
    (
        "write_bytes",
        "쓰기 처리량",
        "bytes_per_second",
        "/writeKbPS",
        KB,
    ),
    (
        "read_throughput",
        "읽기 처리량",
        "bytes_per_second",
        "/readThroughput",
        1.0,
    ),
    (
        "write_throughput",
        "쓰기 처리량",
        "bytes_per_second",
        "/writeThroughput",
        1.0,
    ),
    ("await", "I/O 대기 시간", "milliseconds", "/await", 1.0),
    (
        "read_latency",
        "읽기 지연",
        "milliseconds",
        "/readLatency",
        1.0,
    ),
    (
        "write_latency",
        "쓰기 지연",
        "milliseconds",
        "/writeLatency",
        1.0,
    ),
    ("queue_len", "평균 큐 길이", "number", "/avgQueueLen", 1.0),
    ("queue_depth", "큐 깊이", "number", "/diskQueueDepth", 1.0),
    ("util", "디스크 사용률", "percent", "/util", 1.0),
];

/// 계열 하나. `values` 는 [`OsView::timestamps_ms`] 와 길이가 같다.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OsSeries {
    pub group: String,
    pub name: String,
    pub label: &'static str,
    pub unit: &'static str,
    pub values: Vec<Option<f64>>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OsProcess {
    pub name: String,
    /// `None` 이면 AWS 가 묶어 준 합계 행이다(`OS processes`, `RDS processes`).
    pub id: Option<i64>,
    /// 스레드가 속한 프로세스. 같은 값끼리는 메모리가 같은 것이라 더하면 안 된다.
    pub tgid: Option<i64>,
    pub cpu_pct: Option<f64>,
    pub memory_pct: Option<f64>,
    pub rss_bytes: Option<f64>,
    pub vss_bytes: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OsFileSystem {
    pub name: String,
    pub mount_point: String,
    pub total_bytes: Option<f64>,
    pub used_bytes: Option<f64>,
    pub used_pct: Option<f64>,
    pub used_inode_pct: Option<f64>,
}

/// 가장 최근 이벤트 하나.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OsSnapshot {
    pub at_ms: EpochMs,
    pub uptime: Option<String>,
    pub vcpus: Option<i64>,
    pub memory_total_bytes: Option<f64>,
    /// CPU 많이 쓰는 순.
    pub processes: Vec<OsProcess>,
    pub file_systems: Vec<OsFileSystem>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct OsView {
    pub timestamps_ms: Vec<EpochMs>,
    pub series: Vec<OsSeries>,
    pub latest: Option<OsSnapshot>,
    /// 다른 인스턴스 이름으로 찍혀 버린 이벤트 수.
    pub foreign_events: usize,
    /// JSON 이 아니라 버린 이벤트 수.
    pub unparsed_events: usize,
}

/// 이벤트를 화면이 그릴 모양으로 접는다.
///
/// `instanceID` 가 `identifier` 와 다른 이벤트는 **버리고 센다.** 스트림은 리소스 ID 로
/// 찾으므로, 블루/그린 전환 뒤 등록부가 아직 옛 ID 를 들고 있으면 물러난 호스트의 값이 지금
/// 인스턴스의 것으로 보인다.
pub fn build_view(mut events: Vec<(EpochMs, String)>, identifier: &str) -> OsView {
    events.sort_by_key(|(at, _)| *at);
    let mut view = OsView::default();
    let mut last: Option<(EpochMs, Value)> = None;
    for (at, message) in events {
        let Ok(event) = serde_json::from_str::<Value>(&message) else {
            view.unparsed_events += 1;
            continue;
        };
        let is_ours = event["instanceID"]
            .as_str()
            .is_some_and(|id| id.eq_ignore_ascii_case(identifier));
        if !is_ours {
            view.foreign_events += 1;
            continue;
        }
        add_event(&mut view, at, &event);
        last = Some((at, event));
    }
    let len = view.timestamps_ms.len();
    for s in &mut view.series {
        s.values.resize(len, None);
    }
    view.latest = last.map(|(at, event)| snapshot(at, &event));
    view
}

fn add_event(view: &mut OsView, at: EpochMs, event: &Value) {
    let index = view.timestamps_ms.len();
    view.timestamps_ms.push(at);
    for (group, specs) in HOST {
        add_series(&mut view.series, index, group, "", specs, event);
    }
    for net in array(event, "network") {
        let interface = text(net, "interface");
        let group = format!("네트워크 {interface}");
        add_series(
            &mut view.series,
            index,
            &group,
            &format!("net.{interface}."),
            NETWORK,
            net,
        );
    }
    for disk in array(event, "diskIO") {
        // Aurora 클러스터 볼륨 항목에는 `device` 가 없다(AWS 문서).
        let (group, prefix) = match disk["device"].as_str() {
            Some(device) => (format!("디스크 {device}"), format!("disk.{device}.")),
            None => ("Aurora 클러스터 볼륨".to_string(), "volume.".to_string()),
        };
        add_series(&mut view.series, index, &group, &prefix, DISK, disk);
    }
}

/// 이벤트에 있는 값만 계열에 넣는다. 처음 나온 계열은 앞 구간을 `None` 으로 채운다.
fn add_series(
    series: &mut Vec<OsSeries>,
    index: usize,
    group: &str,
    prefix: &str,
    specs: &[Spec],
    source: &Value,
) {
    for (name, label, unit, pointer, scale) in specs {
        let Some(value) = source.pointer(pointer).and_then(Value::as_f64) else {
            continue;
        };
        let name = format!("{prefix}{name}");
        let at = series
            .iter()
            .position(|s| s.name == name)
            .unwrap_or_else(|| {
                series.push(OsSeries {
                    group: group.to_string(),
                    name,
                    label,
                    unit,
                    values: Vec::new(),
                });
                series.len() - 1
            });
        let values = &mut series[at].values;
        values.resize(index, None);
        values.push(Some(value * scale));
    }
}

fn snapshot(at_ms: EpochMs, event: &Value) -> OsSnapshot {
    let kb = |v: &Value, key: &str| v[key].as_f64().map(|n| n * KB);
    let mut processes: Vec<OsProcess> = array(event, "processList")
        .iter()
        .map(|p| OsProcess {
            name: text(p, "name"),
            id: p["id"].as_i64().filter(|id| *id != 0),
            tgid: p["tgid"].as_i64().filter(|id| *id != 0),
            cpu_pct: p["cpuUsedPc"].as_f64(),
            memory_pct: p["memoryUsedPc"].as_f64(),
            rss_bytes: kb(p, "rss"),
            vss_bytes: kb(p, "vss"),
        })
        .collect();
    processes.sort_by(|a, b| {
        b.cpu_pct
            .unwrap_or(-1.0)
            .total_cmp(&a.cpu_pct.unwrap_or(-1.0))
    });
    OsSnapshot {
        at_ms,
        uptime: event["uptime"].as_str().map(str::to_string),
        vcpus: event["numVCPUs"].as_i64(),
        memory_total_bytes: kb(&event["memory"], "total"),
        processes,
        file_systems: array(event, "fileSys")
            .iter()
            .map(|f| OsFileSystem {
                name: text(f, "name"),
                mount_point: text(f, "mountPoint"),
                total_bytes: kb(f, "total"),
                used_bytes: kb(f, "used"),
                used_pct: f["usedPercent"].as_f64(),
                used_inode_pct: f["usedFilePercent"].as_f64(),
            })
            .collect(),
    }
}

fn array<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v[key].as_array().map(Vec::as_slice).unwrap_or_default()
}

fn text(v: &Value, key: &str) -> String {
    v[key].as_str().unwrap_or_default().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn values<'a>(view: &'a OsView, name: &str) -> &'a [Option<f64>] {
        &view
            .series
            .iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("{name} 계열이 없다"))
            .values
    }

    /// RDS MySQL 이벤트의 모양. `vmlimit` 은 실제로 숫자와 문자열이 섞여 온다.
    fn rds_event(cpu: f64) -> String {
        json!({
            "engine": "MYSQL", "instanceID": "orders-01", "instanceResourceID": "db-A",
            "uptime": "3 days, 01:02:03", "numVCPUs": 2,
            "cpuUtilization": {"total": cpu, "user": 1.0, "system": 1.0, "wait": 0.2, "steal": 0.0},
            "loadAverageMinute": {"one": 1.6}, "tasks": {"running": 1, "blocked": 0},
            "memory": {"free": 100, "total": 2000}, "swap": {"in": 0.0, "out": 2.0},
            "network": [{"interface": "eth0", "rx": 10.0, "tx": 20.0}],
            "diskIO": [{"device": "rdsdev", "readIOsPS": 5.0, "writeKbPS": 3.0, "await": 0.9}],
            "fileSys": [{"name": "rdsfilesys", "mountPoint": "/rdsdbdata", "total": 10, "used": 5,
                         "usedPercent": 50.0, "usedFilePercent": 0.1}],
            "processList": [
                {"name": "OS processes", "id": 0, "tgid": 0, "cpuUsedPc": 0.1, "rss": 7, "vmlimit": 0},
                {"name": "mysqld: ib_log", "id": 996, "tgid": 993, "cpuUsedPc": 9.5,
                 "memoryUsedPc": 27.0, "rss": 100, "vss": 200, "vmlimit": "unlimited"}
            ]
        })
        .to_string()
    }

    #[test]
    fn builds_series_in_time_order_and_converts_to_bytes() {
        // 역방향으로 읽어 오므로 최신이 먼저 온다.
        let view = build_view(
            vec![(2_000, rds_event(80.0)), (1_000, rds_event(10.0))],
            "orders-01",
        );
        assert_eq!(view.timestamps_ms, [1_000, 2_000]);
        assert_eq!(values(&view, "cpu.total"), [Some(10.0), Some(80.0)]);
        assert_eq!(values(&view, "memory.free")[0], Some(100.0 * 1024.0));
        assert_eq!(values(&view, "swap.out")[0], Some(2.0 * 1024.0));
        assert_eq!(
            values(&view, "disk.rdsdev.write_bytes")[0],
            Some(3.0 * 1024.0)
        );
        // 네트워크는 이미 바이트다.
        assert_eq!(values(&view, "net.eth0.tx")[0], Some(20.0));

        let latest = view.latest.expect("스냅샷");
        assert_eq!(latest.at_ms, 2_000);
        assert_eq!(latest.processes[0].name, "mysqld: ib_log");
        assert_eq!(latest.processes[0].id, Some(996));
        assert_eq!(latest.processes[1].id, None, "합계 행은 PID 가 없다");
        assert_eq!(latest.file_systems[0].used_pct, Some(50.0));
    }

    /// Aurora 볼륨은 `device` 가 없고 필드도 다르다. 없는 필드로 빈 계열을 만들지 않는다.
    #[test]
    fn aurora_volume_gets_its_own_group() {
        let event = json!({
            "instanceID": "aur-1",
            "diskIO": [
                {"readLatency": 0.5, "writeThroughput": 17363.8, "diskQueueDepth": 0},
                {"device": "rdstemp", "await": 0.4}
            ]
        });
        let view = build_view(vec![(1, event.to_string())], "aur-1");
        assert_eq!(values(&view, "volume.read_latency"), [Some(0.5)]);
        assert_eq!(values(&view, "volume.write_throughput"), [Some(17363.8)]);
        assert_eq!(values(&view, "disk.rdstemp.await"), [Some(0.4)]);
        assert_eq!(view.series.len(), 4);
    }

    /// 빠진 값은 `0` 이 아니라 `null` 이고, 계열 길이는 시각과 늘 같다.
    #[test]
    fn missing_values_stay_null_and_lengths_match() {
        let event = |cpu: Option<f64>, load: Option<f64>| {
            json!({"instanceID": "a", "cpuUtilization": {"total": cpu},
                   "loadAverageMinute": {"one": load}})
            .to_string()
        };
        let view = build_view(
            vec![
                (1, event(Some(1.0), None)),
                (2, event(None, Some(2.0))),
                (3, event(Some(3.0), None)),
            ],
            "a",
        );
        assert_eq!(values(&view, "cpu.total"), [Some(1.0), None, Some(3.0)]);
        assert_eq!(values(&view, "load.one"), [None, Some(2.0), None]);
    }

    #[test]
    fn foreign_and_broken_events_are_counted_not_mixed_in() {
        let view = build_view(
            vec![
                (1, rds_event(10.0).replace("orders-01", "orders-01-old1")),
                (2, "not json".into()),
                (3, rds_event(20.0)),
            ],
            "orders-01",
        );
        assert_eq!((view.foreign_events, view.unparsed_events), (1, 1));
        assert_eq!(values(&view, "cpu.total"), [Some(20.0)]);
    }
}
