use std::{collections::BTreeMap, fs, path::Path, time::Instant};

use anyhow::{Context, Result};
use serde::Deserialize;
use turso_graph_frontend::Parameters;

use crate::{
    history::{recorded_at, result_digest_with, ResultOrdering},
    identity::TestId,
    model::{
        Expectation, Outcome, ResultRecord, RunEnvironment, SourceIdentity, TestKind,
        HISTORY_SCHEMA_VERSION,
    },
    runner::{empty_fixture, GraphFixture},
};

#[derive(Debug, Deserialize)]
pub struct PerformanceManifest {
    version: u32,
    profile: Vec<PerformanceProfile>,
}

#[derive(Debug, Deserialize)]
struct PerformanceProfile {
    name: String,
    scales: Vec<u64>,
    iterations: u32,
}

impl PerformanceManifest {
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let manifest: Self = toml::from_str(
            &fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?,
        )
        .with_context(|| format!("parsing {}", path.display()))?;
        anyhow::ensure!(
            manifest.version == 1,
            "unsupported performance manifest version"
        );
        for profile in &manifest.profile {
            anyhow::ensure!(
                matches!(profile.name.as_str(), "smoke" | "deep")
                    && !profile.scales.is_empty()
                    && profile.scales.iter().all(|scale| *scale > 1)
                    && profile.iterations > 0,
                "invalid performance profile `{}`",
                profile.name
            );
        }
        Ok(manifest)
    }

    pub fn run(
        &self,
        profile_name: &str,
        environment: RunEnvironment,
        run_id: &str,
    ) -> Result<Vec<ResultRecord>> {
        let profile = self
            .profile
            .iter()
            .find(|profile| profile.name == profile_name)
            .with_context(|| format!("unknown performance profile `{profile_name}`"))?;
        let mut records = Vec::new();
        for &scale in &profile.scales {
            records.extend(run_scale(
                profile_name,
                environment.clone(),
                run_id,
                scale,
                profile.iterations,
            ));
        }
        Ok(records)
    }
}

struct Measurement {
    duration_ns: u64,
    units: u64,
    rows: Vec<Vec<String>>,
    nodes: u64,
    relationships: u64,
    page_cache_mb: u64,
    wal_mb: u64,
}

fn run_scale(
    profile: &str,
    environment: RunEnvironment,
    run_id: &str,
    scale: u64,
    iterations: u32,
) -> Vec<ResultRecord> {
    ["create", "bulk-load", "load", "query", "delete"]
        .into_iter()
        .map(|operation| {
            let result = match operation {
                "create" => measure_create(scale),
                "bulk-load" => measure_bulk_load(scale),
                "load" => measure_load(scale),
                "query" => measure_query(scale, iterations),
                "delete" => measure_delete(scale),
                _ => unreachable!(),
            };
            record(
                profile,
                environment.clone(),
                run_id,
                operation,
                scale,
                iterations,
                result,
            )
        })
        .collect()
}

fn measure_create(scale: u64) -> Result<Measurement> {
    let fixture = empty_fixture(&format!("perf-create-{scale}"))?;
    let parameters = Parameters::new();
    let started = Instant::now();
    for id in 1..=scale {
        fixture.session.execute(
            &format!("CREATE (:Person {{id: {id}, name: 'node-{id}', age: {id}}})"),
            &parameters,
        )?;
    }
    let duration_ns = elapsed_ns(started);
    validate_counts(&fixture, scale, 0)?;
    Ok(measurement(
        &fixture,
        duration_ns,
        scale,
        Vec::new(),
        scale,
        0,
    ))
}

fn measure_bulk_load(scale: u64) -> Result<Measurement> {
    let fixture = empty_fixture(&format!("perf-bulk-{scale}"))?;
    let started = Instant::now();
    seed_line_graph(&fixture, scale)?;
    let duration_ns = elapsed_ns(started);
    validate_counts(&fixture, scale, scale - 1)?;
    Ok(measurement(
        &fixture,
        duration_ns,
        scale.saturating_mul(2).saturating_sub(1),
        Vec::new(),
        scale,
        scale - 1,
    ))
}

fn measure_load(scale: u64) -> Result<Measurement> {
    let fixture = empty_fixture(&format!("perf-load-{scale}"))?;
    seed_line_graph(&fixture, scale)?;
    let started = Instant::now();
    let rows = fixture.session.query(
        "MATCH (:Person {name: 'node-1'})-[:KNOWS*1..3]->(b:Person) RETURN count(b)",
        &Parameters::new(),
    )?;
    let duration_ns = elapsed_ns(started);
    anyhow::ensure!(
        stringify_rows(rows.clone()) == vec![vec![scale.saturating_sub(1).min(3).to_string()]],
        "snapshot load returned an unexpected traversal count"
    );
    validate_counts(&fixture, scale, scale - 1)?;
    Ok(measurement(
        &fixture,
        duration_ns,
        scale.saturating_mul(2).saturating_sub(1),
        stringify_rows(rows),
        scale,
        scale - 1,
    ))
}

fn measure_query(scale: u64, iterations: u32) -> Result<Measurement> {
    let fixture = empty_fixture(&format!("perf-query-{scale}"))?;
    seed_line_graph(&fixture, scale)?;
    let query = format!(
        "MATCH (n:Person {{name: 'node-{}'}}) RETURN n.name",
        scale / 2
    );
    let parameters = Parameters::new();
    fixture.session.query(&query, &parameters)?;
    let started = Instant::now();
    let mut rows = Vec::new();
    for _ in 0..iterations {
        rows = stringify_rows(fixture.session.query(&query, &parameters)?);
    }
    let duration_ns = elapsed_ns(started);
    anyhow::ensure!(
        rows == vec![vec![format!("node-{}", scale / 2)]],
        "point query returned an unexpected row"
    );
    validate_counts(&fixture, scale, scale - 1)?;
    Ok(measurement(
        &fixture,
        duration_ns,
        u64::from(iterations),
        rows,
        scale,
        scale - 1,
    ))
}

fn measure_delete(scale: u64) -> Result<Measurement> {
    let fixture = empty_fixture(&format!("perf-delete-{scale}"))?;
    seed_line_graph(&fixture, scale)?;
    let started = Instant::now();
    fixture
        .session
        .execute("MATCH (n:Person) DETACH DELETE n", &Parameters::new())?;
    let duration_ns = elapsed_ns(started);
    validate_counts(&fixture, 0, 0)?;
    Ok(measurement(&fixture, duration_ns, scale, Vec::new(), 0, 0))
}

fn validate_counts(fixture: &GraphFixture, nodes: u64, relationships: u64) -> Result<()> {
    let parameters = Parameters::new();
    let actual_nodes = stringify_rows(
        fixture
            .session
            .query("MATCH (n:Person) RETURN count(n)", &parameters)?,
    );
    let actual_relationships = stringify_rows(
        fixture
            .session
            .query("MATCH ()-[r:KNOWS]->() RETURN count(r)", &parameters)?,
    );
    anyhow::ensure!(
        actual_nodes == vec![vec![nodes.to_string()]]
            && actual_relationships == vec![vec![relationships.to_string()]],
        "expected {nodes} nodes and {relationships} relationships, observed {actual_nodes:?} and {actual_relationships:?}"
    );
    Ok(())
}

fn measurement(
    fixture: &GraphFixture,
    duration_ns: u64,
    units: u64,
    rows: Vec<Vec<String>>,
    nodes: u64,
    relationships: u64,
) -> Measurement {
    let (page_cache_mb, wal_mb) = crate::cypherbench::memory_stats_mb(&fixture.connection);
    Measurement {
        duration_ns,
        units,
        rows,
        nodes,
        relationships,
        page_cache_mb,
        wal_mb,
    }
}

fn elapsed_ns(started: Instant) -> u64 {
    started.elapsed().as_nanos().try_into().unwrap_or(u64::MAX)
}

fn record(
    profile: &str,
    environment: RunEnvironment,
    run_id: &str,
    operation: &str,
    scale: u64,
    iterations: u32,
    result: Result<Measurement>,
) -> ResultRecord {
    let measured_iterations = if operation == "query" { iterations } else { 1 };
    let test_id = TestId::parse(format!("perf.line.{operation}.s{scale:06}"))
        .expect("generated performance identity is valid");
    let source = SourceIdentity {
        name: "Turso graph frontend".to_owned(),
        repository: "https://github.com/tursodatabase/turso".to_owned(),
        revision: environment.git_commit.clone(),
        path: "graph/testkit/src/performance.rs".to_owned(),
        case: format!("line graph {operation} at scale {scale}"),
        license: "MIT".to_owned(),
        adaptation: "native-performance-case".to_owned(),
        issue: None,
        fixed_commit: None,
    };
    match result {
        Ok(measurement) => ResultRecord {
            schema_version: HISTORY_SCHEMA_VERSION,
            semantics_version: turso_graph_ir::SEMANTIC_PROFILE_VERSION,
            run_id: run_id.to_owned(),
            recorded_at: recorded_at(),
            environment,
            suite: format!("performance-{profile}"),
            test_id,
            kind: TestKind::Performance,
            area: "lifecycle".to_owned(),
            fixture: "line".to_owned(),
            expectation: Expectation::Rows,
            outcome: Outcome::Passed,
            duration_ns: measurement.duration_ns,
            source,
            operation: Some(operation.to_owned()),
            graph_shape: Some("line".to_owned()),
            scale: Some(scale),
            iterations: Some(measured_iterations),
            throughput_per_second: Some(
                measurement.units as f64 * 1_000_000_000.0 / measurement.duration_ns.max(1) as f64,
            ),
            row_count: Some(measurement.rows.len() as u64),
            node_count: Some(measurement.nodes),
            relationship_count: Some(measurement.relationships),
            // Benchmark rows are never compared against an expectation; the
            // digest exists only to catch drift across runs. Hashing them as a
            // sequence would report drift on any B-tree layout change.
            result_digest: Some(result_digest_with(
                &measurement.rows,
                ResultOrdering::Unordered,
            )),
            message: None,
            dimensions: BTreeMap::from([
                ("units".to_owned(), measurement.units.to_string()),
                (
                    "peak_rss_mb".to_owned(),
                    crate::cypherbench::peak_rss_mb().to_string(),
                ),
                (
                    "page_cache_mb".to_owned(),
                    measurement.page_cache_mb.to_string(),
                ),
                ("wal_mb".to_owned(), measurement.wal_mb.to_string()),
            ]),
        },
        Err(error) => ResultRecord {
            schema_version: HISTORY_SCHEMA_VERSION,
            semantics_version: turso_graph_ir::SEMANTIC_PROFILE_VERSION,
            run_id: run_id.to_owned(),
            recorded_at: recorded_at(),
            environment,
            suite: format!("performance-{profile}"),
            test_id,
            kind: TestKind::Performance,
            area: "lifecycle".to_owned(),
            fixture: "line".to_owned(),
            expectation: Expectation::Rows,
            outcome: Outcome::Failed,
            duration_ns: 0,
            source,
            operation: Some(operation.to_owned()),
            graph_shape: Some("line".to_owned()),
            scale: Some(scale),
            iterations: Some(measured_iterations),
            throughput_per_second: None,
            row_count: None,
            node_count: None,
            relationship_count: None,
            result_digest: None,
            message: Some(format!("{error:#}")),
            dimensions: BTreeMap::new(),
        },
    }
}

fn seed_line_graph(fixture: &crate::runner::GraphFixture, scale: u64) -> Result<()> {
    let conn = &fixture.connection;
    let nodes = &fixture.nodes_table;
    let labels = &fixture.labels_table;
    let edges = &fixture.edges_table;

    let mut begin = conn.prepare_engine_schema_statement("BEGIN IMMEDIATE")?;
    begin.run_ignore_rows()?;
    let mut ins_n = conn.prepare_internal(format!(
        "INSERT INTO \"{nodes}\" (id, labels, props) VALUES (?1, jsonb('[\"Person\"]'), jsonb(?2))"
    ))?;
    let mut ins_l = conn.prepare_internal(format!(
        "INSERT OR IGNORE INTO \"{labels}\" (label, nid) VALUES ('Person', ?1)"
    ))?;
    let mut ins_e = conn.prepare_internal(format!(
        "INSERT INTO \"{edges}\" (id, type, src, dst, props) VALUES (?1, 'KNOWS', ?2, ?3, jsonb('{{}}'))"
    ))?;

    for id in 1..=scale {
        let props = format!("{{\"name\":\"node-{id}\",\"age\":{}}}", id % 100);
        ins_n.reset()?;
        ins_n.bind_at(
            std::num::NonZeroUsize::new(1).expect("1"),
            turso_core::Value::from_i64(id as i64),
        )?;
        ins_n.bind_at(
            std::num::NonZeroUsize::new(2).expect("2"),
            turso_core::Value::build_text(props),
        )?;
        ins_n.run_ignore_rows()?;

        ins_l.reset()?;
        ins_l.bind_at(
            std::num::NonZeroUsize::new(1).expect("1"),
            turso_core::Value::from_i64(id as i64),
        )?;
        ins_l.run_ignore_rows()?;
    }
    for id in 1..scale {
        ins_e.reset()?;
        ins_e.bind_at(
            std::num::NonZeroUsize::new(1).expect("1"),
            turso_core::Value::from_i64(id as i64),
        )?;
        ins_e.bind_at(
            std::num::NonZeroUsize::new(2).expect("2"),
            turso_core::Value::from_i64(id as i64),
        )?;
        ins_e.bind_at(
            std::num::NonZeroUsize::new(3).expect("3"),
            turso_core::Value::from_i64((id + 1) as i64),
        )?;
        ins_e.run_ignore_rows()?;
    }
    let mut commit = conn.prepare_engine_schema_statement("COMMIT")?;
    commit.run_ignore_rows()?;
    Ok(())
}

fn stringify_rows(rows: Vec<Vec<turso_core::Value>>) -> Vec<Vec<String>> {
    rows.into_iter()
        .map(|row| row.into_iter().map(|value| value.to_string()).collect())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seed_line_graph_has_stable_cardinality() {
        let fixture = empty_fixture("line-cardinality").expect("fixture");
        seed_line_graph(&fixture, 3).expect("seed line graph");
        validate_counts(&fixture, 3, 2).expect("3 nodes and 2 edges");
    }
}
