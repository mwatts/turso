use std::sync::Arc;

use turso_core::{DatabaseOpts, MemoryIO, Numeric, OpenFlags, Value};
use turso_graph_frontend::{
    open_database_with_io, strip_explain_prefix, GraphConnection, Parameters, DEFAULT_END_ROLE_ID,
    DEFAULT_START_ROLE_ID,
};
use turso_graph_ir::{NodeId, RoleId};
use turso_graph_runtime::{
    shortest_path, BuildLimits, NeverCancelled, ShortestPathRequest, TraversalLimits,
};

fn open_mem_graph() -> (Arc<turso_core::Database>, GraphConnection) {
    let io: Arc<dyn turso_core::IO> = Arc::new(MemoryIO::new());
    let db = open_database_with_io(io, ":memory:", OpenFlags::default(), DatabaseOpts::new())
        .expect("open graph db");
    let conn = GraphConnection::connect(&db).expect("connect graph");
    (db, conn)
}

#[test]
fn parameterized_queries_expressions_subqueries_and_entity_preserving_with() {
    let (_db, conn) = open_mem_graph();
    conn.create_owned_graph("g", false).expect("create graph");

    // 1. Parameterized UNWIND + CREATE and FOREACH mutations.
    let params = Parameters::new()
        .with("names", Value::build_text(r#"["Ada","Grace","Linus"]"#))
        .with("base_age", Value::from_i64(30));
    let created = conn
        .execute_cypher_with_params(
            "g",
            "UNWIND $names AS nm \
             CREATE (p:Person {name: nm, age: $base_age}) \
             RETURN p.name ORDER BY p.name",
            &params,
        )
        .expect("unwind create");
    assert_eq!(created.len(), 3);
    assert_eq!(created[0][0], Value::build_text("Ada"));
    assert_eq!(created[1][0], Value::build_text("Grace"));
    assert_eq!(created[2][0], Value::build_text("Linus"));

    // Update ages via FOREACH + parameterized MATCH.
    conn.execute_cypher(
        "g",
        "MATCH (a:Person {name: 'Ada'}), (g:Person {name: 'Grace'}), (l:Person {name: 'Linus'}) \
         SET a.age = 36, g.age = 42, l.age = 28 \
         CREATE (a)-[:KNOWS]->(g)-[:KNOWS]->(l)",
    )
    .expect("wire edges");

    conn.execute_cypher(
        "g",
        "FOREACH (tag IN ['rust', 'sql'] | CREATE (:Tag {name: tag}))",
    )
    .expect("foreach create");

    let tag_rows = conn
        .execute_cypher("g", "MATCH (t:Tag) RETURN t.name ORDER BY t.name")
        .expect("read tags");
    assert_eq!(
        tag_rows,
        vec![
            vec![Value::build_text("rust")],
            vec![Value::build_text("sql")],
        ]
    );

    // 2. Entity-preserving WITH + correlated EXISTS {} and COUNT {} + 0-hop [*0..2].
    let with_params = Parameters::new().with("min_age", Value::from_i64(30));
    let rows = conn
        .execute_cypher_with_params(
            "g",
            "MATCH (p:Person) \
             WITH p \
             WHERE p.age >= $min_age AND EXISTS { (p)-[:KNOWS]->() } \
             RETURN p.name, labels(p), COUNT { (p)-[:KNOWS]->() } AS out_deg \
             ORDER BY p.name",
            &with_params,
        )
        .expect("with + exists + count");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0][0], Value::build_text("Ada"));
    assert_eq!(rows[0][1], Value::build_text(r#"["Person"]"#));
    assert_eq!(rows[0][2], Value::from_i64(1));
    assert_eq!(rows[1][0], Value::build_text("Grace"));

    // 0-hop variable-length pattern from Ada includes Ada itself.
    let zero_hop = conn
        .execute_cypher(
            "g",
            "MATCH (a:Person {name: 'Ada'})-[:KNOWS*0..2]->(b:Person) \
             RETURN b.name ORDER BY b.name",
        )
        .expect("0-hop vlp");
    assert_eq!(
        zero_hop,
        vec![
            vec![Value::build_text("Ada")],
            vec![Value::build_text("Grace")],
            vec![Value::build_text("Linus")],
        ]
    );

    // 3. List comprehension, slice, negative indexing, map indexing, reduce,
    // nested quantifiers, range, reverse, tail, keys, toBoolean, startNode/endNode.
    let expr_rows = conn
        .execute_cypher(
            "g",
            "RETURN \
                [x IN range(1, 5) WHERE x % 2 = 1 | x * 10], \
                [10, 20, 30, 40][1..3], \
                [10, 20, 30][-1], \
                {k: 99}['k'], \
                reduce(acc = 0, x IN [1, 2, 3, 4] | acc + x), \
                all(x IN [2, 4] WHERE any(y IN [1, 2, 4] WHERE x = y)), \
                reverse([1, 2, 3]), \
                tail([7, 8, 9]), \
                toBoolean('true')",
        )
        .expect("expression suite");
    assert_eq!(expr_rows.len(), 1);
    assert_eq!(expr_rows[0][0], Value::build_text("[10,30,50]"));
    assert_eq!(expr_rows[0][1], Value::build_text("[20,30]"));
    assert_eq!(expr_rows[0][2], Value::from_i64(30));
    assert_eq!(expr_rows[0][3], Value::from_i64(99));
    assert_eq!(expr_rows[0][4], Value::from_i64(10));
    assert_eq!(expr_rows[0][5], Value::from_i64(1));
    assert_eq!(expr_rows[0][6], Value::build_text("[3,2,1]"));
    assert_eq!(expr_rows[0][7], Value::build_text("[8,9]"));
    assert_eq!(expr_rows[0][8], Value::from_i64(1));

    // startNode / endNode / keys on owned entities.
    let edge_meta = conn
        .execute_cypher(
            "g",
            "MATCH (a:Person {name: 'Ada'})-[r:KNOWS]->(b:Person) \
             RETURN startNode(r) = id(a), endNode(r) = id(b), size(keys(a))",
        )
        .expect("edge meta");
    assert_eq!(edge_meta[0][0], Value::from_i64(1));
    assert_eq!(edge_meta[0][1], Value::from_i64(1));
    assert_eq!(edge_meta[0][2], Value::from_i64(2));

    assert_eq!(
        strip_explain_prefix("  EXPLAIN QUERY PLAN MATCH (n) RETURN n"),
        (true, "MATCH (n) RETURN n")
    );
    assert_eq!(
        strip_explain_prefix("MATCH (n) RETURN n"),
        (false, "MATCH (n) RETURN n")
    );
}

#[test]
fn create_graph_ddl_nary_roles_and_owned_roles() {
    let (_db, conn) = open_mem_graph();

    // 1. CREATE GRAPH DDL with inline and MANY roles.
    let ddl = "\
        CREATE GRAPH medieval \
            NODE Person (id INTEGER, name TEXT) \
            NODE Folio (id INTEGER, title TEXT) \
            RELATION Transcription (id INTEGER, year INTEGER) \
                ROLE scribe -> Person \
                ROLE folio -> Folio \
                ROLE witness -> Person MANY";
    let registered = conn.execute_graph_ddl(ddl).expect("execute CREATE GRAPH");
    assert_eq!(registered.name, "medieval");

    let sql_setup = [
        "INSERT INTO person (id, name) VALUES (1, 'Chaucer'), (2, 'Clerk'), (3, 'Prior')",
        "INSERT INTO folio (id, title) VALUES (10, 'Ellesmere')",
        "INSERT INTO transcription (id, scribe_id, folio_id, year) VALUES (100, 1, 10, 1405)",
        "INSERT INTO transcription_witness (rel_id, node_id) VALUES (100, 2), (100, 3)",
    ];
    for sql in sql_setup {
        conn.prepare_sqlite(sql)
            .expect("prepare setup")
            .run_ignore_rows()
            .expect("run setup");
    }

    let rows = conn
        .execute_cypher(
            "medieval",
            "MATCH [t:Transcription {year: 1405}](scribe: s, folio: f, witness: w) \
             RETURN s.name, f.title, w.name ORDER BY w.name",
        )
        .expect("n-ary adopted role match");
    assert_eq!(
        rows,
        vec![
            vec![
                Value::build_text("Chaucer"),
                Value::build_text("Ellesmere"),
                Value::build_text("Clerk"),
            ],
            vec![
                Value::build_text("Chaucer"),
                Value::build_text("Ellesmere"),
                Value::build_text("Prior"),
            ],
        ]
    );

    // 2. Owned graph n-ary RolePattern CREATE, MATCH, and SET [x](role: ...).
    conn.create_owned_graph("owned_nary", true)
        .expect("create owned n-ary graph");
    conn.execute_cypher(
        "owned_nary",
        "CREATE (p1:Person {name: 'Alice'}), (p2:Person {name: 'Bob'}), (doc:Doc {title: 'Spec'}) \
         CREATE [rev:Review {score: 5}](author: p1, reviewer: p2, doc: doc)",
    )
    .expect("create owned n-ary role relation");

    let owned_rows = conn
        .execute_cypher(
            "owned_nary",
            "MATCH [rev:Review](author: a, reviewer: r, doc: d) \
             RETURN a.name, r.name, d.title, rev.score",
        )
        .expect("match owned n-ary role relation");
    assert_eq!(
        owned_rows,
        vec![vec![
            Value::build_text("Alice"),
            Value::build_text("Bob"),
            Value::build_text("Spec"),
            Value::from_i64(5),
        ]]
    );
}

#[test]
fn csr_snapshot_builder_powers_graph_expand_and_shortest_path() {
    let (_db, conn) = open_mem_graph();
    let g = conn.create_owned_graph("net", false).expect("create net");
    let created = conn
        .execute_cypher(
            "net",
            "CREATE (a:Node {name: 'A'})-[:LINK]->(b:Node {name: 'B'})-[:LINK]->(c:Node {name: 'C'}) \
             RETURN id(a), id(b), id(c)",
        )
        .expect("create chain");
    let Value::Numeric(Numeric::Integer(id_a)) = created[0][0] else {
        panic!("expected int id_a");
    };
    let Value::Numeric(Numeric::Integer(id_c)) = created[0][2] else {
        panic!("expected int id_c");
    };

    let (csr, rel_types) = conn
        .build_snapshot("net", BuildLimits::default())
        .expect("build CSR snapshot");
    let link_tid = *rel_types.get("LINK").expect("LINK rel type id");
    assert!(conn.snapshot_is_fresh(g.id).expect("fresh snapshot"));

    // Run shortest_path via turso_graph_runtime directly on the built CSR.
    let start_role = RoleId::new(DEFAULT_START_ROLE_ID).expect("start role");
    let end_role = RoleId::new(DEFAULT_END_ROLE_ID).expect("end role");
    let sp = shortest_path(
        &csr,
        &ShortestPathRequest {
            source: NodeId::new(id_a as u64).expect("a"),
            target: NodeId::new(id_c as u64).expect("c"),
            from_role: start_role,
            to_role: end_role,
            symmetric: false,
            relationship_types: vec![link_tid],
            max_hops: 4,
        },
        TraversalLimits::default(),
        &NeverCancelled,
    )
    .expect("shortest path")
    .expect("path exists");
    assert_eq!(sp.nodes.len(), 3);
    assert_eq!(sp.nodes[0].get(), id_a as u64);
    assert_eq!(sp.nodes[2].get(), id_c as u64);

    // Query the same installed CSR snapshot through `graph_expand` TVF!
    let expand_sql = format!(
        "SELECT end_node, hops FROM graph_expand({}, {}, {}, {}, {}, 0, 1, 3) ORDER BY hops",
        g.id.get(),
        id_a,
        link_tid.get(),
        DEFAULT_START_ROLE_ID,
        DEFAULT_END_ROLE_ID,
    );
    let rows = conn
        .prepare_sqlite(&expand_sql)
        .expect("prepare graph_expand")
        .run_collect_rows()
        .expect("run graph_expand");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0][1], Value::from_i64(1));
    assert_eq!(rows[1][0], Value::from_i64(id_c));
    assert_eq!(rows[1][1], Value::from_i64(2));

    // Also add a parallel 2-hop route A -> D -> C and verify Cypher
    // `MATCH p = shortestPath(...)` and `allShortestPaths(...)` auto-refresh
    // the CSR snapshot and return the shortest hop count and both shortest routes.
    conn.execute_cypher(
        "net",
        "MATCH (a:Node {name: 'A'}), (c:Node {name: 'C'}) \
         CREATE (a)-[:LINK]->(:Node {name: 'D'})-[:LINK]->(c)",
    )
    .expect("create parallel route");

    let sp_rows = conn
        .execute_cypher(
            "net",
            "MATCH p = shortestPath((a:Node {name: 'A'})-[:LINK*]->(c:Node {name: 'C'})) \
             RETURN length(p)",
        )
        .expect("cypher shortestPath");
    assert_eq!(sp_rows, vec![vec![Value::from_i64(2)]]);

    let all_rows = conn
        .execute_cypher(
            "net",
            "MATCH p = allShortestPaths((a:Node {name: 'A'})-[:LINK*]->(c:Node {name: 'C'})) \
             RETURN length(p)",
        )
        .expect("cypher allShortestPaths");
    assert_eq!(
        all_rows,
        vec![vec![Value::from_i64(2)], vec![Value::from_i64(2)]]
    );
}
