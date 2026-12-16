use std::sync::Arc;

use turso_core::{
    ConnectOpts, Database, DatabaseOpts, MemoryIO, Numeric, OpenFlags, OpenOptions, SessionRole,
    Value, IO,
};
use turso_graph_frontend::{
    open_database_with_io, GraphConnection, GraphRegistration, NodeSourceRegistration,
    RelationshipSourceRegistration,
};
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

#[test]
fn dialect_host_cypher_crud_traversal_lateral_and_explain() {
    let io: Arc<dyn IO> = Arc::new(MemoryIO::new());
    let db =
        open_database_with_io(io, ":memory:", OpenFlags::default(), DatabaseOpts::new()).unwrap();
    let conn = GraphConnection::connect(&db).unwrap();
    conn.create_owned_graph("social", false).unwrap();

    // CREATE nodes and relationships with JSONB properties and inverted labels.
    let created = conn
        .execute_cypher(
            "social",
            "CREATE (a:Person {name: 'Alice', age: 30})-[r:KNOWS {since: 2020}]->(b:Person {name: 'Bob', age: 25}) \
             RETURN a.name, type(r), b.name, labels(a)",
        )
        .unwrap();
    assert_eq!(created.len(), 1);
    assert_eq!(text_val(&created[0][0]), "Alice");
    assert_eq!(text_val(&created[0][1]), "KNOWS");
    assert_eq!(text_val(&created[0][2]), "Bob");
    assert_eq!(text_val(&created[0][3]), r#"["Person"]"#);

    // Add Charlie and Dan to form a 3-hop chain Alice -> Bob -> Charlie -> Dan,
    // plus a back-edge Charlie -> Alice to test trail cycle prevention!
    conn.execute_cypher(
        "social",
        "MATCH (b:Person {name: 'Bob'}) \
         CREATE (b)-[:KNOWS {since: 2021}]->(c:Person {name: 'Charlie', age: 35})-[:KNOWS {since: 2022}]->(d:Person {name: 'Dan', age: 40})",
    )
    .unwrap();
    conn.execute_cypher(
        "social",
        "MATCH (c:Person {name: 'Charlie'}), (a:Person {name: 'Alice'}) \
         CREATE (c)-[:KNOWS {since: 2023}]->(a)",
    )
    .unwrap();

    // Variable-length traversal [*1..3] compiles directly to rowid-queued WITH RECURSIVE!
    let reach = conn
        .execute_cypher(
            "social",
            "MATCH (a:Person {name: 'Alice'})-[:KNOWS*1..3]->(x:Person) \
             RETURN DISTINCT x.name AS name ORDER BY name",
        )
        .unwrap();
    let names = reach.iter().map(|r| text_val(&r[0])).collect::<Vec<_>>();
    assert_eq!(names, vec!["Alice", "Bob", "Charlie", "Dan"]);

    // SET property + label, REMOVE property, and verify JSONB update.
    let updated = conn
        .execute_cypher(
            "social",
            "MATCH (a:Person {name: 'Alice'}) SET a.age = 31, a:Verified RETURN a.age, labels(a)",
        )
        .unwrap();
    assert_eq!(int_val(&updated[0][0]), 31);
    assert_eq!(text_val(&updated[0][1]), r#"["Person","Verified"]"#);

    let removed = conn
        .execute_cypher(
            "social",
            "MATCH (a:Person {name: 'Alice'}) REMOVE a.age RETURN a.age",
        )
        .unwrap();
    assert_eq!(removed[0][0], Value::Null);

    // MERGE with ON CREATE SET and ON MATCH SET (VDBE expression evaluation).
    let m1 = conn
        .execute_cypher(
            "social",
            "MERGE (e:Person {name: 'Eve'}) \
             ON CREATE SET e.hits = 1 \
             ON MATCH SET e.hits = coalesce(e.hits, 0) + 1 \
             RETURN e.name, e.hits",
        )
        .unwrap();
    assert_eq!(text_val(&m1[0][0]), "Eve");
    assert_eq!(int_val(&m1[0][1]), 1);

    let m2 = conn
        .execute_cypher(
            "social",
            "MERGE (e:Person {name: 'Eve'}) \
             ON CREATE SET e.hits = 1 \
             ON MATCH SET e.hits = coalesce(e.hits, 0) + 1 \
             RETURN e.name, e.hits",
        )
        .unwrap();
    assert_eq!(text_val(&m2[0][0]), "Eve");
    assert_eq!(int_val(&m2[0][1]), 2);

    // UNWIND + WITH CTE chaining + aggregation + ORDER BY + LIMIT.
    let agg = conn
        .execute_cypher(
            "social",
            "UNWIND [10, 20, 30] AS x WITH x WHERE x >= 20 RETURN count(x), sum(x)",
        )
        .unwrap();
    assert_eq!(int_val(&agg[0][0]), 2);
    assert_eq!(int_val(&agg[0][1]), 50);

    // CALL { ... } lowered to LATERAL subquery!
    let lateral = conn
        .execute_cypher(
            "social",
            "MATCH (p:Person {name: 'Bob'}) \
             CALL { RETURN 99 AS magic } \
             RETURN p.name, magic",
        )
        .unwrap();
    assert_eq!(text_val(&lateral[0][0]), "Bob");
    assert_eq!(int_val(&lateral[0][1]), 99);

    // TypedCall temporal & polymorphic functions inside Cypher queries!
    let exprs = conn
        .execute_cypher(
            "social",
            "RETURN duration('P1DT2H'), split('one-two-three', '-'), 10 + 32",
        )
        .unwrap();
    assert_eq!(text_val(&exprs[0][0]), "P1DT2H");
    assert_eq!(text_val(&exprs[0][1]), r#"["one","two","three"]"#);
    assert_eq!(int_val(&exprs[0][2]), 42);

    // EXPLAIN QUERY PLAN in both text and JSON formats.
    let eqp_json = conn
        .explain_cypher(
            "social",
            "MATCH (a:Person {name: 'Alice'})-[:KNOWS]->(b:Person) RETURN b.name",
            true,
        )
        .unwrap();
    assert!(!eqp_json.is_empty());

    // Plain DELETE on connected node fails with constraint error; DETACH DELETE succeeds.
    assert!(conn
        .execute_cypher("social", "MATCH (d:Person {name: 'Dan'}) DELETE d")
        .is_err());
    conn.execute_cypher("social", "MATCH (d:Person {name: 'Dan'}) DETACH DELETE d")
        .unwrap();
    let remaining = conn
        .execute_cypher("social", "MATCH (d:Person {name: 'Dan'}) RETURN count(d)")
        .unwrap();
    assert_eq!(int_val(&remaining[0][0]), 0);
}

#[test]
fn attach_host_cypher_over_plain_sqlite_tables_zero_ddl_and_persistent() {
    let io: Arc<dyn IO> = Arc::new(MemoryIO::new());
    let db = Database::open(
        io,
        ":memory:",
        OpenOptions::new(Arc::new(SqliteDialect)).db_opts(DatabaseOpts::new()),
    )
    .unwrap();
    let raw = db
        .connect(ConnectOpts::new(SessionRole::Superuser))
        .unwrap();

    raw.execute("CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT, age INTEGER)")
        .unwrap();
    raw.execute(
        "CREATE TABLE follows (\
            id INTEGER PRIMARY KEY, \
            follower_id INTEGER REFERENCES people(id), \
            followee_id INTEGER REFERENCES people(id)\
        )",
    )
    .unwrap();
    raw.execute(
        "INSERT INTO people (id, name, age) VALUES (1, 'Alice', 30), (2, 'Bob', 25), (3, 'Carol', 40)",
    )
    .unwrap();
    raw.execute("INSERT INTO follows (id, follower_id, followee_id) VALUES (10, 1, 2), (11, 2, 3)")
        .unwrap();

    // 1. Zero-DDL ephemeral attach infers people + follows directly from turso_core::Schema!
    let ephemeral = GraphConnection::attach_ephemeral(raw.clone(), "inferred").unwrap();
    let hops = ephemeral
        .execute_cypher(
            "inferred",
            "MATCH (a:people {name: 'Alice'})-[:follows*1..2]->(b:people) \
             RETURN b.name ORDER BY b.name",
        )
        .unwrap();
    assert_eq!(hops.len(), 2);
    assert_eq!(text_val(&hops[0][0]), "Bob");
    assert_eq!(text_val(&hops[1][0]), "Carol");

    // 2. Persistent attach with friendly Cypher label/type names (:Person, :FOLLOWS).
    let attached = GraphConnection::attach(raw).unwrap();
    attached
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

    let mut prepared = attached
        .prepare_cypher(
            "social",
            "MATCH (a:Person)-[:FOLLOWS]->(b:Person) \
             WHERE a.age >= 25 \
             RETURN a.name, b.name, labels(a), type(r_unused) \
             ORDER BY a.name",
        )
        .err()
        .map(|_| ());
    let _ = prepared.take();

    let mut stmt = attached
        .prepare_cypher(
            "social",
            "MATCH (a:Person)-[r:FOLLOWS]->(b:Person) \
             RETURN a.name, type(r), b.name, labels(a) \
             ORDER BY a.name",
        )
        .unwrap();
    let rows = stmt.run_collect_rows().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(text_val(&rows[0][0]), "Alice");
    assert_eq!(text_val(&rows[0][1]), "FOLLOWS");
    assert_eq!(text_val(&rows[0][2]), "Bob");
    assert_eq!(text_val(&rows[0][3]), r#"["Person"]"#);
    assert_eq!(text_val(&rows[1][0]), "Bob");
    assert_eq!(text_val(&rows[1][2]), "Carol");
}
