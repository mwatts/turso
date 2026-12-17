use std::collections::HashMap;
use std::sync::Arc;

use turso_core::{DatabaseOpts, MemoryIO, OpenFlags, Value};
use turso_graph_frontend::{
    open_database_with_io, GraphConnection, GraphConstraint, SemanticOverlay,
    STATUS_CONSTRAINT_VIOLATION,
};

fn open_mem_graph(with_index_method: bool) -> (Arc<turso_core::Database>, GraphConnection) {
    let io: Arc<dyn turso_core::IO> = Arc::new(MemoryIO::new());
    let mut opts = DatabaseOpts::new();
    if with_index_method {
        opts = opts.with_index_method(true);
    }
    let db =
        open_database_with_io(io, ":memory:", OpenFlags::default(), opts).expect("open graph db");
    let conn = GraphConnection::connect(&db).expect("connect graph");
    (db, conn)
}

#[test]
fn sql_backed_constraints_and_semantic_overlay() {
    let (_db, conn) = open_mem_graph(false);
    conn.create_owned_graph("hr", true).expect("create hr");

    // 1. Register SQL-backed partial UNIQUE expression index on Person.email,
    // required property Person.name, value domain Person.age, and role
    // cardinality on Review.reviewer.
    let uniq = conn
        .add_constraint(
            "hr",
            GraphConstraint::NodePropertyUnique {
                name: "person_email_unique".to_owned(),
                label: Some("Person".to_owned()),
                properties: vec!["email".to_owned()],
            },
        )
        .expect("add unique constraint");
    assert!(uniq.sql_index_name.is_some());

    conn.add_constraint(
        "hr",
        GraphConstraint::NodePropertyRequired {
            name: "person_name_required".to_owned(),
            label: "Person".to_owned(),
            property: "name".to_owned(),
        },
    )
    .expect("add required constraint");

    conn.add_constraint(
        "hr",
        GraphConstraint::NodePropertyValue {
            name: "person_age_range".to_owned(),
            label: "Person".to_owned(),
            property: "age".to_owned(),
            sql_predicate: "val >= 0 AND val <= 150".to_owned(),
        },
    )
    .expect("add value constraint");

    conn.add_constraint(
        "hr",
        GraphConstraint::RoleCardinality {
            name: "review_one_reviewer".to_owned(),
            relation_type: "Review".to_owned(),
            role_name: "reviewer".to_owned(),
            min: 1,
            max: Some(1),
        },
    )
    .expect("add role cardinality constraint");

    assert_eq!(conn.constraints("hr").expect("list constraints").len(), 4);

    // Valid insert succeeds.
    conn.execute_cypher(
        "hr",
        "CREATE (:Person {name: 'Ada', email: 'ada@example.org', age: 36})",
    )
    .expect("valid person");

    // Duplicate email rejected by native SQL UNIQUE index.
    let dup_err = conn
        .execute_cypher(
            "hr",
            "CREATE (:Person {name: 'Ada2', email: 'ada@example.org', age: 25})",
        )
        .expect_err("duplicate email must fail");
    assert_eq!(dup_err.code(), STATUS_CONSTRAINT_VIOLATION);

    // Missing required name rejected & rolled back atomically.
    let req_err = conn
        .execute_cypher(
            "hr",
            "CREATE (:Person {email: 'noname@example.org', age: 22})",
        )
        .expect_err("missing required name must fail");
    assert_eq!(req_err.code(), STATUS_CONSTRAINT_VIOLATION);

    // Out-of-range age rejected & rolled back atomically.
    let val_err = conn
        .execute_cypher(
            "hr",
            "CREATE (:Person {name: 'Old', email: 'old@example.org', age: 999})",
        )
        .expect_err("age > 150 must fail");
    assert_eq!(val_err.code(), STATUS_CONSTRAINT_VIOLATION);

    // Confirm only Ada exists (all failed writes rolled back cleanly).
    let count = conn
        .execute_cypher("hr", "MATCH (p:Person) RETURN count(p)")
        .expect("count persons");
    assert_eq!(count, vec![vec![Value::from_i64(1)]]);

    // Role cardinality enforced on n-ary Review creation (missing reviewer fails).
    let role_err = conn
        .execute_cypher(
            "hr",
            "MATCH (a:Person {name: 'Ada'}) CREATE [r:Review](author: a)",
        )
        .expect_err("review without reviewer must violate role cardinality");
    assert_eq!(role_err.code(), STATUS_CONSTRAINT_VIOLATION);

    // Dropping unique constraint removes the SQL index and permits reuse.
    assert!(conn
        .drop_constraint("hr", "person_email_unique")
        .expect("drop unique"));
    conn.execute_cypher(
        "hr",
        "CREATE (:Person {name: 'Ada2', email: 'ada@example.org', age: 25})",
    )
    .expect("insert after dropping unique constraint");

    // Semantic overlay persists in __turso_internal_g_ext and expands subtypes.
    let mut supertypes = HashMap::new();
    supertypes.insert("Engineer".to_owned(), vec!["Person".to_owned()]);
    supertypes.insert("StaffEngineer".to_owned(), vec!["Engineer".to_owned()]);
    let overlay = SemanticOverlay {
        label_supertypes: supertypes,
        property_types: HashMap::new(),
    };
    conn.set_semantic_overlay("hr", &overlay)
        .expect("set overlay");
    let loaded = conn
        .semantic_overlay("hr")
        .expect("get overlay")
        .expect("overlay present");
    assert_eq!(
        loaded.expand_subtypes("Person"),
        vec![
            "Engineer".to_owned(),
            "Person".to_owned(),
            "StaffEngineer".to_owned()
        ]
    );
}

#[cfg(feature = "fts")]
#[test]
fn fts_v2_json_field_indexing_on_owned_and_adopted_graphs() {
    use turso_graph_frontend::FtsIndexSpec;

    let (_db, conn) = open_mem_graph(true);
    conn.create_owned_graph("kb", false).expect("create kb");

    conn.execute_cypher(
        "kb",
        "CREATE (:Doc {code: 'DOC-1', summary: 'Rust storage engine notes', tag: 'core'}), \
                (:Doc {code: 'DOC-2', summary: 'Cypher query compiler guide', tag: 'graph'})",
    )
    .expect("seed docs");

    let reg = conn
        .create_fts_index(
            "kb",
            FtsIndexSpec {
                name: "doc_props".to_owned(),
                label: Some("Doc".to_owned()),
                columns: vec!["props".to_owned()],
                json_fields: vec!["props".to_owned()],
                tokenizer: None,
                json_tokenizer: Some("raw".to_owned()),
            },
        )
        .expect("create owned FTS index");
    assert!(reg.managed_companion);

    let hits = conn
        .search_fts("kb", "doc_props", "props.code:DOC-1", Some(10))
        .expect("search DOC-1");
    assert_eq!(hits.len(), 1);

    // Subsequent Cypher mutation automatically syncs the FTS companion index.
    conn.execute_cypher(
        "kb",
        "CREATE (:Doc {code: 'DOC-3', summary: 'Tantivy JSON index', tag: 'fts'})",
    )
    .expect("insert DOC-3");
    let hits3 = conn
        .search_fts("kb", "doc_props", "props.code:DOC-3", Some(10))
        .expect("search DOC-3");
    assert_eq!(hits3.len(), 1);

    // Drop FTS index cleanly.
    assert!(conn
        .drop_fts_index("kb", "doc_props")
        .expect("drop fts index"));
    assert!(conn.fts_indexes("kb").expect("list fts").is_empty());

    // Adopted SQLite table FTS index directly on user table (no companion table).
    let ddl = "CREATE GRAPH articles NODE Article (id INTEGER, title TEXT, meta TEXT)";
    conn.execute_graph_ddl(ddl).expect("create articles graph");
    conn.prepare_sqlite(
        "INSERT INTO article (id, title, meta) VALUES \
         (1, 'Turso FTS release', '{\"author\":\"PERSON-1\"}'), \
         (2, 'SQLite planner guide', '{\"author\":\"PERSON-2\"}')",
    )
    .expect("prepare insert")
    .run_ignore_rows()
    .expect("insert articles");

    let adopted_fts = conn
        .create_fts_index(
            "articles",
            FtsIndexSpec {
                name: "article_search".to_owned(),
                label: Some("Article".to_owned()),
                columns: vec!["title".to_owned(), "meta".to_owned()],
                json_fields: vec!["meta".to_owned()],
                tokenizer: None,
                json_tokenizer: Some("raw".to_owned()),
            },
        )
        .expect("create adopted FTS index");
    assert!(!adopted_fts.managed_companion);

    let adopted_hits = conn
        .search_fts(
            "articles",
            "article_search",
            "title:release AND meta.author:PERSON-1",
            Some(5),
        )
        .expect("search adopted FTS");
    assert_eq!(adopted_hits.len(), 1);
    assert_eq!(adopted_hits[0].id, 1);
}

#[test]
fn vector_operators_and_functions_wired_to_core_vector() {
    let (_db, conn) = open_mem_graph(false);
    conn.create_owned_graph("vec", true)
        .expect("create vec graph");
    conn.execute_cypher(
        "vec",
        "CREATE (:Item {name: 'a', emb: [1.0, 0.0, 0.0]}), \
                (:Item {name: 'b', emb: [0.0, 1.0, 0.0]}), \
                (:Item {name: 'c', emb: [0.9, 0.1, 0.0]})",
    )
    .expect("seed items");

    let ranked = conn
        .execute_cypher(
            "vec",
            "MATCH (i:Item) RETURN i.name ORDER BY i.emb::vector(3) <=> [1.0, 0.0, 0.0]::vector(3) ASC",
        )
        .expect("rank by cosine distance");
    let names: Vec<String> = ranked
        .iter()
        .map(|r| match &r[0] {
            turso_core::Value::Text(s) => s.as_str().to_owned(),
            other => panic!("expected text, got {other:?}"),
        })
        .collect();
    assert_eq!(names, vec!["a", "c", "b"]);

    let scalars = conn
        .execute_cypher(
            "vec",
            "RETURN vector_similarity([1.0, 0.0], [1.0, 0.0]), \
                    vector_distance([0.0, 0.0], [3.0, 4.0]), \
                    vector_dot([2.0, 3.0], [4.0, 5.0]), \
                    [1, 2, 3]::vector <#> [1, 2, 4]::vector, \
                    vector_dims('[1,2,3]'), \
                    subvector('[1,2,3,4,5,6]', 2, 4), \
                    l1_distance('[1,2,3]', '[1,2,4]')",
        )
        .expect("eval scalar vector functions");
    assert_eq!(scalars.len(), 1);
    let row = &scalars[0];
    let as_f64 = |v: &turso_core::Value| match v {
        turso_core::Value::Numeric(turso_core::Numeric::Float(f)) => f64::from(*f),
        turso_core::Value::Numeric(turso_core::Numeric::Integer(i)) => *i as f64,
        other => panic!("expected numeric, got {other:?}"),
    };
    assert!((as_f64(&row[0]) - 1.0).abs() < 1e-5);
    assert!((as_f64(&row[1]) - 5.0).abs() < 1e-4);
    assert!((as_f64(&row[2]) - 23.0).abs() < 1e-4);
    assert!((as_f64(&row[3]) - (-17.0)).abs() < 1e-4);
    assert_eq!(row[4], turso_core::Value::from_i64(3));
    assert_eq!(row[5], turso_core::Value::build_text("[2,3,4,5]"));
    assert!((as_f64(&row[6]) - 1.0).abs() < 1e-5);

    let elemwise = conn
        .execute_cypher(
            "vec",
            "RETURN vector_extract([1, 2, 3]::vector + [4, 5, 6]::vector), \
                    vector_extract([4, 5, 6]::vector - [1, 2, 3]::vector), \
                    vector_extract([1, 2, 3]::vector * [2, 3, 4]::vector)",
        )
        .expect("element-wise vector arithmetic");
    assert_eq!(elemwise[0][0], turso_core::Value::build_text("[5,7,9]"));
    assert_eq!(elemwise[0][1], turso_core::Value::build_text("[3,3,3]"));
    assert_eq!(elemwise[0][2], turso_core::Value::build_text("[2,6,12]"));
}
