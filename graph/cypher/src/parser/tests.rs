use super::*;
use crate::{
    BinaryOperator, Clause, Direction, Expression, Literal, Pattern, PatternElement,
    ProjectionItem, RelationshipPattern, RelationshipRange, RemoveItem, SetItem,
};

fn text_literal(literal: &str) -> String {
    let query = parse(&format!("RETURN {literal} AS v")).expect("query should parse");
    let Clause::Return(clause) = &query.clauses[0].value else {
        panic!("expected RETURN")
    };
    let ProjectionItem::Expression { expression, .. } = &clause.items[0] else {
        panic!("expected expression item")
    };
    let Expression::Literal(Literal::Text(text)) = &expression.value else {
        panic!("expected text literal, got {:?}", expression.value)
    };
    text.clone()
}

/// String literals must interpret every escape the grammar accepts;
/// unescaping only quotes would leak raw backslash sequences into values.
#[test]
fn decodes_string_escape_sequences() {
    assert_eq!(text_literal(r"'line1\nline2'"), "line1\nline2");
    assert_eq!(text_literal(r"'tab\there'"), "tab\there");
    assert_eq!(text_literal(r"'a\\b'"), "a\\b");
    assert_eq!(text_literal(r"'quote\'inner'"), "quote'inner");
    assert_eq!(text_literal("'doubled''inner'"), "doubled'inner");
    assert_eq!(text_literal(r#"'say \"hi\"'"#), "say \"hi\"");
    assert_eq!(text_literal(r"'déjà'"), "déjà");
    assert_eq!(text_literal(r"'d\u00e9j\u00e0'"), "déjà");
}

#[test]
fn rejects_invalid_string_escapes() {
    parse(r"RETURN 'bad\q' AS v").expect_err("unsupported escape must fail");
    parse(r"RETURN 'bad\uZZZZ' AS v").expect_err("invalid unicode escape must fail");
}

/// `^` is right-associative in Cypher and mathematics:
/// `2^3^2 = 2^(3^2) = 512`, not `(2^3)^2 = 64`.
#[test]
fn power_operator_is_left_associative() {
    // Per openCypher 9 TCK (`Precedence2.feature`): `2 ^ 3 ^ 2` parses as `(2 ^ 3) ^ 2`.
    let query = parse("RETURN 2^3^2 AS v").expect("query should parse");
    let Clause::Return(clause) = &query.clauses[0].value else {
        panic!("expected RETURN")
    };
    let ProjectionItem::Expression { expression, .. } = &clause.items[0] else {
        panic!("expected expression item")
    };
    let Expression::Binary {
        left,
        operator: BinaryOperator::Power,
        right,
    } = &expression.value
    else {
        panic!("expected power expression, got {:?}", expression.value)
    };
    assert!(matches!(
        left.value,
        Expression::Binary {
            operator: BinaryOperator::Power,
            ..
        }
    ));
    assert!(matches!(
        right.value,
        Expression::Literal(Literal::Integer(2))
    ));
}

#[test]
fn parses_agtype_concatenation_as_left_associative() {
    let query = parse("RETURN true || false || {a: 'string'}").expect("query should parse");
    let Clause::Return(clause) = &query.clauses[0].value else {
        panic!("expected RETURN")
    };
    let ProjectionItem::Expression { expression, .. } = &clause.items[0] else {
        panic!("expected expression item")
    };
    let Expression::Binary {
        left,
        operator: BinaryOperator::Concat,
        right,
    } = &expression.value
    else {
        panic!("expected outer concatenation, got {:?}", expression.value)
    };
    assert!(matches!(right.value, Expression::Map(_)));
    assert!(matches!(
        left.value,
        Expression::Binary {
            operator: BinaryOperator::Concat,
            ..
        }
    ));
}

fn relationship(query: &str) -> RelationshipPattern {
    let query = parse(query).expect("query should parse");
    let Clause::Match(clause) = &query.clauses[0].value else {
        panic!("expected MATCH")
    };
    let PatternElement::Path(path) = &clause.paths.elements[0] else {
        panic!("expected a path pattern")
    };
    path.steps[0].0.clone()
}

/// Reaches the `Pattern` of a MATCH clause's pattern, for tests that
/// assert on `PatternElement` shape directly.
fn pattern_of(query: &Query) -> &Pattern {
    let Clause::Match(clause) = &query.clauses[0].value else {
        panic!("expected MATCH")
    };
    &clause.paths
}

#[test]
fn preserves_fixed_directions_and_bounded_range() {
    let relationship = relationship("MATCH (a:Person)-[r:KNOWS*2..5]->(b) RETURN a");
    assert_eq!(relationship.direction, Direction::Outgoing);
    assert_eq!(
        relationship.range.expect("range").value,
        RelationshipRange {
            min: Some(2),
            max: Some(5)
        }
    );
}

#[test]
fn distinguishes_exact_and_open_ranges() {
    let exact = relationship("MATCH (a)-[:KNOWS*3]->(b) RETURN b")
        .range
        .expect("range")
        .value;
    let upper = relationship("MATCH (a)-[:KNOWS*..5]->(b) RETURN b")
        .range
        .expect("range")
        .value;
    let lower = relationship("MATCH (a)-[:KNOWS*2..]->(b) RETURN b")
        .range
        .expect("range")
        .value;
    assert_eq!(
        exact,
        RelationshipRange {
            min: Some(3),
            max: Some(3)
        }
    );
    assert_eq!(
        upper,
        RelationshipRange {
            min: None,
            max: Some(5)
        }
    );
    assert_eq!(
        lower,
        RelationshipRange {
            min: Some(2),
            max: None
        }
    );
}

#[test]
fn parses_with_scope_property_parameter_and_predicate() {
    let query = parse(
        "MATCH (p:Person {id: $id}) WITH p AS person WHERE person.age >= 18 RETURN person.name",
    )
    .expect("query");
    assert_eq!(query.clauses.len(), 3);
    assert!(matches!(query.clauses[1].value, Clause::With(_)));
    assert!(matches!(query.clauses[2].value, Clause::Return(_)));
}

#[test]
fn parses_unwind_list_ordering_and_pagination() {
    let query =
        parse("UNWIND [1, 2, 3] AS x RETURN x ORDER BY x DESC SKIP 1 LIMIT 2").expect("query");
    let Clause::Unwind(unwind) = &query.clauses[0].value else {
        panic!("expected UNWIND")
    };
    assert_eq!(unwind.alias.value, "x");
    assert!(matches!(
        unwind.expression.value,
        Expression::List(ref values) if values.len() == 3
    ));
    let Clause::Return(projection) = &query.clauses[1].value else {
        panic!("expected RETURN")
    };
    assert_eq!(projection.order_by.len(), 1);
    assert!(projection.order_by[0].descending);
    assert!(projection.skip.is_some());
    assert!(projection.limit.is_some());
}

#[test]
fn parses_map_literal_as_general_expression() {
    let query = parse("RETURN {x: 1, y: 2}").expect("parses");
    let Clause::Return(projection) = &query.clauses[0].value else {
        panic!("expected RETURN")
    };
    let ProjectionItem::Expression { expression, .. } = &projection.items[0] else {
        panic!("expected expression projection item")
    };
    assert!(matches!(
        expression.value,
        Expression::Map(ref entries) if entries.len() == 2
    ));
}

#[test]
fn parses_create_and_merge_patterns() {
    let query = parse(
        "CREATE (a:Person {name: 'Ada'})-[:KNOWS]->(b:Person) MERGE (b)-[:KNOWS]->(c:Person {name: 'Grace'})",
    )
    .expect("mutation query");
    let Clause::Create(create) = &query.clauses[0].value else {
        panic!("expected CREATE")
    };
    assert_eq!(create.paths.elements.len(), 1);
    let PatternElement::Path(path) = &create.paths.elements[0] else {
        panic!("expected a path pattern")
    };
    assert_eq!(path.steps.len(), 1);
    let Clause::Merge(merge) = &query.clauses[1].value else {
        panic!("expected MERGE")
    };
    // The arrow form must still parse to `PatternElement::Path` now that
    // `merge_clause` accepts `pattern_element` (arrow or role form)
    // instead of `path_pattern` directly.
    let PatternElement::Path(merge_path) = &merge.path else {
        panic!("expected a path pattern")
    };
    assert_eq!(merge_path.steps.len(), 1);
}

#[test]
fn merge_accepts_a_standalone_role_pattern() {
    // `merge_clause` bypassed the `role_pattern | path_pattern`
    // alternation that CREATE goes through, taking `path_pattern`
    // directly; this is the grammar fix for Task 18b.
    let query = parse("MATCH (p), (t), (f) MERGE [x:Transcription](scribe: p, text: t, folio: f)")
        .expect("MERGE must accept a standalone role pattern");
    let Clause::Merge(merge) = &query.clauses[1].value else {
        panic!("expected MERGE")
    };
    let PatternElement::Roles(roles) = &merge.path else {
        panic!("expected a role pattern")
    };
    assert_eq!(
        roles
            .roles
            .iter()
            .map(|role| role.name.value.as_str())
            .collect::<Vec<_>>(),
        vec!["scribe", "text", "folio"]
    );
}

#[test]
fn a_standalone_role_pattern_parses_with_its_roles_in_source_order() {
    // `[` never begins a pattern element today, so the role form is
    // unambiguous against every existing pattern.
    let query =
        parse("MATCH [x:Transcription {year: 1387}](scribe: p, text: t, folio: f) RETURN x")
            .expect("query should parse");
    let PatternElement::Roles(roles) = &pattern_of(&query).elements[0] else {
        panic!("expected a role pattern");
    };
    assert_eq!(
        roles
            .variable
            .as_ref()
            .map(|variable| variable.value.as_str()),
        Some("x")
    );
    assert_eq!(
        roles
            .types
            .iter()
            .map(|type_| type_.value.as_str())
            .collect::<Vec<_>>(),
        vec!["Transcription"]
    );
    assert_eq!(
        roles
            .roles
            .iter()
            .map(|role| role.name.value.as_str())
            .collect::<Vec<_>>(),
        vec!["scribe", "text", "folio"]
    );
}

#[test]
fn a_role_pattern_permits_a_repeated_role_player() {
    // `(scribe: p, text: t, folio: p)` is a legal query: nothing about
    // parsing a role list may assume role players are pairwise distinct.
    let query = parse("MATCH [x:Transcription](scribe: p, text: t, folio: p) RETURN x")
        .expect("query should parse");
    let PatternElement::Roles(roles) = &pattern_of(&query).elements[0] else {
        panic!("expected a role pattern");
    };
    let players: Vec<&str> = roles
        .roles
        .iter()
        .map(|role| match &role.player.value {
            Expression::Variable(name) => name.as_str(),
            other => panic!("expected a variable player, got {other:?}"),
        })
        .collect();
    assert_eq!(players, vec!["p", "t", "p"]);
}

#[test]
fn a_role_pattern_and_a_path_pattern_may_appear_in_one_comma_list() {
    let query = parse("MATCH (a:Person), [x:Transcription](scribe: a) RETURN x")
        .expect("query should parse");
    let elements = &pattern_of(&query).elements;
    assert!(matches!(elements[0], PatternElement::Path(_)));
    assert!(matches!(elements[1], PatternElement::Roles(_)));
}

#[test]
fn a_role_pattern_with_no_roles_is_a_parse_error_not_an_empty_relation() {
    // `[x:T]()` would otherwise read as a relation with no participants,
    // which the binder would then have to reject with a worse message.
    assert!(parse("MATCH [x:Transcription]() RETURN x").is_err());
}

#[test]
fn a_hop_range_on_a_role_pattern_is_a_parse_error() {
    assert!(parse("MATCH [r:T*1..3](start: a) RETURN r").is_err());
}

#[test]
fn an_arrow_pattern_still_parses_unchanged() {
    let query = parse("MATCH (a)-[r:KNOWS]->(b) RETURN b").expect("query should parse");
    assert!(matches!(
        pattern_of(&query).elements[0],
        PatternElement::Path(_)
    ));
}

#[test]
fn parses_property_updates_and_deletes_with_source_spans() {
    let source = "MATCH (n:Person) SET n.name = 'Ada', n.age = 37 REMOVE n.old DETACH DELETE n";
    let query = parse(source).expect("mutation query");
    let Clause::Set(set) = &query.clauses[1].value else {
        panic!("expected SET")
    };
    assert_eq!(set.items.len(), 2);
    let SetItem::Property { target, .. } = &set.items[0] else {
        panic!("expected a property SET item")
    };
    assert_eq!(target.variable.value, "n");
    assert_eq!(target.property.value, "name");
    assert_eq!(
        &source[target.property.span.start..target.property.span.end],
        "name"
    );
    let Clause::Remove(remove) = &query.clauses[2].value else {
        panic!("expected REMOVE")
    };
    let RemoveItem::Property(rem_prop) = &remove.items[0] else {
        panic!("expected REMOVE property");
    };
    assert_eq!(rem_prop.property.value, "old");
    let Clause::Delete(delete) = &query.clauses[3].value else {
        panic!("expected DELETE")
    };
    assert!(delete.detach);
    assert_eq!(
        delete.expressions[0].value,
        Expression::Variable("n".to_owned())
    );
}

#[test]
fn reserves_mutation_keywords_and_parses_entity_set_forms() {
    assert!(parse("MATCH (set) RETURN set").is_err());
    let replace = parse("MATCH (n) SET n = {name: 'Ada'}").expect("replace form");
    let Clause::Set(set) = &replace.clauses[1].value else {
        panic!("expected SET")
    };
    assert!(matches!(set.items[0], SetItem::ReplaceEntity { .. }));
    let merge = parse("MATCH (n) SET n += {name: 'Ada'}, n:Person").expect("merge form");
    let Clause::Set(set) = &merge.clauses[1].value else {
        panic!("expected SET")
    };
    assert!(matches!(set.items[0], SetItem::MergeEntity { .. }));
    let SetItem::Labels { labels, .. } = &set.items[1] else {
        panic!("expected a label SET item")
    };
    assert_eq!(labels[0].value, "Person");
    let actions =
        parse("MERGE (n:Person {name: 'Ada'}) ON CREATE SET n.age = 1 ON MATCH SET n.age = 2")
            .expect("merge actions");
    let Clause::Merge(merge) = &actions.clauses[0].value else {
        panic!("expected MERGE")
    };
    assert_eq!(merge.on_create.len(), 1);
    assert_eq!(merge.on_match.len(), 1);
}

#[test]
fn reports_invalid_and_overflow_ranges_without_panicking() {
    assert!(parse("MATCH (a)-[:R*-1]->(b) RETURN b").is_err());
    let error = parse("MATCH (a)-[:R*999999999999999999999]->(b) RETURN b").expect_err("overflow");
    assert!(error.message.contains("u32"));
}

#[test]
fn reports_malformed_input_with_a_byte_span() {
    let error = parse("MATCH (a)-[r:R]-> RETURN a").expect_err("invalid query");
    assert!(error.span_start <= error.span_end);
}

/// openCypher list membership: `value IN list` must parse as a binary
/// comparison so WHERE filters over list literals can reach the binder.
#[test]
fn parses_in_as_list_membership_comparison() {
    let query = parse("MATCH (x) WHERE x.name IN ['B', 'C'] RETURN x").expect("query");
    let Clause::Match(clause) = &query.clauses[0].value else {
        panic!("expected MATCH")
    };
    let predicate = clause.predicate.as_ref().expect("WHERE predicate");
    let Expression::Binary {
        operator, right, ..
    } = &predicate.value
    else {
        panic!("expected binary predicate, got {:?}", predicate.value)
    };
    assert_eq!(*operator, BinaryOperator::In);
    assert!(matches!(
        right.value,
        Expression::List(ref values) if values.len() == 2
    ));
}

/// IN must sit at comparison precedence: additive operands group under
/// it, and boolean connectives group above it, matching openCypher.
#[test]
fn in_binds_tighter_than_boolean_and_looser_than_additive() {
    let query = parse("RETURN 1 + 2 IN [3] AS r, true AND 1 IN [1] AS s").expect("query");
    let Clause::Return(projection) = &query.clauses[0].value else {
        panic!("expected RETURN")
    };
    let ProjectionItem::Expression { expression, .. } = &projection.items[0] else {
        panic!("expected expression item")
    };
    let Expression::Binary { left, operator, .. } = &expression.value else {
        panic!("expected binary expression, got {:?}", expression.value)
    };
    assert_eq!(*operator, BinaryOperator::In);
    assert!(matches!(
        left.value,
        Expression::Binary {
            operator: BinaryOperator::Add,
            ..
        }
    ));
    let ProjectionItem::Expression { expression, .. } = &projection.items[1] else {
        panic!("expected expression item")
    };
    let Expression::Binary {
        operator, right, ..
    } = &expression.value
    else {
        panic!("expected binary expression, got {:?}", expression.value)
    };
    assert_eq!(*operator, BinaryOperator::And);
    assert!(matches!(
        right.value,
        Expression::Binary {
            operator: BinaryOperator::In,
            ..
        }
    ));
}

/// `IN` must only match as a whole word so identifiers with an `in`
/// prefix keep parsing as plain variables.
#[test]
fn keeps_identifiers_with_in_prefix_intact() {
    let query = parse("MATCH (inner) RETURN inner").expect("query");
    let Clause::Return(projection) = &query.clauses[1].value else {
        panic!("expected RETURN")
    };
    let ProjectionItem::Expression { expression, .. } = &projection.items[0] else {
        panic!("expected expression item")
    };
    assert!(matches!(
        expression.value,
        Expression::Variable(ref name) if name == "inner"
    ));
}
