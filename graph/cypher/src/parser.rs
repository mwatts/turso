//! Parse the supported Cypher read-query slice into source-oriented syntax.
//!
//! Source: <https://github.com/rustic-ai/uni-db>
//! Revision: 0812a496c62769b67cf688930750ae384e3de68d
//! Path: crates/uni-cypher/src/grammar/walker.rs
//! License: Apache-2.0
//! Adaptation: structural-adaptation
//! Changes: Replaced Uni AST and error types, reduced the supported syntax,
//! and retained only a source-AST walker with byte-span diagnostics.

use pest::{error::InputLocation, iterators::Pair, Parser};
use pest_derive::Parser;
use thiserror::Error;

use crate::{
    BinaryOperator, CallClause, Clause, ColumnDecl, CreateClause, DeleteClause, Direction,
    Expression, ForeachClause, GraphDdl, Literal, MatchClause, MergeClause, NodeDecl, NodePattern,
    PathPattern, Pattern, PatternElement, ProjectionClause, ProjectionItem, PropertyTarget,
    QuantifierKind, Query, RelationDecl, RelationshipPattern, RelationshipRange, RemoveClause,
    RemoveItem, RoleArgument, RoleDecl, RolePattern, SetClause, SetItem, SortItem, Span, Spanned,
    UnaryOperator, UnionBranch, UnwindClause,
};

#[derive(Parser)]
#[grammar = "cypher.pest"]
struct CypherParser;

type ParsedProperties = Vec<(Spanned<String>, Spanned<Expression>)>;

#[derive(Clone, Debug, Error, Eq, PartialEq)]
#[error("{message} at byte {span_start}..{span_end}")]
pub struct ParseError {
    pub message: String,
    pub span_start: usize,
    pub span_end: usize,
}

impl ParseError {
    fn at(span: Span, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            span_start: span.start,
            span_end: span.end,
        }
    }

    pub const fn span(&self) -> Span {
        Span::new(self.span_start, self.span_end)
    }
}

pub fn parse(source: &str) -> Result<Query, ParseError> {
    let mut pairs = CypherParser::parse(Rule::query, source).map_err(parse_error)?;
    let query = pairs
        .next()
        .ok_or_else(|| ParseError::at(Span::new(0, 0), "empty query"))?;
    walk_query(query)
}

fn parse_error(error: pest::error::Error<Rule>) -> ParseError {
    let span = match error.location {
        InputLocation::Pos(position) => Span::new(position, position),
        InputLocation::Span((start, end)) => Span::new(start, end),
    };
    ParseError::at(span, error.variant.message())
}

fn walk_query(pair: Pair<'_, Rule>) -> Result<Query, ParseError> {
    let span = pair_span(&pair);
    let mut clauses = Vec::new();
    let mut unions = Vec::new();
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::clause => clauses.push(walk_clause(child)?),
            Rule::union_branch => {
                let branch_span = pair_span(&child);
                let all = child
                    .clone()
                    .into_inner()
                    .any(|item| item.as_rule() == Rule::ALL);
                let branch_clauses = child
                    .into_inner()
                    .filter(|item| item.as_rule() == Rule::clause)
                    .map(walk_clause)
                    .collect::<Result<Vec<_>, _>>()?;
                unions.push(UnionBranch {
                    all,
                    clauses: branch_clauses,
                    span: branch_span,
                });
            }
            _ => {}
        }
    }
    Ok(Query {
        clauses,
        unions,
        span,
    })
}

fn walk_clause(pair: Pair<'_, Rule>) -> Result<Spanned<Clause>, ParseError> {
    let pair = only_child(pair)?;
    let span = pair_span(&pair);
    let clause = match pair.as_rule() {
        Rule::match_clause => Clause::Match(walk_match(pair)?),
        Rule::create_clause => Clause::Create(walk_create(pair)?),
        Rule::merge_clause => Clause::Merge(walk_merge(pair)?),
        Rule::set_clause => Clause::Set(walk_set(pair)?),
        Rule::remove_clause => Clause::Remove(walk_remove(pair)?),
        Rule::delete_clause => Clause::Delete(walk_delete(pair)?),
        Rule::unwind_clause => Clause::Unwind(walk_unwind(pair)?),
        Rule::with_clause => Clause::With(walk_projection_clause(pair)?),
        Rule::return_clause => Clause::Return(walk_projection_clause(pair)?),
        Rule::foreach_clause => Clause::Foreach(walk_foreach(pair)?),
        Rule::call_subquery => {
            let span = pair_span(&pair);
            let mut clauses = Vec::new();
            let mut unions = Vec::new();
            for child in pair.into_inner() {
                match child.as_rule() {
                    Rule::clause => clauses.push(walk_clause(child)?),
                    Rule::union_branch => {
                        let branch_span = pair_span(&child);
                        let all = child
                            .clone()
                            .into_inner()
                            .any(|item| item.as_rule() == Rule::ALL);
                        let branch_clauses = child
                            .into_inner()
                            .filter(|item| item.as_rule() == Rule::clause)
                            .map(walk_clause)
                            .collect::<Result<Vec<_>, _>>()?;
                        unions.push(UnionBranch {
                            all,
                            clauses: branch_clauses,
                            span: branch_span,
                        });
                    }
                    _ => {}
                }
            }
            Clause::CallSubquery(Box::new(Query {
                clauses,
                unions,
                span,
            }))
        }
        Rule::call_clause => Clause::Call(walk_call(pair)?),
        rule => return Err(unexpected(&pair, "clause", rule)),
    };
    Ok(Spanned::new(clause, span))
}

fn walk_create(pair: Pair<'_, Rule>) -> Result<CreateClause, ParseError> {
    let span = pair_span(&pair);
    let pattern = pair
        .into_inner()
        .find(|item| item.as_rule() == Rule::pattern)
        .ok_or_else(|| ParseError::at(span, "CREATE has no pattern"))?;
    Ok(CreateClause {
        paths: walk_pattern(pattern)?,
    })
}

fn walk_merge(pair: Pair<'_, Rule>) -> Result<MergeClause, ParseError> {
    let span = pair_span(&pair);
    let mut path = None;
    let mut on_create = Vec::new();
    let mut on_match = Vec::new();
    for item in pair.into_inner() {
        match item.as_rule() {
            Rule::pattern_element => {
                let inner = only_child(item)?;
                path = Some(match inner.as_rule() {
                    Rule::role_pattern => PatternElement::Roles(walk_role_pattern(inner)?),
                    Rule::path_pattern => PatternElement::Path(walk_path(inner)?),
                    rule => return Err(unexpected(&inner, "merge pattern", rule)),
                });
            }
            Rule::merge_action => {
                let mut created = false;
                let mut items = Vec::new();
                for part in item.into_inner() {
                    match part.as_rule() {
                        Rule::CREATE => created = true,
                        Rule::MATCH => created = false,
                        Rule::set_item => items.push(walk_set_item(part)?),
                        _ => {}
                    }
                }
                if created {
                    on_create.extend(items);
                } else {
                    on_match.extend(items);
                }
            }
            _ => {}
        }
    }
    Ok(MergeClause {
        path: path.ok_or_else(|| ParseError::at(span, "MERGE has no pattern"))?,
        on_create,
        on_match,
    })
}

fn walk_property_target(pair: Pair<'_, Rule>) -> Result<PropertyTarget, ParseError> {
    let span = pair_span(&pair);
    let mut parts = pair.into_inner();
    let first = parts
        .next()
        .ok_or_else(|| ParseError::at(span, "property target has no base"))?;
    let (variable, mut entity) = match first.as_rule() {
        Rule::identifier => (walk_identifier(first), None),
        Rule::expression => {
            let expr = walk_expression(first)?;
            let var_name = match &expr.value {
                Expression::Variable(v) => v.clone(),
                _ => String::new(),
            };
            (Spanned::new(var_name, expr.span), Some(Box::new(expr)))
        }
        rule => return Err(unexpected(&first, "property target base", rule)),
    };
    let props: Vec<Spanned<String>> = parts.map(walk_identifier).collect();
    let (last_prop, prefix_props) = props
        .split_last()
        .ok_or_else(|| ParseError::at(span, "property target has no property"))?;
    for intermediate in prefix_props {
        let base_expr = entity.unwrap_or_else(|| {
            Box::new(Spanned::new(
                Expression::Variable(variable.value.clone()),
                variable.span,
            ))
        });
        let combined = Span::new(base_expr.span.start, intermediate.span.end);
        entity = Some(Box::new(Spanned::new(
            Expression::Property {
                entity: base_expr,
                name: intermediate.clone(),
            },
            combined,
        )));
    }
    Ok(PropertyTarget {
        variable,
        entity,
        property: last_prop.clone(),
    })
}

fn walk_set(pair: Pair<'_, Rule>) -> Result<SetClause, ParseError> {
    let items = pair
        .into_inner()
        .filter(|item| item.as_rule() == Rule::set_item)
        .map(walk_set_item)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(SetClause { items })
}

fn walk_set_item(pair: Pair<'_, Rule>) -> Result<SetItem, ParseError> {
    let span = pair_span(&pair);
    let item = pair
        .into_inner()
        .next()
        .ok_or_else(|| ParseError::at(span, "SET item has no form"))?;
    let rule = item.as_rule();
    let span = pair_span(&item);
    let mut inner = item.into_inner();
    match rule {
        Rule::set_property_item => {
            let target = inner
                .next()
                .ok_or_else(|| ParseError::at(span, "SET item has no target"))?;
            let value = inner
                .next()
                .ok_or_else(|| ParseError::at(span, "SET item has no value"))?;
            Ok(SetItem::Property {
                target: walk_property_target(target)?,
                value: walk_expression(value)?,
            })
        }
        Rule::set_merge_item | Rule::set_replace_item => {
            let variable = inner
                .next()
                .ok_or_else(|| ParseError::at(span, "SET item has no variable"))?;
            let value = inner
                .next()
                .ok_or_else(|| ParseError::at(span, "SET item has no value"))?;
            let variable = Spanned::new(identifier_text(variable.as_str()), pair_span(&variable));
            let value = walk_expression(value)?;
            Ok(if rule == Rule::set_merge_item {
                SetItem::MergeEntity { variable, value }
            } else {
                SetItem::ReplaceEntity { variable, value }
            })
        }
        Rule::set_label_item => {
            let variable = inner
                .next()
                .ok_or_else(|| ParseError::at(span, "SET item has no variable"))?;
            let variable = Spanned::new(identifier_text(variable.as_str()), pair_span(&variable));
            let labels = inner
                .flat_map(Pair::into_inner)
                .filter(|label| {
                    matches!(label.as_rule(), Rule::identifier | Rule::alias_identifier)
                })
                .map(walk_identifier)
                .collect();
            Ok(SetItem::Labels { variable, labels })
        }
        Rule::set_role_item => {
            let relation = inner
                .next()
                .ok_or_else(|| ParseError::at(span, "SET role item has no relation"))?;
            let relation = Spanned::new(identifier_text(relation.as_str()), pair_span(&relation));
            let arguments = inner
                .next()
                .ok_or_else(|| ParseError::at(span, "SET role item has no role arguments"))?;
            let roles = arguments
                .into_inner()
                .map(walk_role_argument)
                .collect::<Result<Vec<_>, _>>()?;
            Ok(SetItem::Roles {
                relation,
                roles,
                span,
            })
        }
        _ => Err(ParseError::at(span, "unsupported SET item form")),
    }
}

fn walk_remove(pair: Pair<'_, Rule>) -> Result<RemoveClause, ParseError> {
    let mut items = Vec::new();
    for item in pair.into_inner() {
        if item.as_rule() != Rule::remove_item {
            continue;
        }
        let child = only_child(item)?;
        match child.as_rule() {
            Rule::property_target => items.push(RemoveItem::Property(walk_property_target(child)?)),
            Rule::remove_label_item => {
                let item_span = pair_span(&child);
                let mut inner = child.into_inner();
                let variable = inner
                    .next()
                    .ok_or_else(|| ParseError::at(item_span, "REMOVE label has no variable"))?;
                let labels = inner
                    .flat_map(Pair::into_inner)
                    .filter(|lbl| {
                        matches!(lbl.as_rule(), Rule::identifier | Rule::alias_identifier)
                    })
                    .map(walk_identifier)
                    .collect();
                items.push(RemoveItem::Labels {
                    variable: walk_identifier(variable),
                    labels,
                });
            }
            rule => return Err(unexpected(&child, "REMOVE item", rule)),
        }
    }
    Ok(RemoveClause { items })
}

fn walk_delete(pair: Pair<'_, Rule>) -> Result<DeleteClause, ParseError> {
    let detach = pair
        .clone()
        .into_inner()
        .any(|item| item.as_rule() == Rule::DETACH);
    let expressions = pair
        .into_inner()
        .filter(|item| item.as_rule() == Rule::expression)
        .map(walk_expression)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(DeleteClause {
        detach,
        expressions,
    })
}

fn walk_unwind(pair: Pair<'_, Rule>) -> Result<UnwindClause, ParseError> {
    let span = pair_span(&pair);
    let mut inner = pair.into_inner();
    let expression = inner
        .find(|item| item.as_rule() == Rule::expression)
        .ok_or_else(|| ParseError::at(span, "UNWIND has no expression"))?;
    let expression = walk_expression(expression)?;
    let alias = inner
        .find(|item| matches!(item.as_rule(), Rule::identifier | Rule::alias_identifier))
        .ok_or_else(|| ParseError::at(span, "UNWIND has no alias"))?;
    Ok(UnwindClause {
        expression,
        alias: walk_identifier(alias),
    })
}

fn walk_call(pair: Pair<'_, Rule>) -> Result<CallClause, ParseError> {
    let span = pair_span(&pair);
    let mut name = None;
    let mut arguments = Vec::new();
    let mut yields = Vec::new();
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::qualified_name => {
                let name_span = pair_span(&child);
                let joined = child
                    .into_inner()
                    .filter(|item| {
                        matches!(item.as_rule(), Rule::identifier | Rule::alias_identifier)
                    })
                    .map(|item| identifier_text(item.as_str()))
                    .collect::<Vec<_>>()
                    .join(".");
                name = Some(Spanned::new(joined, name_span));
            }
            Rule::expression_list => {
                arguments = child
                    .into_inner()
                    .map(walk_expression)
                    .collect::<Result<Vec<_>, _>>()?;
            }
            Rule::identifier => yields.push(walk_identifier(child)),
            _ => {}
        }
    }
    Ok(CallClause {
        name: name.ok_or_else(|| ParseError::at(span, "CALL has no procedure name"))?,
        arguments,
        yields,
    })
}

fn walk_foreach(pair: Pair<'_, Rule>) -> Result<ForeachClause, ParseError> {
    let span = pair_span(&pair);
    let mut variable = None;
    let mut list = None;
    let mut body = Vec::new();
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::identifier => variable = Some(walk_identifier(child)),
            Rule::expression => list = Some(walk_expression(child)?),
            Rule::foreach_body => {
                for inner in child.into_inner() {
                    let inner_span = pair_span(&inner);
                    let clause = match inner.as_rule() {
                        Rule::create_clause => Clause::Create(walk_create(inner)?),
                        Rule::merge_clause => Clause::Merge(walk_merge(inner)?),
                        Rule::set_clause => Clause::Set(walk_set(inner)?),
                        Rule::remove_clause => Clause::Remove(walk_remove(inner)?),
                        Rule::delete_clause => Clause::Delete(walk_delete(inner)?),
                        Rule::foreach_clause => Clause::Foreach(walk_foreach(inner)?),
                        rule => return Err(unexpected(&inner, "FOREACH body clause", rule)),
                    };
                    body.push(Spanned::new(clause, inner_span));
                }
            }
            _ => {}
        }
    }
    Ok(ForeachClause {
        variable: variable.ok_or_else(|| ParseError::at(span, "FOREACH has no variable"))?,
        list: list.ok_or_else(|| ParseError::at(span, "FOREACH has no list"))?,
        body,
    })
}

fn walk_match(pair: Pair<'_, Rule>) -> Result<MatchClause, ParseError> {
    let span = pair_span(&pair);
    let optional = pair
        .clone()
        .into_inner()
        .any(|child| child.as_rule() == Rule::OPTIONAL);
    let mut paths = None;
    let mut predicate = None;
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::pattern => paths = Some(walk_pattern(child)?),
            Rule::where_clause => predicate = Some(walk_where(child)?),
            _ => {}
        }
    }
    Ok(MatchClause {
        optional,
        paths: paths.ok_or_else(|| ParseError::at(span, "MATCH has no pattern"))?,
        predicate,
    })
}

fn walk_path(pair: Pair<'_, Rule>) -> Result<PathPattern, ParseError> {
    let span = pair_span(&pair);
    let mut inner = pair.into_inner().peekable();
    let variable = if inner
        .peek()
        .is_some_and(|pair| pair.as_rule() == Rule::identifier)
    {
        Some(walk_identifier(inner.next().expect("peeked identifier")))
    } else {
        None
    };
    let start_pair = inner
        .next()
        .ok_or_else(|| ParseError::at(span, "path has no start node"))?;
    let start = walk_node(start_pair)?;
    let mut steps = Vec::new();
    while let Some(relationship) = inner.next() {
        let relationship = walk_relationship(relationship)?;
        let node = inner
            .next()
            .ok_or_else(|| ParseError::at(span, "relationship has no target node"))?;
        steps.push((relationship, walk_node(node)?));
    }
    Ok(PathPattern {
        variable,
        start,
        steps,
        span,
    })
}

fn walk_node(pair: Pair<'_, Rule>) -> Result<NodePattern, ParseError> {
    let span = pair_span(&pair);
    let mut variable = None;
    let mut labels = Vec::new();
    let mut properties = Vec::new();
    let mut has_property_map = false;
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::identifier => variable = Some(walk_identifier(child)),
            Rule::node_labels => {
                labels.extend(child.into_inner().map(walk_identifier));
            }
            Rule::map_literal => {
                has_property_map = true;
                properties = walk_map(child)?;
            }
            rule => return Err(unexpected(&child, "node component", rule)),
        }
    }
    Ok(NodePattern {
        variable,
        labels,
        properties,
        has_property_map,
        span,
    })
}

fn walk_relationship(pair: Pair<'_, Rule>) -> Result<RelationshipPattern, ParseError> {
    let span = pair_span(&pair);
    let child = only_child(pair)?;
    let direction = match child.as_rule() {
        Rule::bidirectional_relationship | Rule::undirected_relationship => Direction::Both,
        Rule::incoming_relationship => Direction::Incoming,
        Rule::outgoing_relationship => Direction::Outgoing,
        rule => return Err(unexpected(&child, "relationship", rule)),
    };
    let mut variable = None;
    let mut types = Vec::new();
    let mut range = None;
    let mut properties = Vec::new();
    for body in child.into_inner() {
        if body.as_rule() != Rule::relationship_body {
            continue;
        }
        (variable, types, range, properties) = walk_relationship_body(body)?;
    }
    Ok(RelationshipPattern {
        variable,
        types,
        direction,
        range,
        properties,
        span,
    })
}

/// Shared by `walk_relationship` (which wraps this in a direction) and
/// `walk_role_pattern` (which has no direction to wrap it in).
type RelationshipBodyParts = (
    Option<Spanned<String>>,
    Vec<Spanned<String>>,
    Option<Spanned<RelationshipRange>>,
    ParsedProperties,
);

fn walk_relationship_body(body: Pair<'_, Rule>) -> Result<RelationshipBodyParts, ParseError> {
    let mut variable = None;
    let mut types = Vec::new();
    let mut range = None;
    let mut properties = Vec::new();
    for item in body.into_inner() {
        match item.as_rule() {
            Rule::identifier => variable = Some(walk_identifier(item)),
            Rule::relationship_types => {
                types.extend(item.into_inner().map(walk_identifier));
            }
            Rule::range_literal => {
                let item_span = pair_span(&item);
                range = Some(Spanned::new(
                    parse_range(item.as_str(), item_span)?,
                    item_span,
                ));
            }
            Rule::map_literal => properties = walk_map(item)?,
            rule => return Err(unexpected(&item, "relationship component", rule)),
        }
    }
    Ok((variable, types, range, properties))
}

fn walk_pattern(pair: Pair<'_, Rule>) -> Result<Pattern, ParseError> {
    let span = pair_span(&pair);
    let elements = pair
        .into_inner()
        .filter(|item| item.as_rule() == Rule::pattern_element)
        .map(|element| {
            let inner = only_child(element)?;
            Ok(match inner.as_rule() {
                Rule::role_pattern => PatternElement::Roles(walk_role_pattern(inner)?),
                Rule::path_pattern => PatternElement::Path(walk_path(inner)?),
                rule => return Err(unexpected(&inner, "pattern element", rule)),
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Pattern { elements, span })
}

fn walk_role_pattern(pair: Pair<'_, Rule>) -> Result<RolePattern, ParseError> {
    let span = pair_span(&pair);
    let mut inner = pair.into_inner();
    let body = inner
        .next()
        .ok_or_else(|| ParseError::at(span, "role pattern has no relationship body"))?;
    let (variable, types, range, properties) = walk_relationship_body(body)?;
    if let Some(range) = range {
        // A hop range names a repetition of one relationship. It has no
        // meaning on a role list, and accepting it silently would let
        // `[r:T*1..3](start: a)` look supported.
        return Err(ParseError::at(
            range.span,
            "a hop range has no meaning on a role pattern",
        ));
    }
    let arguments = inner
        .next()
        .ok_or_else(|| ParseError::at(span, "role pattern has no role arguments"))?;
    let roles = arguments
        .into_inner()
        .map(walk_role_argument)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(RolePattern {
        variable,
        types,
        properties,
        roles,
        span,
    })
}

fn walk_role_argument(pair: Pair<'_, Rule>) -> Result<RoleArgument, ParseError> {
    let span = pair_span(&pair);
    let mut inner = pair.into_inner();
    let name = inner
        .next()
        .ok_or_else(|| ParseError::at(span, "role argument has no name"))?;
    let player = inner
        .next()
        .ok_or_else(|| ParseError::at(span, "role argument has no player"))?;
    Ok(RoleArgument {
        name: walk_identifier(name),
        player: walk_expression(player)?,
        span,
    })
}

fn parse_range(text: &str, span: Span) -> Result<RelationshipRange, ParseError> {
    let body = text
        .strip_prefix('*')
        .ok_or_else(|| ParseError::at(span, "invalid range"))?;
    if let Some((minimum, maximum)) = body.split_once("..") {
        return Ok(RelationshipRange {
            min: parse_optional_u32(minimum, span)?,
            max: parse_optional_u32(maximum, span)?,
        });
    }
    if body.is_empty() {
        return Ok(RelationshipRange {
            min: None,
            max: None,
        });
    }
    let exact = parse_u32(body, span)?;
    Ok(RelationshipRange {
        min: Some(exact),
        max: Some(exact),
    })
}

fn parse_optional_u32(text: &str, span: Span) -> Result<Option<u32>, ParseError> {
    if text.is_empty() {
        Ok(None)
    } else {
        parse_u32(text, span).map(Some)
    }
}

fn parse_u32(text: &str, span: Span) -> Result<u32, ParseError> {
    text.replace('_', "").parse().map_err(|_| {
        ParseError::at(
            span,
            "relationship range is outside the supported u32 range",
        )
    })
}

fn walk_projection_clause(pair: Pair<'_, Rule>) -> Result<ProjectionClause, ParseError> {
    let mut distinct = false;
    let mut items = Vec::new();
    let mut predicate = None;
    let mut order_by = Vec::new();
    let mut skip = None;
    let mut limit = None;
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::DISTINCT => distinct = true,
            Rule::projection_items => items = walk_projection_items(child)?,
            Rule::where_clause => predicate = Some(walk_where(child)?),
            Rule::projection_tail => {
                for tail in child.into_inner() {
                    match tail.as_rule() {
                        Rule::order_by_clause => {
                            order_by = tail
                                .into_inner()
                                .filter(|item| item.as_rule() == Rule::sort_item)
                                .map(walk_sort_item)
                                .collect::<Result<Vec<_>, _>>()?;
                        }
                        Rule::skip_clause => skip = Some(walk_tail_expression(tail)?),
                        Rule::limit_clause => limit = Some(walk_tail_expression(tail)?),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    Ok(ProjectionClause {
        distinct,
        items,
        predicate,
        order_by,
        skip,
        limit,
    })
}

fn walk_sort_item(pair: Pair<'_, Rule>) -> Result<SortItem, ParseError> {
    let span = pair_span(&pair);
    let mut inner = pair.into_inner();
    let expression = inner
        .next()
        .ok_or_else(|| ParseError::at(span, "ORDER BY item has no expression"))?;
    let expression = walk_expression(expression)?;
    let descending = inner.any(|item| item.as_rule() == Rule::DESC);
    Ok(SortItem {
        expression,
        descending,
    })
}

fn walk_tail_expression(pair: Pair<'_, Rule>) -> Result<Spanned<Expression>, ParseError> {
    let span = pair_span(&pair);
    let expression = pair
        .into_inner()
        .find(|item| item.as_rule() == Rule::expression)
        .ok_or_else(|| ParseError::at(span, "clause has no expression"))?;
    walk_expression(expression)
}

fn walk_projection_items(pair: Pair<'_, Rule>) -> Result<Vec<ProjectionItem>, ParseError> {
    pair.into_inner()
        .map(|item| match item.as_rule() {
            Rule::projection_all => Ok(ProjectionItem::All(pair_span(&item))),
            Rule::projection_item => walk_projection_item(item),
            rule => Err(unexpected(&item, "projection", rule)),
        })
        .collect()
}

fn walk_projection_item(pair: Pair<'_, Rule>) -> Result<ProjectionItem, ParseError> {
    let span = pair_span(&pair);
    let mut inner = pair.into_inner();
    let expression = inner
        .next()
        .ok_or_else(|| ParseError::at(span, "projection has no expression"))?;
    let expression = walk_expression(expression)?;
    let alias = inner
        .find(|item| matches!(item.as_rule(), Rule::identifier | Rule::alias_identifier))
        .map(walk_identifier);
    Ok(ProjectionItem::Expression { expression, alias })
}

fn walk_where(pair: Pair<'_, Rule>) -> Result<Spanned<Expression>, ParseError> {
    let span = pair_span(&pair);
    let expression = pair
        .into_inner()
        .find(|item| item.as_rule() == Rule::expression)
        .ok_or_else(|| ParseError::at(span, "WHERE has no expression"))?;
    walk_expression(expression)
}

fn walk_expression(pair: Pair<'_, Rule>) -> Result<Spanned<Expression>, ParseError> {
    let span = pair_span(&pair);
    let value = match pair.as_rule() {
        Rule::expression
        | Rule::or_expression
        | Rule::xor_expression
        | Rule::and_expression
        | Rule::additive_expression
        | Rule::multiplicative_expression
        | Rule::json_expression => walk_binary(pair)?,
        Rule::power_expression => walk_binary_right(pair)?,
        Rule::unary_expression | Rule::json_rhs => walk_unary(pair)?,
        Rule::comparison_expression => walk_comparison(pair)?,
        Rule::not_expression => walk_not(pair)?,
        Rule::predicate_expression => walk_predicate(pair)?,
        Rule::postfix_expression => walk_postfix(pair)?,
        Rule::primary_expression => return walk_expression(only_child(pair)?),
        Rule::literal => return walk_expression(only_child(pair)?),
        Rule::integer => Expression::Literal(Literal::Integer(parse_i64(&pair)?)),
        Rule::hex_integer => Expression::Literal(Literal::Integer(parse_radix(&pair, 16)?)),
        Rule::octal_integer => Expression::Literal(Literal::Integer(parse_radix(&pair, 8)?)),
        Rule::real => Expression::Literal(Literal::Real(parse_f64(&pair)?)),
        Rule::string => Expression::Literal(Literal::Text(parse_string(&pair)?)),
        Rule::TRUE => Expression::Literal(Literal::Boolean(true)),
        Rule::FALSE => Expression::Literal(Literal::Boolean(false)),
        Rule::NULL => Expression::Literal(Literal::Null),
        Rule::identifier => Expression::Variable(identifier_text(pair.as_str())),
        Rule::parameter => Expression::Parameter(pair.as_str()[1..].to_owned()),
        Rule::typed_temporal_literal => walk_typed_temporal_literal(pair)?,
        Rule::function_call => walk_function(pair)?,
        Rule::case_expression => walk_case(pair)?,
        Rule::quantifier_expression => walk_quantifier(pair)?,
        Rule::reduce_expression => walk_reduce(pair)?,
        Rule::list_comprehension => walk_list_comprehension(pair)?,
        Rule::pattern_subquery => walk_pattern_subquery(pair)?,
        Rule::pattern_predicate => walk_pattern_predicate(pair)?,
        Rule::list_literal => Expression::List(
            pair.into_inner()
                .filter(|item| item.as_rule() == Rule::expression_list)
                .flat_map(Pair::into_inner)
                .map(walk_expression)
                .collect::<Result<Vec<_>, _>>()?,
        ),
        Rule::map_literal => Expression::Map(walk_map(pair)?),
        rule => return Err(unexpected(&pair, "expression", rule)),
    };
    Ok(Spanned::new(value, span))
}

fn walk_binary(pair: Pair<'_, Rule>) -> Result<Expression, ParseError> {
    let span = pair_span(&pair);
    let mut inner = pair.into_inner();
    let first = inner
        .next()
        .ok_or_else(|| ParseError::at(span, "expression has no operand"))?;
    let mut left = walk_expression(first)?;
    while let Some(operator) = inner.next() {
        let right = inner
            .next()
            .ok_or_else(|| ParseError::at(span, "operator has no right operand"))?;
        let right = walk_expression(right)?;
        let combined_span = Span::new(left.span.start, right.span.end);
        left = Spanned::new(
            Expression::Binary {
                left: Box::new(left),
                operator: binary_operator(&operator)?,
                right: Box::new(right),
            },
            combined_span,
        );
    }
    Ok(left.value)
}

/// Exponentiation is right-associative: `2^3^2` is `2^(3^2)`, unlike the
/// left fold used for the other arithmetic chains.
fn walk_binary_right(pair: Pair<'_, Rule>) -> Result<Expression, ParseError> {
    let span = pair_span(&pair);
    let mut inner = pair.into_inner();
    let first = inner
        .next()
        .ok_or_else(|| ParseError::at(span, "expression has no operand"))?;
    let mut operands = vec![walk_expression(first)?];
    let mut operators = Vec::new();
    while let Some(operator) = inner.next() {
        let right = inner
            .next()
            .ok_or_else(|| ParseError::at(span, "operator has no right operand"))?;
        operators.push(binary_operator(&operator)?);
        operands.push(walk_expression(right)?);
    }
    let mut result = operands
        .pop()
        .ok_or_else(|| ParseError::at(span, "expression has no operand"))?;
    while let Some(operator) = operators.pop() {
        let left = operands
            .pop()
            .ok_or_else(|| ParseError::at(span, "operator has no left operand"))?;
        let combined_span = Span::new(left.span.start, result.span.end);
        result = Spanned::new(
            Expression::Binary {
                left: Box::new(left),
                operator,
                right: Box::new(result),
            },
            combined_span,
        );
    }
    Ok(result.value)
}

/// Comparison chains are pairwise conjunctions in Cypher:
/// `a <= x <= c` means `a <= x AND x <= c`, not `(a <= x) <= c`.
fn walk_comparison(pair: Pair<'_, Rule>) -> Result<Expression, ParseError> {
    let span = pair_span(&pair);
    let mut inner = pair.into_inner();
    let first = inner
        .next()
        .ok_or_else(|| ParseError::at(span, "expression has no operand"))?;
    let mut operands = vec![walk_expression(first)?];
    let mut operators = Vec::new();
    while let Some(operator) = inner.next() {
        let right = inner
            .next()
            .ok_or_else(|| ParseError::at(span, "operator has no right operand"))?;
        operators.push(binary_operator(&operator)?);
        operands.push(walk_expression(right)?);
    }
    let mut result: Option<Spanned<Expression>> = None;
    for (index, operator) in operators.iter().enumerate() {
        let left = operands[index].clone();
        let right = operands[index + 1].clone();
        let pair_span = Span::new(left.span.start, right.span.end);
        let comparison = Spanned::new(
            Expression::Binary {
                left: Box::new(left),
                operator: *operator,
                right: Box::new(right),
            },
            pair_span,
        );
        result = Some(match result {
            None => comparison,
            Some(accumulated) => {
                let combined = Span::new(accumulated.span.start, comparison.span.end);
                Spanned::new(
                    Expression::Binary {
                        left: Box::new(accumulated),
                        operator: BinaryOperator::And,
                        right: Box::new(comparison),
                    },
                    combined,
                )
            }
        });
    }
    Ok(result
        .unwrap_or_else(|| operands.into_iter().next().expect("first operand exists"))
        .value)
}

fn binary_operator(pair: &Pair<'_, Rule>) -> Result<BinaryOperator, ParseError> {
    match pair.as_str().to_ascii_lowercase().as_str() {
        "or" => Ok(BinaryOperator::Or),
        "xor" => Ok(BinaryOperator::Xor),
        "and" => Ok(BinaryOperator::And),
        "=" => Ok(BinaryOperator::Equal),
        "->" => Ok(BinaryOperator::JsonGet),
        "->>" => Ok(BinaryOperator::JsonGetText),
        "#>" => Ok(BinaryOperator::JsonPath),
        "#>>" => Ok(BinaryOperator::JsonPathText),
        "?" => Ok(BinaryOperator::JsonExists),
        "?|" => Ok(BinaryOperator::JsonExistsAny),
        "?&" => Ok(BinaryOperator::JsonExistsAll),
        "@>" => Ok(BinaryOperator::JsonContains),
        "<@" => Ok(BinaryOperator::JsonContainedBy),
        "<->" => Ok(BinaryOperator::VectorL2),
        "<=>" => Ok(BinaryOperator::VectorCosine),
        "<#>" => Ok(BinaryOperator::VectorInnerProduct),
        "<>" | "!=" => Ok(BinaryOperator::NotEqual),
        "<" => Ok(BinaryOperator::Less),
        "<=" => Ok(BinaryOperator::LessOrEqual),
        ">" => Ok(BinaryOperator::Greater),
        ">=" => Ok(BinaryOperator::GreaterOrEqual),
        "in" => Ok(BinaryOperator::In),
        "||" => Ok(BinaryOperator::Concat),
        "+" => Ok(BinaryOperator::Add),
        "-" => Ok(BinaryOperator::Subtract),
        "*" => Ok(BinaryOperator::Multiply),
        "/" => Ok(BinaryOperator::Divide),
        "%" => Ok(BinaryOperator::Modulo),
        "^" => Ok(BinaryOperator::Power),
        _ => Err(ParseError::at(
            pair_span(pair),
            "unsupported binary operator",
        )),
    }
}

fn walk_not(pair: Pair<'_, Rule>) -> Result<Expression, ParseError> {
    let span = pair_span(&pair);
    let mut negations = 0usize;
    let mut operand = None;
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::not_op => negations += 1,
            _ => operand = Some(walk_expression(child)?),
        }
    }
    let operand = operand.ok_or_else(|| ParseError::at(span, "NOT has no operand"))?;
    let mut expression = operand;
    for _ in 0..negations {
        expression = Spanned::new(
            Expression::Unary {
                operator: UnaryOperator::Not,
                operand: Box::new(expression),
            },
            span,
        );
    }
    Ok(expression.value)
}

fn walk_pattern_subquery(pair: Pair<'_, Rule>) -> Result<Expression, ParseError> {
    let span = pair_span(&pair);
    let mut count = false;
    let mut paths = None;
    let mut predicate = None;
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::subquery_kind => {
                count = child.as_str().eq_ignore_ascii_case("count");
            }
            Rule::pattern => paths = Some(walk_pattern(child)?),
            Rule::where_clause => predicate = Some(Box::new(walk_where(child)?)),
            _ => {}
        }
    }
    Ok(Expression::PatternSubquery {
        count,
        paths: paths.ok_or_else(|| ParseError::at(span, "pattern subquery has no pattern"))?,
        predicate,
    })
}

fn walk_pattern_predicate(pair: Pair<'_, Rule>) -> Result<Expression, ParseError> {
    let span = pair_span(&pair);
    let mut nodes = Vec::new();
    let mut relationships = Vec::new();
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::node_pattern => nodes.push(walk_node(child)?),
            Rule::relationship_pattern => relationships.push(walk_relationship(child)?),
            _ => {}
        }
    }
    let mut nodes = nodes.into_iter();
    let start = nodes
        .next()
        .ok_or_else(|| ParseError::at(span, "pattern predicate has no start node"))?;
    let steps = relationships.into_iter().zip(nodes).collect();
    Ok(Expression::PatternPredicate {
        path: Box::new(PathPattern {
            variable: None,
            start,
            steps,
            span,
        }),
    })
}

fn walk_reduce(pair: Pair<'_, Rule>) -> Result<Expression, ParseError> {
    let span = pair_span(&pair);
    let mut identifiers = Vec::new();
    let mut expressions = Vec::new();
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::identifier => identifiers.push(walk_identifier(child)),
            Rule::expression => expressions.push(walk_expression(child)?),
            _ => {}
        }
    }
    let mut identifiers = identifiers.into_iter();
    let mut expressions = expressions.into_iter();
    let (Some(accumulator), Some(variable)) = (identifiers.next(), identifiers.next()) else {
        return Err(ParseError::at(span, "reduce is missing its variables"));
    };
    let (Some(initial), Some(list), Some(expression)) =
        (expressions.next(), expressions.next(), expressions.next())
    else {
        return Err(ParseError::at(span, "reduce is missing its expressions"));
    };
    Ok(Expression::Reduce {
        accumulator,
        initial: Box::new(initial),
        variable,
        list: Box::new(list),
        expression: Box::new(expression),
    })
}

fn walk_quantifier(pair: Pair<'_, Rule>) -> Result<Expression, ParseError> {
    let span = pair_span(&pair);
    let mut kind = None;
    let mut variable = None;
    let mut expressions = Vec::new();
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::quantifier_kind => {
                kind = Some(match child.as_str().to_ascii_lowercase().as_str() {
                    "all" => QuantifierKind::All,
                    "any" => QuantifierKind::Any,
                    "none" => QuantifierKind::None,
                    _ => QuantifierKind::Single,
                });
            }
            Rule::identifier => variable = Some(walk_identifier(child)),
            Rule::expression => expressions.push(walk_expression(child)?),
            _ => {}
        }
    }
    let kind = kind.ok_or_else(|| ParseError::at(span, "quantifier has no kind"))?;
    let variable = variable.ok_or_else(|| ParseError::at(span, "quantifier has no variable"))?;
    let mut expressions = expressions.into_iter();
    let list = expressions
        .next()
        .ok_or_else(|| ParseError::at(span, "quantifier has no list"))?;
    let predicate = expressions
        .next()
        .ok_or_else(|| ParseError::at(span, "quantifier has no predicate"))?;
    Ok(Expression::Quantifier {
        kind,
        variable,
        list: Box::new(list),
        predicate: Box::new(predicate),
    })
}

fn walk_list_comprehension(pair: Pair<'_, Rule>) -> Result<Expression, ParseError> {
    let span = pair_span(&pair);
    let mut variable = None;
    let mut list = None;
    let mut predicate = None;
    let mut map = None;
    let mut after_where = false;
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::identifier => variable = Some(walk_identifier(child)),
            Rule::WHERE => after_where = true,
            Rule::expression => {
                let expression = walk_expression(child)?;
                if list.is_none() {
                    list = Some(expression);
                } else if after_where && predicate.is_none() {
                    predicate = Some(Box::new(expression));
                } else {
                    map = Some(Box::new(expression));
                }
            }
            _ => {}
        }
    }
    let variable =
        variable.ok_or_else(|| ParseError::at(span, "list comprehension has no variable"))?;
    let list = list.ok_or_else(|| ParseError::at(span, "list comprehension has no list"))?;
    Ok(Expression::ListComprehension {
        variable,
        list: Box::new(list),
        predicate,
        map,
    })
}

fn walk_case(pair: Pair<'_, Rule>) -> Result<Expression, ParseError> {
    let span = pair_span(&pair);
    let mut subject = None;
    let mut branches = Vec::new();
    let mut default = None;
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::case_subject => {
                let expression = child
                    .into_inner()
                    .find(|item| item.as_rule() == Rule::expression)
                    .ok_or_else(|| ParseError::at(span, "CASE subject has no expression"))?;
                subject = Some(Box::new(walk_expression(expression)?));
            }
            Rule::when_clause => {
                let clause_span = pair_span(&child);
                let mut expressions = child
                    .into_inner()
                    .filter(|item| item.as_rule() == Rule::expression);
                let condition = expressions
                    .next()
                    .ok_or_else(|| ParseError::at(clause_span, "WHEN has no condition"))?;
                let result = expressions
                    .next()
                    .ok_or_else(|| ParseError::at(clause_span, "WHEN has no THEN result"))?;
                branches.push((walk_expression(condition)?, walk_expression(result)?));
            }
            Rule::case_else => {
                let expression = child
                    .into_inner()
                    .find(|item| item.as_rule() == Rule::expression)
                    .ok_or_else(|| ParseError::at(span, "ELSE has no expression"))?;
                default = Some(Box::new(walk_expression(expression)?));
            }
            _ => {}
        }
    }
    Ok(Expression::Case {
        subject,
        branches,
        default,
    })
}

fn walk_predicate(pair: Pair<'_, Rule>) -> Result<Expression, ParseError> {
    let span = pair_span(&pair);
    let mut inner = pair.into_inner();
    let base = inner
        .next()
        .ok_or_else(|| ParseError::at(span, "predicate has no operand"))?;
    let mut left = walk_expression(base)?;
    for suffix in inner {
        let suffix_span = pair_span(&suffix);
        let combined = Span::new(left.span.start, suffix_span.end);
        let suffix = only_child(suffix)?;
        let value = match suffix.as_rule() {
            Rule::in_suffix
            | Rule::starts_suffix
            | Rule::ends_suffix
            | Rule::contains_suffix
            | Rule::regex_suffix => {
                let rule = suffix.as_rule();
                let operator = match rule {
                    Rule::in_suffix => BinaryOperator::In,
                    Rule::starts_suffix => BinaryOperator::StartsWith,
                    Rule::ends_suffix => BinaryOperator::EndsWith,
                    Rule::regex_suffix => BinaryOperator::RegexMatch,
                    _ => BinaryOperator::Contains,
                };
                let right = suffix
                    .into_inner()
                    .find(|item| item.as_rule() == Rule::additive_expression)
                    .ok_or_else(|| ParseError::at(suffix_span, "predicate has no right operand"))?;
                Expression::Binary {
                    left: Box::new(left),
                    operator,
                    right: Box::new(walk_expression(right)?),
                }
            }
            Rule::null_suffix => {
                let negated = suffix
                    .into_inner()
                    .any(|item| item.as_rule() == Rule::not_op);
                Expression::Unary {
                    operator: if negated {
                        UnaryOperator::IsNotNull
                    } else {
                        UnaryOperator::IsNull
                    },
                    operand: Box::new(left),
                }
            }
            Rule::label_suffix => {
                let labels = suffix
                    .into_inner()
                    .flat_map(Pair::into_inner)
                    .filter(|item| {
                        matches!(item.as_rule(), Rule::identifier | Rule::alias_identifier)
                    })
                    .map(walk_identifier)
                    .collect::<Vec<_>>();
                Expression::HasLabels {
                    operand: Box::new(left),
                    labels,
                }
            }
            rule => return Err(unexpected(&suffix, "predicate suffix", rule)),
        };
        left = Spanned::new(value, combined);
    }
    Ok(left.value)
}

fn walk_postfix(pair: Pair<'_, Rule>) -> Result<Expression, ParseError> {
    let span = pair_span(&pair);
    let mut inner = pair.into_inner();
    let primary = inner
        .next()
        .ok_or_else(|| ParseError::at(span, "expression has no value"))?;
    let mut expression = walk_expression(primary)?;
    for suffix in inner {
        let suffix_span = pair_span(&suffix);
        let combined = Span::new(expression.span.start, suffix_span.end);
        let suffix = only_child(suffix)?;
        let value = match suffix.as_rule() {
            Rule::property_suffix => {
                let name = suffix
                    .into_inner()
                    .next()
                    .ok_or_else(|| ParseError::at(span, "property access has no name"))?;
                Expression::Property {
                    entity: Box::new(expression),
                    name: walk_identifier(name),
                }
            }
            Rule::index_suffix => walk_index_suffix(suffix, expression)?,
            Rule::cast_suffix => {
                let name = suffix
                    .into_inner()
                    .find(|item| {
                        matches!(item.as_rule(), Rule::identifier | Rule::alias_identifier)
                    })
                    .ok_or_else(|| ParseError::at(suffix_span, "cast has no type name"))?;
                Expression::Cast {
                    operand: Box::new(expression),
                    type_name: walk_identifier(name),
                }
            }
            Rule::call_suffix => walk_call_suffix(suffix, expression, combined)?,
            rule => return Err(unexpected(&suffix, "postfix suffix", rule)),
        };
        expression = Spanned::new(value, combined);
    }
    Ok(expression.value)
}

fn walk_index_suffix(
    suffix: Pair<'_, Rule>,
    base: Spanned<Expression>,
) -> Result<Expression, ParseError> {
    let mut leading_dotdot = false;
    let mut saw_dotdot = false;
    let mut first = None;
    let mut second = None;
    for item in suffix.into_inner() {
        match item.as_rule() {
            Rule::dotdot => {
                if first.is_none() {
                    leading_dotdot = true;
                }
                saw_dotdot = true;
            }
            Rule::expression => {
                let expression = walk_expression(item)?;
                if first.is_none() {
                    first = Some(Box::new(expression));
                } else {
                    second = Some(Box::new(expression));
                }
            }
            _ => {}
        }
    }
    Ok(if leading_dotdot {
        Expression::Slice {
            base: Box::new(base),
            from: None,
            to: first,
        }
    } else if saw_dotdot {
        Expression::Slice {
            base: Box::new(base),
            from: first,
            to: second,
        }
    } else {
        let index = first.expect("grammar guarantees an index expression");
        Expression::Index {
            base: Box::new(base),
            index,
        }
    })
}

fn walk_call_suffix(
    suffix: Pair<'_, Rule>,
    target: Spanned<Expression>,
    span: Span,
) -> Result<Expression, ParseError> {
    let name = qualified_call_name(&target).ok_or_else(|| {
        ParseError::at(
            span,
            "call target is not a plain or namespaced function name",
        )
    })?;
    let distinct = suffix
        .clone()
        .into_inner()
        .any(|item| item.as_rule() == Rule::DISTINCT);
    let arguments = suffix
        .into_inner()
        .filter(|item| item.as_rule() == Rule::expression_list)
        .flat_map(Pair::into_inner)
        .map(walk_expression)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Expression::Function {
        name: Spanned::new(name, target.span),
        arguments,
        distinct,
        star: false,
    })
}

fn qualified_call_name(target: &Spanned<Expression>) -> Option<String> {
    match &target.value {
        Expression::Variable(name) => Some(name.clone()),
        Expression::Property { entity, name } => {
            Some(format!("{}.{}", qualified_call_name(entity)?, name.value))
        }
        _ => None,
    }
}

fn walk_unary(pair: Pair<'_, Rule>) -> Result<Expression, ParseError> {
    let span = pair_span(&pair);
    let mut signs = Vec::new();
    let mut operand_pair = None;
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::unary_sign => signs.push((child.as_str() == "-", pair_span(&child))),
            _ => operand_pair = Some(child),
        }
    }
    let operand_pair = operand_pair.ok_or_else(|| ParseError::at(span, "unary has no operand"))?;
    if signs.is_empty() {
        return Ok(walk_expression(operand_pair)?.value);
    }
    // Fold a single leading `-` directly into a numeric literal so `-9223372036854775808`
    // (`i64::MIN`) and negative literal AST consumers work without overflow.
    if signs.len() == 1 && signs[0].0 {
        if let Some(lit) = try_walk_negated_numeric(&operand_pair, span)? {
            return Ok(Expression::Literal(lit));
        }
    }
    let mut expr = walk_expression(operand_pair)?;
    for (is_neg, sign_span) in signs.into_iter().rev() {
        let combined = Span::new(sign_span.start, expr.span.end);
        expr = Spanned::new(
            Expression::Unary {
                operator: if is_neg {
                    UnaryOperator::Negate
                } else {
                    UnaryOperator::Plus
                },
                operand: Box::new(expr),
            },
            combined,
        );
    }
    Ok(expr.value)
}

fn try_walk_negated_numeric(
    json_pair: &Pair<'_, Rule>,
    full_span: Span,
) -> Result<Option<Literal>, ParseError> {
    let mut cur = json_pair.clone();
    loop {
        let children: Vec<_> = cur.clone().into_inner().collect();
        match cur.as_rule() {
            Rule::json_expression | Rule::postfix_expression => {
                if children.len() != 1 {
                    return Ok(None);
                }
                cur = children.into_iter().next().expect("len 1");
            }
            Rule::primary_expression | Rule::literal => {
                if children.len() != 1 {
                    return Ok(None);
                }
                cur = children.into_iter().next().expect("len 1");
            }
            Rule::integer => {
                let text = format!("-{}", cur.as_str().replace('_', ""));
                let val: i64 = text.parse().map_err(|_| {
                    ParseError::at(
                        full_span,
                        "integer literal is outside the supported i64 range",
                    )
                })?;
                return Ok(Some(Literal::Integer(val)));
            }
            Rule::hex_integer | Rule::octal_integer => {
                let radix = if cur.as_rule() == Rule::hex_integer {
                    16
                } else {
                    8
                };
                let digits = &cur.as_str()[2..];
                let val = i64::from_str_radix(&format!("-{digits}"), radix).map_err(|_| {
                    ParseError::at(
                        full_span,
                        "integer literal is outside the supported i64 range",
                    )
                })?;
                return Ok(Some(Literal::Integer(val)));
            }
            Rule::real => {
                let text = format!("-{}", cur.as_str());
                let val: f64 = text
                    .parse()
                    .map_err(|_| ParseError::at(full_span, "invalid floating-point literal"))?;
                return Ok(Some(Literal::Real(val)));
            }
            _ => return Ok(None),
        }
    }
}

fn walk_typed_temporal_literal(pair: Pair<'_, Rule>) -> Result<Expression, ParseError> {
    let span = pair_span(&pair);
    let mut inner = pair.into_inner();
    let kind_pair = inner
        .next()
        .ok_or_else(|| ParseError::at(span, "temporal literal has no kind"))?;
    let str_pair = inner
        .next()
        .ok_or_else(|| ParseError::at(span, "temporal literal has no string"))?;
    let name = Spanned::new(
        kind_pair.as_str().to_ascii_lowercase(),
        pair_span(&kind_pair),
    );
    let arg_span = pair_span(&str_pair);
    let arg = Spanned::new(
        Expression::Literal(Literal::Text(parse_string(&str_pair)?)),
        arg_span,
    );
    Ok(Expression::Function {
        name,
        arguments: vec![arg],
        distinct: false,
        star: false,
    })
}

fn walk_function(pair: Pair<'_, Rule>) -> Result<Expression, ParseError> {
    let span = pair_span(&pair);
    let mut inner = pair.into_inner();
    let name = inner
        .next()
        .ok_or_else(|| ParseError::at(span, "function has no name"))?;
    let name = walk_identifier(name);
    let mut distinct = false;
    let mut star = false;
    let mut arguments = Vec::new();
    for item in inner {
        match item.as_rule() {
            Rule::DISTINCT => distinct = true,
            Rule::star_argument => star = true,
            Rule::expression_list => {
                arguments = item
                    .into_inner()
                    .map(walk_expression)
                    .collect::<Result<Vec<_>, _>>()?;
            }
            _ => {}
        }
    }
    Ok(Expression::Function {
        name,
        star,
        arguments,
        distinct,
    })
}

fn walk_map(pair: Pair<'_, Rule>) -> Result<ParsedProperties, ParseError> {
    pair.into_inner()
        .map(|entry| {
            let span = pair_span(&entry);
            let mut inner = entry.into_inner();
            let name = inner
                .next()
                .ok_or_else(|| ParseError::at(span, "map entry has no name"))?;
            let value = inner
                .next()
                .ok_or_else(|| ParseError::at(span, "map entry has no value"))?;
            Ok((walk_identifier(name), walk_expression(value)?))
        })
        .collect()
}

fn walk_identifier(pair: Pair<'_, Rule>) -> Spanned<String> {
    let span = pair_span(&pair);
    Spanned::new(identifier_text(pair.as_str()), span)
}

fn identifier_text(text: &str) -> String {
    text.strip_prefix('`')
        .and_then(|value| value.strip_suffix('`'))
        .unwrap_or(text)
        .replace("``", "`")
}

fn parse_i64(pair: &Pair<'_, Rule>) -> Result<i64, ParseError> {
    pair.as_str().replace('_', "").parse().map_err(|_| {
        ParseError::at(
            pair_span(pair),
            "integer literal is outside the supported i64 range",
        )
    })
}

fn parse_radix(pair: &Pair<'_, Rule>, radix: u32) -> Result<i64, ParseError> {
    let text = pair.as_str();
    let (negative, body) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let digits = &body[2..];
    i64::from_str_radix(
        &format!("{}{digits}", if negative { "-" } else { "" }),
        radix,
    )
    .map_err(|_| {
        ParseError::at(
            pair_span(pair),
            "integer literal is outside the supported i64 range",
        )
    })
}

fn parse_f64(pair: &Pair<'_, Rule>) -> Result<f64, ParseError> {
    pair.as_str()
        .parse()
        .map_err(|_| ParseError::at(pair_span(pair), "invalid real literal"))
}

fn parse_string(pair: &Pair<'_, Rule>) -> Result<String, ParseError> {
    let text = pair.as_str();
    let (body, quote) = match text
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
    {
        Some(body) => (body, '"'),
        None => (
            text.strip_prefix('\'')
                .and_then(|value| value.strip_suffix('\''))
                .unwrap_or(text),
            '\'',
        ),
    };
    let mut out = String::with_capacity(body.len());
    let mut chars = body.chars();
    while let Some(c) = chars.next() {
        match c {
            // The grammar only admits bare quotes as doubled pairs; fold.
            c if c == quote => {
                chars.next();
                out.push(quote);
            }
            '\\' => {
                let escape = chars.next().ok_or_else(|| {
                    ParseError::at(pair_span(pair), "unterminated escape in string literal")
                })?;
                match escape {
                    '\\' | '\'' | '"' => out.push(escape),
                    'b' => out.push('\u{0008}'),
                    'f' => out.push('\u{000C}'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'u' => {
                        let digits: String = chars.by_ref().take(4).collect();
                        let value = (digits.len() == 4)
                            .then(|| u32::from_str_radix(&digits, 16).ok())
                            .flatten()
                            .and_then(char::from_u32)
                            .ok_or_else(|| {
                                ParseError::at(
                                    pair_span(pair),
                                    format!(
                                        "invalid unicode escape `\\u{digits}` in string literal"
                                    ),
                                )
                            })?;
                        out.push(value);
                    }
                    other => {
                        return Err(ParseError::at(
                            pair_span(pair),
                            format!("unsupported escape `\\{other}` in string literal"),
                        ))
                    }
                }
            }
            _ => out.push(c),
        }
    }
    Ok(out)
}

fn only_child(pair: Pair<'_, Rule>) -> Result<Pair<'_, Rule>, ParseError> {
    let span = pair_span(&pair);
    pair.into_inner()
        .next()
        .ok_or_else(|| ParseError::at(span, "syntax node has no value"))
}

fn pair_span(pair: &Pair<'_, Rule>) -> Span {
    let span = pair.as_span();
    Span::new(span.start(), span.end())
}

fn unexpected(pair: &Pair<'_, Rule>, expected: &str, actual: Rule) -> ParseError {
    ParseError::at(
        pair_span(pair),
        format!("expected {expected}, found {actual:?}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn power_operator_is_right_associative() {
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
            Expression::Literal(Literal::Integer(2))
        ));
        assert!(matches!(
            right.value,
            Expression::Binary {
                operator: BinaryOperator::Power,
                ..
            }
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
        let query =
            parse("MATCH (p), (t), (f) MERGE [x:Transcription](scribe: p, text: t, folio: f)")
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
        let error =
            parse("MATCH (a)-[:R*999999999999999999999]->(b) RETURN b").expect_err("overflow");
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
}

/// Parse a `CREATE GRAPH` statement.
///
/// Separate entry point from [`parse`]: DDL is its own top-level rule, so a
/// caller must already know which of the two it is holding. Statement
/// classification happens above this crate.
pub fn parse_ddl(source: &str) -> Result<GraphDdl, ParseError> {
    let mut pairs = CypherParser::parse(Rule::graph_ddl, source).map_err(parse_error)?;
    let ddl = pairs
        .next()
        .ok_or_else(|| ParseError::at(Span::new(0, 0), "empty statement"))?;
    let create = ddl
        .into_inner()
        .find(|pair| pair.as_rule() == Rule::create_graph)
        .ok_or_else(|| ParseError::at(Span::new(0, 0), "empty statement"))?;
    walk_create_graph(create)
}

fn walk_create_graph(pair: Pair<'_, Rule>) -> Result<GraphDdl, ParseError> {
    let span = pair_span(&pair);
    let mut name = None;
    let mut nodes = Vec::new();
    let mut relations = Vec::new();
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::identifier => name = Some(walk_identifier(child)),
            Rule::graph_element => {
                let element = child
                    .into_inner()
                    .next()
                    .ok_or_else(|| ParseError::at(span, "empty graph element"))?;
                match element.as_rule() {
                    Rule::node_decl => nodes.push(walk_node_decl(element)?),
                    Rule::relation_decl => relations.push(walk_relation_decl(element)?),
                    _ => {}
                }
            }
            _ => {}
        }
    }
    Ok(GraphDdl {
        name: name.ok_or_else(|| ParseError::at(span, "CREATE GRAPH has no graph name"))?,
        nodes,
        relations,
        span,
    })
}

fn walk_node_decl(pair: Pair<'_, Rule>) -> Result<NodeDecl, ParseError> {
    let span = pair_span(&pair);
    let mut name = None;
    let mut table = None;
    let mut key = None;
    let mut columns = Vec::new();
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::identifier => name = Some(walk_identifier(child)),
            Rule::table_binding => table = walk_binding_target(child),
            Rule::key_binding => key = walk_binding_target(child),
            Rule::column_list => columns = walk_column_list(child)?,
            _ => {}
        }
    }
    Ok(NodeDecl {
        name: name.ok_or_else(|| ParseError::at(span, "NODE has no name"))?,
        table,
        key,
        columns,
        span,
    })
}

fn walk_relation_decl(pair: Pair<'_, Rule>) -> Result<RelationDecl, ParseError> {
    let span = pair_span(&pair);
    let mut name = None;
    let mut table = None;
    let mut key = None;
    let mut columns = Vec::new();
    let mut roles = Vec::new();
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::identifier => name = Some(walk_identifier(child)),
            Rule::table_binding => table = walk_binding_target(child),
            Rule::key_binding => key = walk_binding_target(child),
            Rule::column_list => columns = walk_column_list(child)?,
            Rule::role_decl => roles.push(walk_role_decl(child)?),
            _ => {}
        }
    }
    Ok(RelationDecl {
        name: name.ok_or_else(|| ParseError::at(span, "RELATION has no name"))?,
        table,
        key,
        columns,
        roles,
        span,
    })
}

fn walk_role_decl(pair: Pair<'_, Rule>) -> Result<RoleDecl, ParseError> {
    let span = pair_span(&pair);
    let mut identifiers = Vec::new();
    let mut via = None;
    let mut many = false;
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::identifier => identifiers.push(walk_identifier(child)),
            Rule::via_binding => via = walk_binding_target(child),
            Rule::MANY => many = true,
            _ => {}
        }
    }
    let mut identifiers = identifiers.into_iter();
    let name = identifiers
        .next()
        .ok_or_else(|| ParseError::at(span, "ROLE has no name"))?;
    let target = identifiers
        .next()
        .ok_or_else(|| ParseError::at(span, "ROLE has no target"))?;
    Ok(RoleDecl {
        name,
        target,
        via,
        many,
        span,
    })
}

/// `AS TABLE t`, `KEY c`, and `VIA c` each carry exactly one identifier.
fn walk_binding_target(pair: Pair<'_, Rule>) -> Option<Spanned<String>> {
    pair.into_inner()
        .find(|inner| inner.as_rule() == Rule::identifier)
        .map(walk_identifier)
}

fn walk_column_list(pair: Pair<'_, Rule>) -> Result<Vec<ColumnDecl>, ParseError> {
    let mut columns = Vec::new();
    for child in pair.into_inner() {
        if child.as_rule() != Rule::column_decl {
            continue;
        }
        let span = pair_span(&child);
        let mut name = None;
        let mut column_type = None;
        for inner in child.into_inner() {
            match inner.as_rule() {
                Rule::identifier => name = Some(walk_identifier(inner)),
                Rule::column_type => {
                    column_type = Some(Spanned::new(inner.as_str().to_owned(), pair_span(&inner)));
                }
                _ => {}
            }
        }
        columns.push(ColumnDecl {
            name: name.ok_or_else(|| ParseError::at(span, "column has no name"))?,
            column_type: column_type
                .ok_or_else(|| ParseError::at(span, "column has no type name"))?,
        });
    }
    Ok(columns)
}

#[cfg(test)]
mod ddl_tests {
    use super::*;

    /// The inferred form carries no physical names at all. Parsing must leave
    /// every override `None` rather than filling in a default, so lowering
    /// stays the single place inference happens.
    #[test]
    fn parses_inferred_form() {
        let ddl = parse_ddl(
            "CREATE GRAPH social \
             NODE Person (name TEXT, age INTEGER) \
             RELATION KNOWS (since INTEGER) \
               ROLE start -> Person \
               ROLE end -> Person",
        )
        .expect("should parse");

        assert_eq!(ddl.name.value, "social");
        assert_eq!(ddl.nodes.len(), 1);
        assert_eq!(ddl.nodes[0].name.value, "Person");
        assert_eq!(ddl.nodes[0].table, None);
        assert_eq!(ddl.nodes[0].key, None);
        let column_names: Vec<_> = ddl.nodes[0]
            .columns
            .iter()
            .map(|column| {
                (
                    column.name.value.as_str(),
                    column.column_type.value.as_str(),
                )
            })
            .collect();
        assert_eq!(column_names, vec![("name", "TEXT"), ("age", "INTEGER")]);

        assert_eq!(ddl.relations.len(), 1);
        let relation = &ddl.relations[0];
        assert_eq!(relation.name.value, "KNOWS");
        assert_eq!(relation.columns.len(), 1);
        assert_eq!(relation.roles.len(), 2);
        assert_eq!(relation.roles[0].name.value, "start");
        assert_eq!(relation.roles[0].target.value, "Person");
        assert_eq!(relation.roles[0].via, None);
        assert!(!relation.roles[0].many);
        assert_eq!(relation.roles[1].name.value, "end");
    }

    /// Every override must survive parsing distinctly; a lowering that infers
    /// over a written name would silently ignore an adoption request.
    #[test]
    fn parses_explicit_overrides() {
        let ddl = parse_ddl(
            "CREATE GRAPH social \
             NODE Person AS TABLE people KEY pid (name TEXT) \
             RELATION KNOWS AS TABLE knows KEY kid \
               ROLE start -> Person VIA src \
               ROLE end -> Person VIA dst",
        )
        .expect("should parse");

        let node = &ddl.nodes[0];
        assert_eq!(
            node.table.as_ref().map(|t| t.value.as_str()),
            Some("people")
        );
        assert_eq!(node.key.as_ref().map(|k| k.value.as_str()), Some("pid"));

        let relation = &ddl.relations[0];
        assert_eq!(
            relation.table.as_ref().map(|t| t.value.as_str()),
            Some("knows")
        );
        assert_eq!(relation.key.as_ref().map(|k| k.value.as_str()), Some("kid"));
        assert_eq!(
            relation.roles[0].via.as_ref().map(|v| v.value.as_str()),
            Some("src")
        );
        assert!(relation.columns.is_empty());
    }

    /// `MANY` is what selects spill-table storage downstream. If the parser
    /// dropped it, the role would silently become an endpoint column.
    #[test]
    fn parses_many_cardinality() {
        let ddl = parse_ddl(
            "CREATE GRAPH scriptorium \
             NODE Text (title TEXT) \
             RELATION Citation \
               ROLE cited -> Text \
               ROLE witnesses -> Text MANY",
        )
        .expect("should parse");

        let roles = &ddl.relations[0].roles;
        assert!(!roles[0].many);
        assert!(roles[1].many);
        assert_eq!(roles[1].name.value, "witnesses");
    }

    /// DDL is a separate entry rule precisely so it cannot compose with query
    /// clauses. If `graph_ddl` ever admitted a trailing clause, `CREATE GRAPH`
    /// would start accepting statements the executor has no meaning for.
    #[test]
    fn rejects_trailing_query_clause() {
        let error = parse_ddl("CREATE GRAPH g NODE Person (name TEXT) RETURN 1")
            .expect_err("DDL must not compose with query clauses");
        assert!(error.span().end > 0);
    }

    /// A relation with no roles has no way to reach any node, so the grammar
    /// requires at least one rather than deferring to a lowering check.
    #[test]
    fn rejects_relation_without_roles() {
        parse_ddl("CREATE GRAPH g NODE Person (name TEXT) RELATION KNOWS (since INTEGER)")
            .expect_err("RELATION requires at least one ROLE");
    }

    /// The DDL keywords must not become reserved words: existing queries bind
    /// variables named `node`, `role`, and `key`, and reserving them here would
    /// break those queries.
    #[test]
    fn ddl_keywords_stay_unreserved_in_queries() {
        for name in [
            "graph", "node", "relation", "role", "table", "key", "via", "many",
        ] {
            parse(&format!("MATCH ({name}:Person) RETURN {name}"))
                .unwrap_or_else(|error| panic!("`{name}` must stay usable as a variable: {error}"));
        }
    }
}
