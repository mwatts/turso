//! TCK graph side-effect snapshotting and comparison.

use gherkin::Step;
use turso_core::{Numeric, Value};

pub(super) struct GraphCounters {
    nodes: i64,
    relationships: i64,
    properties: std::collections::BTreeMap<(char, i64, String), String>,
    labels: std::collections::BTreeSet<String>,
}

/// Snapshots node/edge counts, per-entity property key/value maps, and
/// distinct label names so in-place property overwrites count as both
/// `+properties` and `-properties` per openCypher TCK side-effect rules.
pub(super) fn graph_counters(
    connection: &std::sync::Arc<turso_core::Connection>,
    labels_table: &str,
    graph: turso_graph_ir::GraphId,
) -> Result<GraphCounters, String> {
    let count = |sql: &str| -> Result<i64, String> {
        let rows = connection
            .prepare_internal(sql)
            .and_then(|mut statement| statement.run_collect_rows())
            .map_err(|error| error.to_string())?;
        match rows.first().and_then(|row| row.first()) {
            Some(Value::Numeric(Numeric::Integer(value))) => Ok(*value),
            other => Err(format!("count query returned {other:?}")),
        }
    };
    let gid = graph.get() as i64;
    let nodes_tbl = turso_graph_frontend::owned_nodes_table(gid);
    let edges_tbl = turso_graph_frontend::owned_edges_table(gid);

    let mut properties = std::collections::BTreeMap::new();
    for (kind, tbl) in [('n', nodes_tbl.as_str()), ('e', edges_tbl.as_str())] {
        let rows = connection
            .prepare_internal(format!("SELECT id, json(props) FROM \"{tbl}\""))
            .and_then(|mut stmt| stmt.run_collect_rows())
            .map_err(|error| error.to_string())?;
        for row in rows {
            let (Some(Value::Numeric(Numeric::Integer(id))), Some(Value::Text(props_txt))) =
                (row.first(), row.get(1))
            else {
                continue;
            };
            if let Ok(serde_json::Value::Object(map)) =
                serde_json::from_str::<serde_json::Value>(props_txt.as_str())
            {
                for (k, v) in map {
                    if !v.is_null() {
                        properties.insert((kind, *id, k), v.to_string());
                    }
                }
            }
        }
    }

    let mut labels = std::collections::BTreeSet::new();
    let lrows = connection
        .prepare_internal(format!("SELECT DISTINCT label FROM \"{labels_table}\""))
        .and_then(|mut stmt| stmt.run_collect_rows())
        .map_err(|error| error.to_string())?;
    for row in lrows {
        if let Some(Value::Text(lbl)) = row.first() {
            labels.insert(lbl.as_str().to_owned());
        }
    }

    Ok(GraphCounters {
        nodes: count(&format!("SELECT count(*) FROM \"{nodes_tbl}\""))?,
        relationships: count(&format!("SELECT count(*) FROM \"{edges_tbl}\""))?,
        properties,
        labels,
    })
}

pub(super) fn compare_side_effects(
    connection: &std::sync::Arc<turso_core::Connection>,
    labels_table: &str,
    graph: turso_graph_ir::GraphId,
    before: Result<&GraphCounters, &String>,
    step: &Step,
) -> Result<(), String> {
    let before = before.map_err(|error| format!("side-effect baseline failed: {error}"))?;
    let after = graph_counters(connection, labels_table, graph)
        .map_err(|error| format!("side-effect measurement failed: {error}"))?;
    let mut observed = std::collections::BTreeMap::new();
    let diff = |added: &str, removed: &str, delta: i64| {
        [
            (added.to_owned(), delta.max(0)),
            (removed.to_owned(), (-delta).max(0)),
        ]
    };
    let mut added_props = 0_i64;
    let mut removed_props = 0_i64;
    for (k, v_after) in &after.properties {
        match before.properties.get(k) {
            None => added_props += 1,
            Some(v_before) if v_before != v_after => {
                added_props += 1;
                removed_props += 1;
            }
            _ => {}
        }
    }
    for k in before.properties.keys() {
        if !after.properties.contains_key(k) {
            removed_props += 1;
        }
    }
    let added_labels = after.labels.difference(&before.labels).count() as i64;
    let removed_labels = before.labels.difference(&after.labels).count() as i64;

    for (key, value) in diff("+nodes", "-nodes", after.nodes - before.nodes)
        .into_iter()
        .chain(diff(
            "+relationships",
            "-relationships",
            after.relationships - before.relationships,
        ))
        .chain([
            ("+properties".to_owned(), added_props),
            ("-properties".to_owned(), removed_props),
            ("+labels".to_owned(), added_labels),
            ("-labels".to_owned(), removed_labels),
        ])
    {
        observed.insert(key, value);
    }
    let Some(table) = &step.table else {
        return Err("side-effect expectation has no table".to_owned());
    };
    for row in &table.rows {
        let [key, expected] = row.as_slice() else {
            return Err(format!("unexpected side-effect row {row:?}"));
        };
        let expected: i64 = expected
            .trim()
            .parse()
            .map_err(|_| format!("unparsable side-effect count {expected:?}"))?;
        match observed.get(key.trim()) {
            Some(actual) if *actual == expected => {}
            Some(actual) => {
                return Err(format!(
                    "side effect {key} expected {expected}, observed {actual}"
                ));
            }
            // Labels are not physically stored in the relational model.
            None => {
                return Err(format!(
                    "side effect {key} is not measurable in this fixture"
                ));
            }
        }
    }
    // Any measured effect the expectation does not mention must be zero.
    for (key, actual) in &observed {
        if *actual != 0
            && !table
                .rows
                .iter()
                .any(|row| row.first().map(|k| k.trim()) == Some(key.as_str()))
        {
            return Err(format!("unexpected side effect {key} = {actual}"));
        }
    }
    Ok(())
}
