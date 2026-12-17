//! CypherBench execution benchmark: Wikidata-derived property graphs with
//! gold Cypher queries and pre-verified results (megagonlabs/cypherbench,
//! Apache-2.0). Runs as a performance/accuracy benchmark, deliberately
//! outside the conformance corpus: queries are template-generated
//! analytics, not clause-semantics coverage.

use std::{collections::HashMap, fs, path::Path, time::Instant};

use anyhow::{Context, Result};
use serde::Deserialize;
use turso_core::{Numeric, Value};
use turso_graph_frontend::Parameters;
use turso_graph_ir::ValueType;

use crate::runner::{empty_fixture, GraphFixture};

/// Renders a query result scalar for comparison against a gold answer.
/// Floats bypass `Value`'s `Display` (SQLite's `%.15g`-style
/// `format_float`, which throws away precision the gold JSON keeps, e.g.
/// rendering a computed `1.2999999999999998` as `"1.3"`) and instead go
/// through Rust's round-trip-shortest `{:?}` on the raw `f64` — the same
/// canonicalization `canonicalize_json_number` applies to the gold side, so
/// `1.0`, `1e0`, and any equal double converge on one textual form
/// regardless of which side produced it.
fn stringify_observed(value: Value, col_type: Option<&ValueType>) -> String {
    match (value, col_type) {
        (Value::Numeric(Numeric::Integer(0)), Some(ValueType::Boolean)) => "false".to_owned(),
        (Value::Numeric(Numeric::Integer(_)), Some(ValueType::Boolean)) => "true".to_owned(),
        (Value::Numeric(Numeric::Float(f)), _) => format!("{:?}", f64::from(f)),
        (other, _) => other.to_string(),
    }
}

/// Mirrors `stringify_observed`'s float canonicalization for a gold
/// `answer_json` number: JSON floats (parsed as `serde_json::Number`'s f64
/// variant) render via the same `{:?}` round-trip form; JSON integers keep
/// their exact integer text (no forced decimal point).
fn canonicalize_json_number(number: &serde_json::Number) -> String {
    if number.is_f64() {
        if let Some(value) = number.as_f64() {
            return format!("{value:?}");
        }
    }
    number.to_string()
}

#[derive(Debug, Deserialize)]
pub struct SimpleKg {
    pub entities: Vec<KgEntity>,
    pub relations: Vec<KgRelation>,
}

#[derive(Debug, Deserialize)]
pub struct KgEntity {
    pub eid: String,
    pub label: String,
    pub name: Option<String>,
    #[serde(default)]
    pub properties: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Deserialize)]
pub struct KgRelation {
    pub label: String,
    pub subj_id: String,
    pub obj_id: String,
    #[serde(default)]
    pub properties: serde_json::Map<String, serde_json::Value>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct BenchTask {
    pub qid: String,
    pub graph: String,
    pub gold_cypher: String,
    pub answer_json: String,
}

/// Per-query outcome for triage: verdict, timing, and a bounded sample of
/// the observed/expected divergence.
#[derive(Debug, serde::Serialize)]
pub struct QueryDetail {
    pub qid: String,
    pub domain: String,
    pub verdict: &'static str,
    pub duration_ms: u64,
    pub observed_rows: usize,
    pub expected_rows: usize,
    pub observed_sample: String,
    pub expected_sample: String,
    pub error: String,
}

#[derive(Debug, serde::Serialize)]
pub struct DomainReport {
    pub domain: String,
    pub entities: usize,
    pub relations: usize,
    pub load_ms: u64,
    pub queries: usize,
    pub matched: usize,
    pub mismatched: usize,
    pub errored: usize,
    pub query_ms_total: u64,
    /// Process peak RSS in megabytes when the domain finished; monotone
    /// across domains within a run, so per-domain growth is the delta.
    pub peak_rss_mb: u64,
    /// Resident page-cache megabytes when the domain finished
    /// (PRAGMA memory_stats).
    pub page_cache_mb: u64,
    /// WAL megabytes when the domain finished (PRAGMA memory_stats).
    pub wal_mb: u64,
}

/// Reads PRAGMA memory_stats off a connection as (page_cache_mb, wal_mb);
/// zero on any failure so diagnostics never fail a run.
pub(crate) fn memory_stats_mb(connection: &std::sync::Arc<turso_core::Connection>) -> (u64, u64) {
    let Ok(mut statement) = connection.prepare("PRAGMA memory_stats") else {
        return (0, 0);
    };
    let Ok(rows) = statement.run_collect_rows() else {
        return (0, 0);
    };
    let mut page_cache = 0_u64;
    let mut wal = 0_u64;
    for row in rows {
        let (Some(turso_core::Value::Text(name)), Some(value)) = (row.first(), row.get(1)) else {
            continue;
        };
        let value = match value {
            turso_core::Value::Numeric(turso_core::Numeric::Integer(value)) => {
                (*value).max(0) as u64
            }
            _ => 0,
        };
        match name.to_string().as_str() {
            "page_cache_bytes" => page_cache = value / (1024 * 1024),
            "wal_bytes" => wal = value / (1024 * 1024),
            _ => {}
        }
    }
    (page_cache, wal)
}

/// Peak resident set size of this process in megabytes. macOS reports
/// ru_maxrss in bytes, Linux in kilobytes.
#[expect(
    unsafe_code,
    reason = "libc::getrusage reads process RSS for benchmark telemetry"
)]
pub fn peak_rss_mb() -> u64 {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: getrusage writes a plain-old-data struct for our own process.
    let code = unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) };
    if code != 0 {
        return 0;
    }
    let max_rss = unsafe { usage.assume_init() }.ru_maxrss.max(0) as u64;
    if cfg!(target_os = "macos") {
        max_rss / (1024 * 1024)
    } else {
        max_rss / 1024
    }
}

/// Loads a SimpleKG graph into a fresh owned-graph fixture: entities into
/// `__turso_internal_g_n{id}` + `__turso_internal_g_l{id}` and relations into
/// `__turso_internal_g_e{id}` using native JSONB properties.
pub fn load_graph(kg: &SimpleKg) -> Result<GraphFixture> {
    // TURSO_GRAPH_BENCH_DB_DIR switches the fixture from MemoryIO to a
    // database file in that directory, bounding residency by the page
    // cache instead of the whole graph (memory-observability phase 2/3
    // measurement lever).
    let fixture = match std::env::var_os("TURSO_GRAPH_BENCH_DB_DIR") {
        Some(directory) => {
            let path = std::path::Path::new(&directory).join("cypherbench.db");
            crate::runner::empty_fixture_on_disk("cypherbench", &path).context("disk fixture")?
        }
        None => empty_fixture("cypherbench").context("fixture")?,
    };
    let connection = &fixture.connection;
    let nodes_tbl = &fixture.nodes_table;
    let labels_tbl = &fixture.labels_table;
    let edges_tbl = &fixture.edges_table;

    let mut begin = connection.prepare_engine_schema_statement("BEGIN IMMEDIATE")?;
    begin.run_ignore_rows()?;
    let mut ids: HashMap<&str, i64> = HashMap::new();
    let mut ins_node = connection.prepare_internal(format!(
        "INSERT INTO \"{nodes_tbl}\" (id, labels, props) VALUES (?1, jsonb(?2), jsonb(?3))"
    ))?;
    let mut ins_label = connection.prepare_internal(format!(
        "INSERT OR IGNORE INTO \"{labels_tbl}\" (label, nid) VALUES (?1, ?2)"
    ))?;
    let mut ins_edge = connection.prepare_internal(format!(
        "INSERT INTO \"{edges_tbl}\" (id, type, src, dst, props) VALUES (?1, ?2, ?3, ?4, jsonb(?5))"
    ))?;

    for (index, entity) in kg.entities.iter().enumerate() {
        let id = index as i64 + 1;
        ids.insert(entity.eid.as_str(), id);
        let mut props = serde_json::Map::new();
        if let Some(name) = &entity.name {
            props.insert("name".to_owned(), serde_json::Value::String(name.clone()));
        }
        for (key, value) in &entity.properties {
            if !value.is_null() {
                props.insert(key.clone(), value.clone());
            }
        }
        let labels_json =
            serde_json::to_string(&[&entity.label]).unwrap_or_else(|_| "[]".to_owned());
        let props_json = serde_json::Value::Object(props).to_string();

        ins_node.reset()?;
        ins_node.bind_at(
            std::num::NonZeroUsize::new(1).expect("1"),
            Value::from_i64(id),
        )?;
        ins_node.bind_at(
            std::num::NonZeroUsize::new(2).expect("2"),
            Value::build_text(labels_json),
        )?;
        ins_node.bind_at(
            std::num::NonZeroUsize::new(3).expect("3"),
            Value::build_text(props_json),
        )?;
        ins_node.run_ignore_rows()?;

        ins_label.reset()?;
        ins_label.bind_at(
            std::num::NonZeroUsize::new(1).expect("1"),
            Value::build_text(entity.label.clone()),
        )?;
        ins_label.bind_at(
            std::num::NonZeroUsize::new(2).expect("2"),
            Value::from_i64(id),
        )?;
        ins_label.run_ignore_rows()?;
    }

    for (index, relation) in kg.relations.iter().enumerate() {
        let id = index as i64 + 1;
        let (Some(subject), Some(object)) = (
            ids.get(relation.subj_id.as_str()),
            ids.get(relation.obj_id.as_str()),
        ) else {
            continue;
        };
        let mut props = serde_json::Map::new();
        for (key, value) in &relation.properties {
            if !value.is_null() {
                props.insert(key.clone(), value.clone());
            }
        }
        let props_json = serde_json::Value::Object(props).to_string();

        ins_edge.reset()?;
        ins_edge.bind_at(
            std::num::NonZeroUsize::new(1).expect("1"),
            Value::from_i64(id),
        )?;
        ins_edge.bind_at(
            std::num::NonZeroUsize::new(2).expect("2"),
            Value::build_text(relation.label.clone()),
        )?;
        ins_edge.bind_at(
            std::num::NonZeroUsize::new(3).expect("3"),
            Value::from_i64(*subject),
        )?;
        ins_edge.bind_at(
            std::num::NonZeroUsize::new(4).expect("4"),
            Value::from_i64(*object),
        )?;
        ins_edge.bind_at(
            std::num::NonZeroUsize::new(5).expect("5"),
            Value::build_text(props_json),
        )?;
        ins_edge.run_ignore_rows()?;
    }
    let mut commit = connection.prepare_engine_schema_statement("COMMIT")?;
    commit.run_ignore_rows()?;
    Ok(fixture)
}

/// Supervises a domain run on a worker thread with a per-query watchdog.
/// A query exceeding `query_timeout` records as "timeout" and the domain
/// is abandoned (the wedged worker detaches and dies with the process) —
/// upstream filtered its gold set to <=30s per query, so anything beyond
/// the timeout is a pathological plan, not a slow answer.
pub fn run_domain(
    domain: &str,
    graph_path: &Path,
    tasks: &[BenchTask],
    limit: Option<usize>,
    mut detail: Option<&mut dyn FnMut(&QueryDetail)>,
    query_timeout: std::time::Duration,
) -> Result<DomainReport> {
    enum Event {
        Started(String),
        Query(QueryDetail),
        Done(Box<DomainReport>),
        Failed(String),
    }
    let spawn_worker = |skip: std::collections::HashSet<String>| {
        let (sender, receiver) = std::sync::mpsc::channel::<Event>();
        let domain = domain.to_owned();
        let graph_path = graph_path.to_owned();
        let tasks = tasks.to_vec();
        std::thread::spawn(move || {
            let query_sender = sender.clone();
            let started_sender = sender.clone();
            let mut sink = move |entry: QueryDetail| {
                let _ = query_sender.send(Event::Query(entry));
            };
            let mut notify_started = move |qid: &str| {
                let _ = started_sender.send(Event::Started(qid.to_owned()));
            };
            let result = run_domain_worker(
                &domain,
                &graph_path,
                &tasks,
                limit,
                &skip,
                &mut sink,
                &mut notify_started,
            );
            match result {
                Ok(report) => {
                    let _ = sender.send(Event::Done(Box::new(report)));
                }
                Err(error) => {
                    let _ = sender.send(Event::Failed(error.to_string()));
                }
            }
        });
        receiver
    };
    let mut skip: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut receiver = spawn_worker(skip.clone());
    let total = tasks
        .iter()
        .filter(|task| task.graph == domain)
        .take(limit.unwrap_or(usize::MAX))
        .count();
    let timeout_cap = (total / 10).max(1);
    let mut completed_qids: Vec<String> = Vec::new();
    let mut in_flight: Option<String> = None;
    let mut timeouts = 0_usize;
    let mut matched = 0;
    let mut mismatched = 0;
    let mut errored = 0;
    let mut query_ms_total = 0_u64;
    let mut seen = 0_usize;
    let timeout_entry = |qid: String| QueryDetail {
        qid,
        domain: domain.to_owned(),
        verdict: "timeout",
        duration_ms: query_timeout.as_millis() as u64,
        observed_rows: 0,
        expected_rows: 0,
        observed_sample: String::new(),
        expected_sample: String::new(),
        error: "per-query watchdog expired".to_owned(),
    };
    loop {
        // The load phase (before any query starts) gets a generous fixed
        // window; queries get the per-query watchdog.
        let window = if in_flight.is_none() && seen == 0 {
            query_timeout.max(std::time::Duration::from_secs(300))
        } else {
            query_timeout
        };
        match receiver.recv_timeout(window) {
            Ok(Event::Started(qid)) => in_flight = Some(qid),
            Ok(Event::Query(entry)) => {
                in_flight = None;
                seen += 1;
                match entry.verdict {
                    "matched" => matched += 1,
                    "mismatched" => mismatched += 1,
                    _ => errored += 1,
                }
                query_ms_total += entry.duration_ms;
                completed_qids.push(entry.qid.clone());
                if let Some(sink) = detail.as_deref_mut() {
                    sink(&entry);
                }
            }
            Ok(Event::Done(report)) => {
                // The worker's counters cover only its own segment (a
                // respawned worker skips completed queries); the
                // supervisor's counters span every segment plus timeouts.
                let mut report = *report;
                report.matched = matched;
                report.mismatched = mismatched;
                report.errored = errored + timeouts;
                report.queries = seen + timeouts;
                report.query_ms_total =
                    query_ms_total + timeouts as u64 * query_timeout.as_millis() as u64;
                return Ok(report);
            }
            Ok(Event::Failed(error)) => {
                anyhow::bail!("{domain}: {error}");
            }
            Err(_) => {
                let qid = in_flight
                    .take()
                    .unwrap_or_else(|| format!("{domain}:load-or-stall"));
                timeouts += 1;
                if let Some(sink) = detail.as_deref_mut() {
                    sink(&timeout_entry(qid.clone()));
                }
                // More than 10% of a domain timing out is itself the
                // signal: stop respawning and report the partial result.
                if timeouts > timeout_cap {
                    eprintln!(
                        "{domain}: {timeouts} timeouts exceed 10% of {total} \
                         queries; terminating domain"
                    );
                    return Ok(DomainReport {
                        domain: domain.to_owned(),
                        entities: 0,
                        relations: 0,
                        load_ms: 0,
                        queries: seen + timeouts,
                        matched,
                        mismatched,
                        errored: errored + timeouts,
                        query_ms_total: query_ms_total
                            + timeouts as u64 * query_timeout.as_millis() as u64,
                        peak_rss_mb: peak_rss_mb(),
                        page_cache_mb: 0,
                        wal_mb: 0,
                    });
                }
                eprintln!(
                    "{domain}: [{qid}] exceeded {}s ({timeouts}/{timeout_cap} \
                     timeout budget); skipping and reloading",
                    query_timeout.as_secs()
                );
                // The wedged worker detaches (dies with the process); a
                // fresh worker reloads the graph and resumes past the
                // wedged query and everything already completed.
                skip.insert(qid);
                for completed in &completed_qids {
                    skip.insert(completed.clone());
                }
                receiver = spawn_worker(skip.clone());
            }
        }
    }
}

/// Runs one domain: load, then execute its gold queries, comparing row
/// sets (order-insensitive, stringified) against the pre-verified answer.
fn run_domain_worker(
    domain: &str,
    graph_path: &Path,
    tasks: &[BenchTask],
    limit: Option<usize>,
    skip: &std::collections::HashSet<String>,
    sink: &mut dyn FnMut(QueryDetail),
    notify_started: &mut dyn FnMut(&str),
) -> Result<DomainReport> {
    let kg: SimpleKg = serde_json::from_str(
        &fs::read_to_string(graph_path)
            .with_context(|| format!("reading {}", graph_path.display()))?,
    )
    .context("parsing SimpleKG")?;
    let started = Instant::now();
    let fixture = load_graph(&kg)?;
    let load_ms = started.elapsed().as_millis() as u64;
    eprintln!("{domain}: loaded in {load_ms}ms");

    let selected: Vec<&BenchTask> = tasks
        .iter()
        .filter(|task| task.graph == domain)
        .take(limit.unwrap_or(usize::MAX))
        .collect();
    let mut matched = 0;
    let mut mismatched = 0;
    let mut errored = 0;
    let mut query_ms_total = 0;
    let mut record = |entry: QueryDetail| sink(entry);
    let parameters = Parameters::new();
    for task in &selected {
        if skip.contains(&task.qid) {
            continue;
        }
        notify_started(&task.qid);
        let query_started = Instant::now();
        eprintln!("  [{}] start", task.qid);
        match fixture.session.execute(&task.gold_cypher, &parameters) {
            Ok(result) => {
                query_ms_total += query_started.elapsed().as_millis() as u64;
                let mut observed: Vec<Vec<String>> = result
                    .rows
                    .into_iter()
                    .map(|row| {
                        row.into_iter()
                            .enumerate()
                            .map(|(idx, val)| stringify_observed(val, result.result_types.get(idx)))
                            .collect()
                    })
                    .collect();
                let expected: Vec<Vec<serde_json::Value>> =
                    serde_json::from_str(&task.answer_json).unwrap_or_default();
                let mut expected: Vec<Vec<String>> = expected
                    .into_iter()
                    .map(|row| {
                        row.into_iter()
                            .map(|value| match value {
                                serde_json::Value::String(s) => s,
                                serde_json::Value::Null => String::new(),
                                serde_json::Value::Number(n) => canonicalize_json_number(&n),
                                other => other.to_string(),
                            })
                            .collect()
                    })
                    .collect();
                eprintln!(
                    "  [{}] ok {}ms rows={}",
                    task.qid,
                    query_started.elapsed().as_millis(),
                    observed.len()
                );
                observed.sort();
                expected.sort();
                let verdict = if observed == expected {
                    matched += 1;
                    "matched"
                } else {
                    mismatched += 1;
                    "mismatched"
                };
                let sample = |rows: &[Vec<String>]| {
                    let text = format!("{rows:?}");
                    text.chars().take(220).collect::<String>()
                };
                record(QueryDetail {
                    qid: task.qid.clone(),
                    domain: domain.to_owned(),
                    verdict,
                    duration_ms: query_started.elapsed().as_millis() as u64,
                    observed_rows: observed.len(),
                    expected_rows: expected.len(),
                    observed_sample: if verdict == "mismatched" {
                        sample(&observed)
                    } else {
                        String::new()
                    },
                    expected_sample: if verdict == "mismatched" {
                        sample(&expected)
                    } else {
                        String::new()
                    },
                    error: String::new(),
                });
            }
            Err(error) => {
                query_ms_total += query_started.elapsed().as_millis() as u64;
                eprintln!(
                    "  [{}] err {}ms {}",
                    task.qid,
                    query_started.elapsed().as_millis(),
                    error.to_string().chars().take(80).collect::<String>()
                );
                errored += 1;
                record(QueryDetail {
                    qid: task.qid.clone(),
                    domain: domain.to_owned(),
                    verdict: "errored",
                    duration_ms: query_started.elapsed().as_millis() as u64,
                    observed_rows: 0,
                    expected_rows: 0,
                    observed_sample: String::new(),
                    expected_sample: String::new(),
                    error: error.to_string().chars().take(160).collect(),
                });
            }
        }
    }
    let (page_cache_mb, wal_mb) = memory_stats_mb(&fixture.connection);
    Ok(DomainReport {
        domain: domain.to_owned(),
        entities: kg.entities.len(),
        relations: kg.relations.len(),
        load_ms,
        queries: selected.len(),
        matched,
        mismatched,
        errored,
        query_ms_total,
        peak_rss_mb: peak_rss_mb(),
        page_cache_mb,
        wal_mb,
    })
}

pub fn load_tasks(path: &Path) -> Result<Vec<BenchTask>> {
    serde_json::from_str(
        &fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?,
    )
    .context("parsing test.json")
}
