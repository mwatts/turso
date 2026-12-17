//! Clause walkers (`MATCH`, `WITH`, `RETURN`, `CREATE`, `MERGE`, `SET`, `REMOVE`, `DELETE`, `CALL`, `FOREACH`, `UNWIND`).

use pest::iterators::Pair;

use crate::{
    CallClause, Clause, ConstraintKind, CreateClause, CreateConstraintClause, DeleteClause,
    DropConstraintClause, Expression, ForeachClause, MatchClause, MergeClause, PatternElement,
    ProjectionClause, ProjectionItem, PropertyTarget, Query, RemoveClause, RemoveItem, SetClause,
    SetItem, SortItem, Span, Spanned, UnionBranch, UnwindClause, YieldItem,
};

use super::expr::walk_expression;
use super::pattern::{walk_path, walk_pattern, walk_role_argument, walk_role_pattern};
use super::{
    identifier_text, only_child, pair_span, unexpected, walk_identifier, ParseError, Rule,
};

pub(super) fn walk_clause(pair: Pair<'_, Rule>) -> Result<Spanned<Clause>, ParseError> {
    let pair = only_child(pair)?;
    let span = pair_span(&pair);
    let clause = match pair.as_rule() {
        Rule::match_clause => Clause::Match(walk_match(pair)?),
        Rule::create_constraint_clause => Clause::CreateConstraint(walk_create_constraint(pair)?),
        Rule::drop_constraint_clause => Clause::DropConstraint(walk_drop_constraint(pair)?),
        Rule::show_constraints_clause => Clause::ShowConstraints,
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
    let mut explicit_args = false;
    let mut arguments = Vec::new();
    let mut yield_all = false;
    let mut yields = Vec::new();
    let mut predicate = None;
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
            Rule::call_args => {
                explicit_args = true;
                for arg_list in child.into_inner() {
                    if arg_list.as_rule() == Rule::expression_list {
                        arguments = arg_list
                            .into_inner()
                            .map(walk_expression)
                            .collect::<Result<Vec<_>, _>>()?;
                    }
                }
            }
            Rule::yield_clause => {
                for ychild in child.into_inner() {
                    match ychild.as_rule() {
                        Rule::yield_all => yield_all = true,
                        Rule::yield_item => {
                            let yspan = pair_span(&ychild);
                            let mut idents = ychild.into_inner().filter(|item| {
                                matches!(item.as_rule(), Rule::identifier | Rule::alias_identifier)
                            });
                            let col = idents
                                .next()
                                .ok_or_else(|| ParseError::at(yspan, "YIELD item has no name"))?;
                            let alias = idents.next().map(walk_identifier);
                            yields.push(YieldItem {
                                name: walk_identifier(col),
                                alias,
                            });
                        }
                        Rule::where_clause => predicate = Some(walk_where(ychild)?),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    Ok(CallClause {
        name: name.ok_or_else(|| ParseError::at(span, "CALL has no procedure name"))?,
        explicit_args,
        arguments,
        yield_all,
        yields,
        predicate,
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

pub(super) fn walk_projection_clause(pair: Pair<'_, Rule>) -> Result<ProjectionClause, ParseError> {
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

pub(super) fn walk_where(pair: Pair<'_, Rule>) -> Result<Spanned<Expression>, ParseError> {
    let span = pair_span(&pair);
    let expression = pair
        .into_inner()
        .find(|item| item.as_rule() == Rule::expression)
        .ok_or_else(|| ParseError::at(span, "WHERE has no expression"))?;
    walk_expression(expression)
}

fn walk_create_constraint(pair: Pair<'_, Rule>) -> Result<CreateConstraintClause, ParseError> {
    let span = pair_span(&pair);
    let mut alias_ids = Vec::new();
    let mut if_not_exists = false;
    let mut properties = Vec::new();
    let mut kind = ConstraintKind::Unique;
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::alias_identifier => alias_ids.push(walk_identifier(child)),
            Rule::if_not_exists_kw => if_not_exists = true,
            Rule::constraint_target => {
                for prop_pair in child.into_inner() {
                    if prop_pair.as_rule() == Rule::constraint_prop {
                        let mut parts = prop_pair.into_inner();
                        let _var = parts.next();
                        if let Some(prop) = parts.next() {
                            properties.push(walk_identifier(prop));
                        }
                    }
                }
            }
            Rule::constraint_kind => {
                let txt = child.as_str().to_ascii_lowercase();
                kind = if txt.contains("key") {
                    ConstraintKind::NodeKey
                } else if txt.contains("null") {
                    ConstraintKind::NotNull
                } else {
                    ConstraintKind::Unique
                };
            }
            _ => {}
        }
    }
    // `alias_ids` contains `[name?, var, label]` (2 or 3 entries).
    let (name, label) = match alias_ids.len() {
        3 => (Some(alias_ids[0].clone()), alias_ids[2].clone()),
        2 => (None, alias_ids[1].clone()),
        _ => {
            return Err(ParseError::at(
                span,
                "CREATE CONSTRAINT requires FOR (var:Label)",
            ));
        }
    };
    if properties.is_empty() {
        return Err(ParseError::at(
            span,
            "CREATE CONSTRAINT requires at least one property",
        ));
    }
    Ok(CreateConstraintClause {
        name,
        if_not_exists,
        label,
        properties,
        kind,
    })
}

fn walk_drop_constraint(pair: Pair<'_, Rule>) -> Result<DropConstraintClause, ParseError> {
    let span = pair_span(&pair);
    let mut name = None;
    let mut if_exists = false;
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::alias_identifier => name = Some(walk_identifier(child)),
            Rule::if_exists_kw => if_exists = true,
            _ => {}
        }
    }
    let name = name.ok_or_else(|| ParseError::at(span, "DROP CONSTRAINT requires a name"))?;
    Ok(DropConstraintClause { name, if_exists })
}
