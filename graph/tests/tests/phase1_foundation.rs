use std::sync::Arc;

use tempfile::TempDir;
use turso_core::{
    ConnectOpts, Database, DatabaseOpts, MemoryIO, Numeric, OpenFlags, OpenOptions, PlatformIO,
    SessionRole, Value, IO,
};
use turso_graph_frontend::{
    open_database_with_io, GraphConnection, GraphHostMode, GraphRegistration,
    NodeSourceRegistration, RelationshipSourceRegistration, SourceKind, STATUS_DIVISION_BY_ZERO,
};
use turso_graph_ir::{NodeId, RelationshipId, RelationshipTypeId, RoleId};
use turso_graph_runtime::{BuildLimits, EdgeInput, Graph};
use turso_sqlite::SqliteDialect;

fn int_val(val: &Value) -> i64 {
    match val {
        Value::Numeric(Numeric::Integer(v)) => *v,
        other => panic!("expected integer, got {other:?}"),
    }
}

fn text_val(val: &Value) -> &str {
    match val {
        Value::Text(t) => t.as_str(),
        other => panic!("expected text, got {other:?}"),
    }
}

fn build_chain_csr() -> Arc<Graph> {
    let nodes = (1..=4)
        .map(|id| NodeId::new(id).unwrap())
        .collect::<Vec<_>>();
    let rel_type = RelationshipTypeId::new(1).unwrap();
    let start_role = RoleId::new(1).unwrap();
    let end_role = RoleId::new(2).unwrap();
    let edges = [(1, 2), (2, 3), (3, 4)]
        .into_iter()
        .enumerate()
        .map(|(edge_id, (src, dst))| EdgeInput {
            relationship: RelationshipId::new(edge_id as u64 + 1).unwrap(),
            from_role: start_role,
            to_role: end_role,
            source: NodeId::new(src).unwrap(),
            target: NodeId::new(dst).unwrap(),
            relationship_type: rel_type,
            weight: Some(1),
        })
        .collect::<Vec<_>>();
    Arc::new(Graph::build(nodes, edges, BuildLimits::default()).unwrap())
}

#[test]
fn dialect_host_bootstrap_catalog_protection_and_reopen() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("graph.db");
    let path_str = path.to_str().unwrap();
    let io: Arc<dyn IO> = Arc::new(PlatformIO::new().unwrap());

    let db = open_database_with_io(
        io.clone(),
        path_str,
        OpenFlags::default(),
        DatabaseOpts::new(),
    )
    .unwrap();
    let conn = GraphConnection::connect(&db).unwrap();
    assert_eq!(conn.host_mode(), GraphHostMode::DialectPinned);

    // Core protects __turso_internal_g_* from user DDL and DML with zero core edits.
    assert!(conn
        .prepare_sqlite("DROP TABLE __turso_internal_g_graphs")
        .is_err());
    assert!(conn
        .prepare_sqlite("DELETE FROM __turso_internal_g_graphs")
        .is_err());

    let created = conn.create_owned_graph("social", false).unwrap();
    assert_eq!(created.name, "social");
    assert!(created.owned);
    assert_eq!(created.sources.len(), 2);
    assert_eq!(created.owned_nodes_table(), "g_social_nodes");
    assert_eq!(created.owned_labels_table(), "g_social_labels");
    assert_eq!(created.owned_edges_table(), "g_social_edges");
    assert!(!turso_core::schema::is_system_table(
        &created.owned_nodes_table()
    ));
    assert!(!turso_core::schema::is_system_table(
        &created.owned_labels_table()
    ));
    assert!(!turso_core::schema::is_system_table(
        &created.owned_edges_table()
    ));

    // User graph tables are directly readable by SQL and included in ANALYZE.
    conn.execute_cypher(
        "social",
        "CREATE (:Person {name: 'Ada'})-[:KNOWS]->(:Person {name: 'Bob'})",
    )
    .unwrap();
    {
        let mut direct_sql = conn
            .prepare_sqlite("SELECT count(*) FROM g_social_nodes")
            .unwrap();
        let direct_rows = direct_sql.run_collect_rows().unwrap();
        assert_eq!(direct_rows[0][0], Value::from_i64(2));
        let mut direct_labels = conn
            .prepare_sqlite("SELECT count(*) FROM g_social_labels WHERE label = 'Person'")
            .unwrap();
        assert_eq!(
            direct_labels.run_collect_rows().unwrap()[0][0],
            Value::from_i64(2)
        );
        let mut analyze_stmt = conn.prepare_sqlite("ANALYZE").unwrap();
        analyze_stmt.run_ignore_rows().unwrap();
        let mut stat_stmt = conn
            .prepare_sqlite("SELECT count(*) FROM sqlite_stat1 WHERE tbl IN ('g_social_nodes', 'g_social_labels', 'g_social_edges')")
            .unwrap();
        let stat_rows = stat_stmt.run_collect_rows().unwrap();
        assert!(
            matches!(stat_rows[0][0], Value::Numeric(turso_core::Numeric::Integer(n)) if n >= 3)
        );
    }

    // Multiple graphs (including colliding sanitized slugs) get distinct user tables.
    let g_dash = conn.create_owned_graph("my-graph", false).unwrap();
    let g_under = conn.create_owned_graph("my_graph", false).unwrap();
    assert_eq!(g_dash.owned_nodes_table(), "g_my_graph_nodes");
    assert_ne!(g_under.owned_nodes_table(), g_dash.owned_nodes_table());
    assert!(g_under.owned_nodes_table().starts_with("g_my_graph_"));
    assert!(g_under.owned_nodes_table().ends_with("_nodes"));
    conn.execute_cypher("my-graph", "CREATE (:A {v: 1})")
        .unwrap();
    conn.execute_cypher("my_graph", "CREATE (:B {v: 2})")
        .unwrap();
    assert_eq!(
        conn.execute_cypher("my-graph", "MATCH (n:A) RETURN n.v")
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        conn.execute_cypher("my_graph", "MATCH (n:B) RETURN n.v")
            .unwrap()
            .len(),
        1
    );
    assert!(conn.drop_graph("my-graph").unwrap());
    assert!(conn.drop_graph("my_graph").unwrap());

    conn.upsert_extension(created.id, "semantic", "v1", br#"{"version":1}"#)
        .unwrap();

    // Query turso_graphs native_ext virtual table.
    let mut stmt = conn
        .prepare_sqlite("SELECT graph_name, kind, source_name, start_col, end_col FROM turso_graphs() ORDER BY kind, source_name")
        .unwrap();
    let rows = stmt.run_collect_rows().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(text_val(&rows[0][0]), "social");
    assert_eq!(text_val(&rows[0][1]), "node");
    assert_eq!(text_val(&rows[1][1]), "rel");
    assert_eq!(text_val(&rows[1][3]), "src");
    assert_eq!(text_val(&rows[1][4]), "dst");

    drop(stmt);
    drop(conn);
    drop(db);

    // Reopen from disk and confirm Catalog::load_steps() populates Schema.dialect_schema.
    let db2 =
        open_database_with_io(io, path_str, OpenFlags::default(), DatabaseOpts::new()).unwrap();
    let conn2 = GraphConnection::connect(&db2).unwrap();
    let graphs = conn2.graphs().unwrap();
    assert_eq!(graphs.len(), 1);
    assert_eq!(graphs[0].name, "social");
    assert_eq!(graphs[0].generation, 2);
    assert_eq!(graphs[0].extensions.len(), 1);
    assert_eq!(graphs[0].extensions[0].kind, "semantic");
    assert_eq!(graphs[0].extensions[0].body, br#"{"version":1}"#);
}

#[test]
fn dialect_host_native_functions_and_tz() {
    let io: Arc<dyn IO> = Arc::new(MemoryIO::new());
    let db =
        open_database_with_io(io, ":memory:", OpenFlags::default(), DatabaseOpts::new()).unwrap();
    let conn = GraphConnection::connect(&db).unwrap();

    let mut stmt = conn
        .prepare_sqlite(
            "SELECT duration_parse('P1DT25H'), \
                    duration_get('P1Y2M3DT4H', 'months'), \
                    temporal_get('2026-06-15T12:30:00+02:00[Europe/Berlin]', 'timezone'), \
                    datetime_add_duration('2026-01-31', 'P1M'), \
                    cypher_add(10, 32), \
                    cypher_equals('[1, 2]', '[1, 2]'), \
                    split('a,b,c', ',')",
        )
        .unwrap();
    let rows = stmt.run_collect_rows().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(text_val(&rows[0][0]), "P1DT25H");
    assert_eq!(int_val(&rows[0][1]), 14);
    assert_eq!(text_val(&rows[0][2]), "Europe/Berlin");
    assert_eq!(text_val(&rows[0][3]), "2026-02-28");
    assert_eq!(int_val(&rows[0][4]), 42);
    assert_eq!(int_val(&rows[0][5]), 1);
    assert_eq!(text_val(&rows[0][6]), r#"["a","b","c"]"#);

    // Structured Cypher division-by-zero error via DialectError.
    let mut div_stmt = conn.prepare_sqlite("SELECT cypher_div(10, 0)").unwrap();
    let err = div_stmt.run_collect_rows().unwrap_err();
    assert_eq!(err.code(), STATUS_DIVISION_BY_ZERO);
}

#[test]
fn dialect_host_yielding_expand_and_connection_hooks_invalidation() {
    let io: Arc<dyn IO> = Arc::new(MemoryIO::new());
    let db =
        open_database_with_io(io, ":memory:", OpenFlags::default(), DatabaseOpts::new()).unwrap();
    let conn = GraphConnection::connect(&db).unwrap();
    let graph = conn.create_owned_graph("net", false).unwrap();

    conn.install_snapshot(graph.id, build_chain_csr()).unwrap();
    assert!(conn.snapshot_is_fresh(graph.id).unwrap());

    let mut stmt = conn
        .prepare_sqlite(&format!(
            "SELECT end_node, hops, path_nodes FROM graph_expand({}, 1, 1, 1, 2, 0, 1, 3) ORDER BY hops",
            graph.id.get()
        ))
        .unwrap();
    let rows = stmt.run_collect_rows().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(int_val(&rows[0][0]), 2);
    assert_eq!(int_val(&rows[0][1]), 1);
    assert_eq!(int_val(&rows[1][0]), 3);
    assert_eq!(int_val(&rows[1][1]), 2);
    assert_eq!(int_val(&rows[2][0]), 4);
    assert_eq!(int_val(&rows[2][1]), 3);

    // ConnectionHooks invalidates snapshot on SAVEPOINT rollback automatically.
    conn.prepare_sqlite("BEGIN IMMEDIATE")
        .unwrap()
        .run_ignore_rows()
        .unwrap();
    assert!(conn.in_write_transaction());
    conn.prepare_sqlite("SAVEPOINT s1")
        .unwrap()
        .run_ignore_rows()
        .unwrap();
    conn.prepare_sqlite("ROLLBACK TO s1")
        .unwrap()
        .run_ignore_rows()
        .unwrap();
    assert!(!conn.snapshot_is_fresh(graph.id).unwrap());
    conn.prepare_sqlite("ROLLBACK")
        .unwrap()
        .run_ignore_rows()
        .unwrap();
}

#[test]
fn attach_host_persistent_and_ephemeral_on_sqlite_dialect() {
    let io: Arc<dyn IO> = Arc::new(MemoryIO::new());
    let db = Database::open(
        io,
        ":memory:",
        OpenOptions::new(Arc::new(SqliteDialect)).db_opts(DatabaseOpts::new()),
    )
    .unwrap();
    let raw_conn = db
        .connect(ConnectOpts::new(SessionRole::Superuser))
        .unwrap();

    // Plain SQLite tables with foreign keys.
    raw_conn
        .execute("CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT)")
        .unwrap();
    raw_conn
        .execute(
            "CREATE TABLE follows (\
                id INTEGER PRIMARY KEY, \
                follower_id INTEGER REFERENCES people(id), \
                followee_id INTEGER REFERENCES people(id)\
            )",
        )
        .unwrap();

    // 1. Zero-DDL ephemeral attach infers nodes + FK edges from turso_core::Schema.
    let ephemeral = GraphConnection::attach_ephemeral(raw_conn.clone(), "inferred").unwrap();
    assert_eq!(ephemeral.host_mode(), GraphHostMode::AttachEphemeral);
    let inferred = ephemeral.graphs().unwrap();
    assert_eq!(inferred.len(), 1);
    assert_eq!(inferred[0].name, "inferred");
    assert_eq!(inferred[0].node_sources().count(), 1);
    assert_eq!(inferred[0].relationship_sources().count(), 1);
    let rel = inferred[0].relationship_sources().next().unwrap();
    assert_eq!(rel.table_name, "follows");
    assert_eq!(rel.roles.len(), 2);

    // Zero __turso_internal_g_* tables exist on disk in ephemeral mode.
    let mut check = raw_conn
        .prepare("SELECT count(*) FROM sqlite_schema WHERE name LIKE '__turso_internal_g_%'")
        .unwrap();
    let count_rows = check.run_collect_rows().unwrap();
    assert_eq!(int_val(&count_rows[0][0]), 0);

    // Cypher functions work on the attached SqliteDialect connection.
    let mut fn_stmt = ephemeral
        .prepare_sqlite("SELECT duration_parse('P2DT3H'), cypher_add(20, 22), split('x:y', ':')")
        .unwrap();
    let fn_rows = fn_stmt.run_collect_rows().unwrap();
    assert_eq!(text_val(&fn_rows[0][0]), "P2DT3H");
    assert_eq!(int_val(&fn_rows[0][1]), 42);
    assert_eq!(text_val(&fn_rows[0][2]), r#"["x","y"]"#);

    // 2. Persistent attach bootstraps __turso_internal_g_* and adopts tables.
    let attached = GraphConnection::attach(raw_conn.clone()).unwrap();
    assert_eq!(attached.host_mode(), GraphHostMode::AttachPersistent);
    let reg = attached
        .register_graph(&GraphRegistration {
            name: "social".to_owned(),
            node_sources: vec![NodeSourceRegistration {
                name: "Person".to_owned(),
                table: "people".to_owned(),
                identity_column: "id".to_owned(),
            }],
            relationship_sources: vec![RelationshipSourceRegistration::binary(
                "FOLLOWS",
                "follows",
                "id",
                "follower_id",
                "followee_id",
                "Person",
                "Person",
            )],
        })
        .unwrap();
    assert_eq!(reg.sources.len(), 2);
    assert_eq!(reg.sources[0].kind, SourceKind::Node);
    assert_eq!(reg.sources[1].kind, SourceKind::Relationship);

    // Query turso_graphs and graph_expand in AttachHost mode.
    let mut g_stmt = attached
        .prepare_sqlite("SELECT graph_name, source_name FROM turso_graphs() ORDER BY source_name")
        .unwrap();
    let g_rows = g_stmt.run_collect_rows().unwrap();
    assert_eq!(g_rows.len(), 2);
    assert_eq!(text_val(&g_rows[0][1]), "FOLLOWS");
    assert_eq!(text_val(&g_rows[1][1]), "Person");

    attached
        .install_snapshot(reg.id, build_chain_csr())
        .unwrap();
    assert!(attached.snapshot_is_fresh(reg.id).unwrap());

    let mut exp_stmt = attached
        .prepare_sqlite(&format!(
            "SELECT end_node, hops FROM graph_expand({}, 1, 1, 1, 2, 0, 1, 2) ORDER BY hops",
            reg.id.get()
        ))
        .unwrap();
    let exp_rows = exp_stmt.run_collect_rows().unwrap();
    assert_eq!(exp_rows.len(), 2);
    assert_eq!(int_val(&exp_rows[0][0]), 2);
    assert_eq!(int_val(&exp_rows[1][0]), 3);

    // Local write invalidates AttachHost CSR snapshot via total_changes().
    raw_conn
        .execute("INSERT INTO people (id, name) VALUES (1, 'Alice')")
        .unwrap();
    assert!(!attached.snapshot_is_fresh(reg.id).unwrap());
}
