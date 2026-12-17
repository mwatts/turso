use std::collections::BTreeSet;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Instant;

use turso_core::{DatabaseOpts, MemoryIO, Numeric, OpenFlags, Value};
use turso_graph_frontend::{
    open_database_with_io, owned_edges_table, owned_labels_table, owned_nodes_table,
    GraphConnection, DEFAULT_END_ROLE_ID, DEFAULT_START_ROLE_ID,
};
use turso_graph_runtime::BuildLimits;

/// Verifies exact result equivalence and measures latency crossover between
/// bounded recursive CTEs (`[*1..k]`) and CSR-backed `graph_expand` across hop
/// depths 1..=4 on a 120-node / 360-edge synthetic graph.
#[test]
fn bounded_recursive_cte_matches_csr_graph_expand_across_hop_depths() {
    let io: Arc<dyn turso_core::IO> = Arc::new(MemoryIO::new());
    let db = open_database_with_io(io, ":memory:", OpenFlags::default(), DatabaseOpts::new())
        .expect("open db");
    let conn = GraphConnection::connect(&db).expect("connect");
    let g = conn.create_owned_graph("bench", false).expect("create");
    let gid = g.id.get() as i64;

    let nodes_tbl = owned_nodes_table(gid);
    let labels_tbl = owned_labels_table(gid);
    let edges_tbl = owned_edges_table(gid);
    let raw = conn.inner();

    let node_count = 120i64;
    let mut begin = raw
        .prepare_engine_schema_statement("BEGIN IMMEDIATE")
        .expect("begin");
    begin.run_ignore_rows().expect("begin");

    let mut ins_n = raw
        .prepare_internal(format!(
            "INSERT INTO \"{nodes_tbl}\" (id, labels, props) VALUES (?1, jsonb('[\"Node\"]'), jsonb(?2))"
        ))
        .expect("ins_n");
    let mut ins_l = raw
        .prepare_internal(format!(
            "INSERT INTO \"{labels_tbl}\" (label, nid) VALUES ('Node', ?1)"
        ))
        .expect("ins_l");
    let mut ins_e = raw
        .prepare_internal(format!(
            "INSERT INTO \"{edges_tbl}\" (id, type, src, dst, props) VALUES (?1, 'LINK', ?2, ?3, jsonb('{{}}'))"
        ))
        .expect("ins_e");

    for id in 1..=node_count {
        ins_n.reset().expect("reset");
        ins_n
            .bind_at(NonZeroUsize::new(1).expect("1"), Value::from_i64(id))
            .expect("bind");
        ins_n
            .bind_at(
                NonZeroUsize::new(2).expect("2"),
                Value::build_text(format!("{{\"k\":{id}}}")),
            )
            .expect("bind");
        ins_n.run_ignore_rows().expect("run");

        ins_l.reset().expect("reset");
        ins_l
            .bind_at(NonZeroUsize::new(1).expect("1"), Value::from_i64(id))
            .expect("bind");
        ins_l.run_ignore_rows().expect("run");
    }

    let mut eid = 1i64;
    for src in 1..=node_count {
        for stride in [1i64, 7, 19] {
            let dst = ((src - 1 + stride) % node_count) + 1;
            ins_e.reset().expect("reset");
            ins_e
                .bind_at(NonZeroUsize::new(1).expect("1"), Value::from_i64(eid))
                .expect("bind");
            ins_e
                .bind_at(NonZeroUsize::new(2).expect("2"), Value::from_i64(src))
                .expect("bind");
            ins_e
                .bind_at(NonZeroUsize::new(3).expect("3"), Value::from_i64(dst))
                .expect("bind");
            ins_e.run_ignore_rows().expect("run");
            eid += 1;
        }
    }
    let mut commit = raw
        .prepare_engine_schema_statement("COMMIT")
        .expect("commit");
    commit.run_ignore_rows().expect("commit");

    let build_start = Instant::now();
    let (_csr, rel_types) = conn
        .build_snapshot("bench", BuildLimits::default())
        .expect("build CSR");
    let build_us = build_start.elapsed().as_micros();
    let link_tid = *rel_types.get("LINK").expect("LINK tid");

    for max_hops in 1..=4u32 {
        let cte_query = format!(
            "MATCH (a:Node {{k: 1}})-[:LINK*1..{max_hops}]->(b:Node) RETURN DISTINCT id(b)"
        );
        let t0 = Instant::now();
        let cte_rows = conn.execute_cypher("bench", &cte_query).expect("cte query");
        let cte_us = t0.elapsed().as_micros();
        let cte_set: BTreeSet<i64> = cte_rows
            .into_iter()
            .filter_map(|r| match r.first() {
                Some(Value::Numeric(Numeric::Integer(v))) => Some(*v),
                _ => None,
            })
            .collect();

        let csr_sql = format!(
            "SELECT DISTINCT end_node FROM graph_expand({}, 1, {}, {}, {}, 0, 1, {})",
            g.id.get(),
            link_tid.get(),
            DEFAULT_START_ROLE_ID,
            DEFAULT_END_ROLE_ID,
            max_hops,
        );
        let t1 = Instant::now();
        let csr_rows = conn
            .prepare_sqlite(&csr_sql)
            .expect("prepare csr")
            .run_collect_rows()
            .expect("run csr");
        let csr_us = t1.elapsed().as_micros();
        let csr_set: BTreeSet<i64> = csr_rows
            .into_iter()
            .filter_map(|r| match r.first() {
                Some(Value::Numeric(Numeric::Integer(v))) => Some(*v),
                _ => None,
            })
            .collect();

        assert_eq!(
            cte_set, csr_set,
            "CTE and CSR graph_expand disagreed at max_hops={max_hops}"
        );
        eprintln!(
            "hops=1..{max_hops} reachable={} cte_us={cte_us} csr_us={csr_us} csr_build_us={build_us}",
            cte_set.len()
        );
    }
}
