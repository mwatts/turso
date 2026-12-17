use std::{collections::BTreeMap, sync::Arc, time::Instant};

use thiserror::Error;
use turso_core::{Connection, DatabaseOpts, MemoryIO, OpenFlags, Value};
use turso_graph_frontend::{
    owned_edges_table, owned_labels_table, owned_nodes_table, strip_explain_prefix,
    GraphConnection, Parameters, QueryResult,
};
use turso_graph_ir as ir;

use crate::{
    history::{recorded_at, result_digest_with, ResultOrdering},
    manifest::Scenario,
    model::{Outcome, ResultRecord, RunEnvironment, HISTORY_SCHEMA_VERSION},
};

#[derive(Debug, Error)]
pub enum RunnerError {
    #[error("failed to initialize graph fixture: {0}")]
    Fixture(String),
    #[error("scenario parameter `{name}` has unsupported TOML value {value}")]
    Parameter { name: String, value: toml::Value },
}

#[derive(Debug)]
pub struct ScenarioRunner {
    environment: RunEnvironment,
    run_id: String,
    suite: String,
}

impl ScenarioRunner {
    pub fn new(
        environment: RunEnvironment,
        run_id: impl Into<String>,
        suite: impl Into<String>,
    ) -> Self {
        Self {
            environment,
            run_id: run_id.into(),
            suite: suite.into(),
        }
    }

    pub fn run(&self, scenario: &Scenario) -> Result<ResultRecord, RunnerError> {
        let parameters = parameters(&scenario.parameters)?;
        let fixture = fixture(&scenario.fixture, scenario)?;
        let started = Instant::now();
        let result = execute(&fixture.session, scenario, &parameters);
        let duration_ns = started.elapsed().as_nanos().try_into().unwrap_or(u64::MAX);
        let (outcome, rows, message) = classify(scenario, result);
        let row_count = rows.as_ref().map(|rows| rows.len() as u64);
        let result_digest = rows
            .as_ref()
            .map(|rows| result_digest_with(rows, scenario_ordering(scenario)));
        Ok(ResultRecord {
            schema_version: HISTORY_SCHEMA_VERSION,
            semantics_version: turso_graph_ir::SEMANTIC_PROFILE_VERSION,
            run_id: self.run_id.clone(),
            recorded_at: recorded_at(),
            environment: self.environment.clone(),
            suite: self.suite.clone(),
            test_id: scenario.id.clone(),
            kind: scenario.kind,
            area: scenario.area.clone(),
            fixture: scenario.fixture.clone(),
            expectation: scenario.expectation,
            outcome,
            duration_ns,
            source: scenario.source.clone(),
            operation: None,
            graph_shape: None,
            scale: None,
            iterations: None,
            throughput_per_second: None,
            row_count,
            node_count: None,
            relationship_count: None,
            result_digest,
            message,
            dimensions: BTreeMap::new(),
        })
    }
}

/// Thin testkit session adapter binding one active owned graph name and id onto
/// `turso_graph_frontend::GraphConnection`.
#[derive(Debug)]
pub struct TestSession {
    conn: GraphConnection,
    graph_name: String,
    graph_id: ir::GraphId,
}

impl TestSession {
    pub fn graph_id(&self) -> ir::GraphId {
        self.graph_id
    }

    pub fn graph_name(&self) -> &str {
        &self.graph_name
    }

    pub fn connection(&self) -> &GraphConnection {
        &self.conn
    }

    pub fn query(
        &self,
        cypher: &str,
        params: &Parameters,
    ) -> turso_graph_frontend::Result<Vec<Vec<Value>>> {
        let trimmed = strip_trailing_semicolon(cypher);
        let (is_explain, inner) = strip_explain_prefix(trimmed);
        if is_explain {
            return self.conn.explain_cypher(&self.graph_name, inner, false);
        }
        self.conn
            .execute_cypher_with_params(&self.graph_name, inner, params)
    }

    pub fn execute(
        &self,
        cypher: &str,
        params: &Parameters,
    ) -> turso_graph_frontend::Result<QueryResult> {
        let trimmed = strip_trailing_semicolon(cypher);
        let (is_explain, inner) = strip_explain_prefix(trimmed);
        if is_explain {
            let rows = self.conn.explain_cypher(&self.graph_name, inner, false)?;
            return Ok(QueryResult {
                rows,
                result_types: Vec::new(),
            });
        }
        self.conn
            .execute_cypher_typed(&self.graph_name, inner, params)
    }
}

pub struct GraphFixture {
    pub _database: Arc<turso_core::Database>,
    pub connection: Arc<Connection>,
    pub session: TestSession,
    pub graph_id: ir::GraphId,
    pub nodes_table: String,
    pub labels_table: String,
    pub edges_table: String,
}

impl std::fmt::Debug for GraphFixture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GraphFixture")
            .field("graph_id", &self.graph_id)
            .field("nodes_table", &self.nodes_table)
            .field("labels_table", &self.labels_table)
            .field("edges_table", &self.edges_table)
            .finish_non_exhaustive()
    }
}

pub fn empty_fixture(name: &str) -> Result<GraphFixture, RunnerError> {
    build_fixture_with_io(name, Arc::new(MemoryIO::new()), &format!(":memory:{name}"))
}

/// Empty fixture backed by a database file instead of MemoryIO, so
/// residency is bounded by the page cache rather than the whole database.
/// Any existing database at `path` (and its WAL) is removed first.
pub fn empty_fixture_on_disk(
    name: &str,
    path: &std::path::Path,
) -> Result<GraphFixture, RunnerError> {
    for suffix in ["", "-wal", "-shm"] {
        let target = format!("{}{suffix}", path.display());
        if std::path::Path::new(&target).exists() {
            std::fs::remove_file(&target)
                .map_err(|error| RunnerError::Fixture(error.to_string()))?;
        }
    }
    let io = Arc::new(
        turso_core::PlatformIO::new().map_err(|error| RunnerError::Fixture(error.to_string()))?,
    );
    build_fixture_with_io(name, io, &path.display().to_string())
}

pub(crate) fn empty_fixture_with_parameters(
    name: &str,
    _parameters: &Parameters,
) -> Result<GraphFixture, RunnerError> {
    empty_fixture(name)
}

fn fixture(name: &str, scenario: &Scenario) -> Result<GraphFixture, RunnerError> {
    if name != "social" {
        return Err(RunnerError::Fixture(format!("unknown fixture `{name}`")));
    }
    let fixture = empty_fixture(scenario.id.as_str())?;
    let seed_cypher = "\
        CREATE (p1:Person {id: 1, name: 'Ada', age: 40}), \
               (p2:Person {id: 2, name: 'Grace', age: 35}), \
               (p3:Person {id: 3, name: 'Linus', age: 30}), \
               (p4:Person {id: 4, name: 'Edsger', age: 50}), \
               (p1)-[:KNOWS {id: 10, src: 1, dst: 2}]->(p2), \
               (p2)-[:KNOWS {id: 20, src: 2, dst: 3}]->(p3), \
               (p1)-[:KNOWS {id: 30, src: 1, dst: 3}]->(p3)";
    fixture
        .session
        .execute(seed_cypher, &Parameters::new())
        .map_err(|error| RunnerError::Fixture(error.to_string()))?;
    for sql in &scenario.setup_sql {
        fixture
            .connection
            .execute(sql)
            .map_err(|error| RunnerError::Fixture(error.to_string()))?;
    }
    Ok(fixture)
}

fn build_fixture_with_io(
    _name: &str,
    io: Arc<dyn turso_core::IO>,
    path: &str,
) -> Result<GraphFixture, RunnerError> {
    let database = turso_graph_frontend::open_database_with_io(
        io,
        path,
        OpenFlags::default(),
        DatabaseOpts::new(),
    )
    .map_err(|error| RunnerError::Fixture(error.to_string()))?;
    let graph_conn = GraphConnection::connect(&database)
        .map_err(|error| RunnerError::Fixture(error.to_string()))?;
    let registered = graph_conn
        .create_owned_graph("social", true)
        .map_err(|error| RunnerError::Fixture(error.to_string()))?;
    let connection = graph_conn.inner().clone();
    let gid = registered.id.get() as i64;
    let session = TestSession {
        conn: graph_conn,
        graph_name: registered.name,
        graph_id: registered.id,
    };
    Ok(GraphFixture {
        _database: database,
        connection,
        session,
        graph_id: registered.id,
        nodes_table: owned_nodes_table(gid),
        labels_table: owned_labels_table(gid),
        edges_table: owned_edges_table(gid),
    })
}

fn strip_trailing_semicolon(query: &str) -> &str {
    let trimmed = query.trim();
    trimmed.strip_suffix(';').map_or(trimmed, str::trim_end)
}

fn parameters(values: &BTreeMap<String, toml::Value>) -> Result<Parameters, RunnerError> {
    let mut out = Parameters::new();
    for (name, value) in values {
        let value = match value {
            toml::Value::String(value) => Value::build_text(value.clone()),
            toml::Value::Integer(value) => Value::from_i64(*value),
            toml::Value::Float(value) => Value::from_f64(*value),
            toml::Value::Boolean(value) => Value::from_i64(i64::from(*value)),
            value => {
                return Err(RunnerError::Parameter {
                    name: name.clone(),
                    value: value.clone(),
                });
            }
        };
        out.insert(name.clone(), value);
    }
    Ok(out)
}

fn execute(
    session: &TestSession,
    scenario: &Scenario,
    parameters: &Parameters,
) -> Result<Vec<Vec<String>>, String> {
    let rows = match scenario.action.as_str() {
        "query" => session.query(&scenario.query, parameters),
        "mutation" => match scenario.verification_query.as_deref() {
            Some(verification) => session
                .execute(&scenario.query, parameters)
                .and_then(|_| session.query(verification, parameters)),
            None => session
                .execute(&scenario.query, parameters)
                .map(|_| Vec::new()),
        },
        _ => unreachable!("manifest validation constrains actions"),
    }
    .map_err(|error| error.to_string())?;
    let mut rows = rows
        .into_iter()
        .map(|row| {
            row.into_iter()
                .map(|value| match value {
                    Value::Null => "<null>".to_owned(),
                    value => value.to_string(),
                })
                .collect()
        })
        .collect::<Vec<Vec<String>>>();
    if scenario.ordering == "unordered" {
        rows.sort();
    }
    Ok(rows)
}

fn scenario_ordering(scenario: &Scenario) -> ResultOrdering {
    if scenario.ordering == "unordered" {
        ResultOrdering::Unordered
    } else {
        ResultOrdering::Ordered
    }
}

fn classify(
    scenario: &Scenario,
    result: Result<Vec<Vec<String>>, String>,
) -> (Outcome, Option<Vec<Vec<String>>>, Option<String>) {
    match (scenario.expectation, result) {
        (crate::model::Expectation::Rows, Ok(rows)) => {
            let mut expected = scenario.expected_rows.clone();
            if scenario.ordering == "unordered" {
                expected.sort();
            }
            if rows == expected {
                (Outcome::Passed, Some(rows), None)
            } else {
                (
                    Outcome::Failed,
                    Some(rows.clone()),
                    Some(format!("expected {expected:?}, observed {rows:?}")),
                )
            }
        }
        (crate::model::Expectation::Rows, Err(error)) => (Outcome::Failed, None, Some(error)),
        (crate::model::Expectation::Error, Err(error)) => {
            expected_error(scenario, error, Outcome::Passed)
        }
        (crate::model::Expectation::Unsupported, Err(error)) => {
            expected_error(scenario, error, Outcome::Failed)
        }
        (crate::model::Expectation::Error, Ok(rows)) => (
            Outcome::Failed,
            Some(rows),
            Some("expected an error but execution succeeded".to_owned()),
        ),
        (crate::model::Expectation::Unsupported, Ok(rows)) => (
            Outcome::Failed,
            Some(rows),
            Some("known unsupported scenario succeeded and requires reclassification".to_owned()),
        ),
    }
}

fn expected_error(
    scenario: &Scenario,
    error: String,
    success: Outcome,
) -> (Outcome, Option<Vec<Vec<String>>>, Option<String>) {
    let expected = scenario
        .expected_error_contains
        .as_deref()
        .expect("validated error expectation has a pattern");
    if error.contains(expected) {
        (success, None, Some(error))
    } else {
        (
            Outcome::Failed,
            None,
            Some(format!(
                "expected error containing {expected:?}, observed {error:?}"
            )),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixture_keeps_database_alive_for_graph_queries() {
        let fixture = empty_fixture("database-lifetime").expect("fixture should initialize");
        let connection = Arc::downgrade(&fixture.connection);

        let rows = fixture
            .session
            .query("RETURN 1 AS value", &Parameters::new())
            .expect("standalone projection should execute over one unit row");
        assert_eq!(rows, vec![vec![Value::from_i64(1)]]);

        let rows = fixture
            .session
            .query("MATCH (n:Person) RETURN n.name", &Parameters::new())
            .expect("fixture storage should remain available after construction");

        assert!(rows.is_empty());
        drop(fixture);
        assert!(
            connection.upgrade().is_none(),
            "dropping a fixture must release its connection"
        );
    }

    #[test]
    fn entity_set_forms_and_merge_actions_update_rows() {
        let fixture = empty_fixture("set-forms").expect("fixture should initialize");
        let parameters = Parameters::new();
        let mutate = |query: &str| {
            fixture
                .session
                .execute(query, &parameters)
                .unwrap_or_else(|error| panic!("{query} failed: {error}"));
        };
        let row = |query: &str| {
            let rows = fixture
                .session
                .query(query, &parameters)
                .unwrap_or_else(|error| panic!("{query} failed: {error}"));
            rows[0]
                .iter()
                .map(|value| value.to_string())
                .collect::<Vec<_>>()
                .join("|")
        };

        mutate("CREATE (:Person {name: 'Ada', age: 1})");
        mutate("MATCH (n) SET n += {age: 2, city: 'London'}");
        assert_eq!(
            row("MATCH (n) RETURN n.name, n.age, n.city"),
            "Ada|2|London"
        );
        mutate("MATCH (n) SET n = {name: 'Grace'}");
        assert_eq!(row("MATCH (n) RETURN n.name, n.age, n.city"), "Grace||");
        mutate("MERGE (m:Person {name: 'Grace'}) ON MATCH SET m.age = 42");
        assert_eq!(row("MATCH (n {name: 'Grace'}) RETURN n.age"), "42");
        mutate("MERGE (m:Person {name: 'Hopper'}) ON CREATE SET m.age = 7");
        assert_eq!(row("MATCH (n {name: 'Hopper'}) RETURN n.age"), "7");
    }

    #[test]
    fn mutation_return_supports_order_and_distinct() {
        let fixture = empty_fixture("return-order").expect("fixture should initialize");
        let parameters = Parameters::new();
        let summary = fixture
            .session
            .execute(
                "UNWIND [3, 1, 2, 1] AS x CREATE (:Person {age: x}) \
                 RETURN DISTINCT x ORDER BY x DESC",
                &parameters,
            )
            .expect("mutation with ordered distinct return");
        let rows: Vec<String> = summary.rows.iter().map(|row| row[0].to_string()).collect();
        assert_eq!(rows, vec!["3", "2", "1"]);
    }

    #[test]
    fn explain_prefix_returns_core_query_plan() {
        let fixture = empty_fixture("explain-smoke").expect("fixture should initialize");
        let rows = fixture
            .session
            .query("EXPLAIN MATCH (n:Person) RETURN n.name", &Parameters::new())
            .expect("explain should compile through core's plan output");
        assert!(!rows.is_empty(), "plan output should have rows");
    }

    #[test]
    fn optional_match_count_groups_stay_correlated() {
        let fixture = empty_fixture("opt-count").expect("fixture should initialize");
        let parameters = Parameters::new();
        fixture
            .session
            .execute(
                "CREATE (:Person {name: 'Ada'}) CREATE (:Person {name: 'Bob'})",
                &parameters,
            )
            .expect("seed");
        fixture
            .session
            .execute(
                "MATCH (a {name: 'Ada'}) MATCH (b {name: 'Bob'}) CREATE (a)-[:KNOWS]->(b)",
                &parameters,
            )
            .expect("edge");
        let rows = fixture
            .session
            .query(
                "MATCH (n {name: 'Ada'}) OPTIONAL MATCH (n)-[:KNOWS]->(m) \
                 WITH n, count(DISTINCT m) AS num RETURN n.name, num",
                &parameters,
            )
            .expect("query");
        let rendered: Vec<String> = rows[0].iter().map(|v| v.to_string()).collect();
        assert_eq!(rendered, vec!["Ada".to_owned(), "1".to_owned()]);
    }
}
