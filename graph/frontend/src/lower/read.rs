//! Direct Cypher Read Query -> `turso_ast::Select` compiler.
//!
//! Uses `main`'s planner features natively:
//! - `LATERAL` joins for `CALL { ... }` subqueries
//! - Rowid-queued `WITH RECURSIVE` CTEs over covering edge / FK indexes for
//!   variable-length patterns (`[*min..max]`)
//! - `JOIN json_each(...)` for `UNWIND`
//! - Sequential CTE chaining for multi-stage `WITH` pipelines
//! - Zero SQL string formatting or re-parsing.

use std::collections::HashMap;

use turso_ast as ast;
use turso_graph_cypher::{
    Clause, Direction, Expression, MatchClause, NodePattern, PathPattern, PatternElement,
    ProjectionClause, ProjectionItem, Query, RelationshipPattern, Spanned,
};

use crate::error::{Error, Result};
use crate::lower::ast_builder::{
    and_all, bin, cte, exists, fn_call, join_cross, join_inner, join_left, json_path_literal,
    lateral_subquery, lit_int, lit_text, name, one_select, or_all, qual, result_col,
    select_from_one, sorted_col, table_call, table_ref,
};
use crate::lower::expr::{contains_aggregate, lower_expr, ExprScope, VarBinding};
use crate::lower::LowerOptions;
use crate::schema_init::{owned_edges_table, owned_labels_table, owned_nodes_table};
use crate::schema_state::{RegisteredGraph, RegisteredSource, SourceKind};

/// Compiles a read-only Cypher `Query` (including `UNION` / `UNION ALL`) into
/// `turso_ast::Select`.
pub(crate) fn lower_query(
    graph: &RegisteredGraph,
    query: &Query,
    options: LowerOptions,
) -> Result<ast::Select> {
    let mut ctes = Vec::new();
    let mut recursive = false;
    let mut alias_seq = 0usize;

    let first = lower_branch(
        graph,
        &query.clauses,
        options,
        &mut ctes,
        &mut recursive,
        &mut alias_seq,
    )?;

    if query.unions.is_empty() {
        let with = (!ctes.is_empty()).then_some(ast::With { recursive, ctes });
        return Ok(ast::Select { with, ..first });
    }

    let mut compounds = Vec::with_capacity(query.unions.len());
    for branch in &query.unions {
        let sel = lower_branch(
            graph,
            &branch.clauses,
            options,
            &mut ctes,
            &mut recursive,
            &mut alias_seq,
        )?;
        compounds.push(ast::CompoundSelect {
            operator: if branch.all {
                ast::CompoundOperator::UnionAll
            } else {
                ast::CompoundOperator::Union
            },
            select: sel.body.select,
        });
    }
    let with = (!ctes.is_empty()).then_some(ast::With { recursive, ctes });
    Ok(ast::Select {
        with,
        body: ast::SelectBody {
            select: first.body.select,
            compounds,
        },
        order_by: first.order_by,
        limit: first.limit,
    })
}

struct StageBuilder<'a> {
    graph: &'a RegisteredGraph,
    scope: ExprScope,
    base: Option<Box<ast::SelectTable>>,
    joins: Vec<ast::JoinedSelectTable>,
    #[expect(clippy::vec_box, reason = "turso_ast expressions are stored boxed")]
    predicates: Vec<Box<ast::Expr>>,
    next_alias: &'a mut usize,
    ctes: &'a mut Vec<ast::CommonTableExpr>,
    recursive: &'a mut bool,
}

impl<'a> StageBuilder<'a> {
    fn new(
        graph: &'a RegisteredGraph,
        options: LowerOptions,
        ctes: &'a mut Vec<ast::CommonTableExpr>,
        recursive: &'a mut bool,
        next_alias: &'a mut usize,
    ) -> Self {
        Self {
            graph,
            scope: ExprScope::new(options),
            base: None,
            joins: Vec::new(),
            predicates: Vec::new(),
            next_alias,
            ctes,
            recursive,
        }
    }

    fn fresh_alias(&mut self, prefix: &str) -> String {
        let id = *self.next_alias;
        *self.next_alias += 1;
        format!("_{prefix}{id}")
    }

    fn push_table(
        &mut self,
        table: Box<ast::SelectTable>,
        optional: bool,
        on: Option<Box<ast::Expr>>,
    ) {
        if self.base.is_none() && !optional {
            self.base = Some(table);
            if let Some(cond) = on {
                self.predicates.push(cond);
            }
        } else if self.base.is_none() {
            // Leading OPTIONAL MATCH: anchor with a single dummy row so LEFT JOIN
            // still emits one NULL row when nothing matches.
            let dummy = select_from_one(
                None,
                one_select(
                    false,
                    vec![result_col(lit_int(1), Some("_d"))],
                    None,
                    None,
                    None,
                ),
                Vec::new(),
                None,
            );
            let dummy_alias = self.fresh_alias("opt");
            self.base = Some(Box::new(ast::SelectTable::Select {
                select: dummy,
                alias: Some(ast::As::As(name(&dummy_alias))),
                lateral: false,
            }));
            self.joins
                .push(join_left(table, on.unwrap_or_else(|| lit_int(1))));
        } else if optional {
            self.joins
                .push(join_left(table, on.unwrap_or_else(|| lit_int(1))));
        } else if let Some(cond) = on {
            self.joins.push(join_inner(table, Some(cond)));
        } else {
            self.joins.push(join_cross(table));
        }
    }

    fn lower_match(&mut self, clause: &MatchClause) -> Result<()> {
        for element in &clause.paths.elements {
            match element {
                PatternElement::Path(path) => self.lower_path(path, clause.optional)?,
                PatternElement::Roles(_) => {
                    return Err(Error::not_supported(
                        "n-ary role patterns are not yet lowered in the Phase 2 compiler",
                    ));
                }
            }
        }
        if let Some(pred) = &clause.predicate {
            let cond = lower_expr(&pred.value, &mut self.scope)?;
            if clause.optional {
                if let Some(last) = self.joins.last_mut() {
                    let merged = match last.constraint.take() {
                        Some(ast::JoinConstraint::On(existing)) => {
                            bin(existing, ast::Operator::And, cond)
                        }
                        _ => cond,
                    };
                    last.constraint = Some(ast::JoinConstraint::On(merged));
                    return Ok(());
                }
            }
            self.predicates.push(cond);
        }
        Ok(())
    }

    fn lower_path(&mut self, path: &PathPattern, optional: bool) -> Result<()> {
        let mut prev_node = self.bind_node(&path.start, optional)?;
        for (rel, next_node_pat) in &path.steps {
            if let Some(range) = &rel.range {
                prev_node = self.lower_var_length_step(
                    &prev_node,
                    rel,
                    range.value,
                    next_node_pat,
                    optional,
                )?;
            } else {
                prev_node = self.lower_fixed_step(&prev_node, rel, next_node_pat, optional)?;
            }
        }
        Ok(())
    }

    fn bind_node(&mut self, pat: &NodePattern, optional: bool) -> Result<BoundNode> {
        if let Some(var) = &pat.variable {
            if let Some(existing) = self.scope.vars.get(&var.value).cloned() {
                let bound = match existing {
                    VarBinding::OwnedNode { alias, graph_id } => BoundNode {
                        alias,
                        id_col: "id".to_owned(),
                        owned: true,
                        graph_id,
                    },
                    VarBinding::AdoptedNode { alias, id_col, .. } => BoundNode {
                        alias,
                        id_col,
                        owned: false,
                        graph_id: self.graph.id.get() as i64,
                    },
                    _ => {
                        return Err(Error::catalog(format!(
                            "variable `{}` is not bound to a node",
                            var.value
                        )));
                    }
                };
                self.add_node_filters(&bound, pat, optional)?;
                return Ok(bound);
            }
        }

        let alias = self.fresh_alias("n");
        let graph_id = self.graph.id.get() as i64;
        if self.graph.owned {
            let table_name = owned_nodes_table(graph_id);
            let mut join_conds = Vec::new();
            // If a label is specified, drive via the inverted label table for
            // indexed lookup, joining the node row by PK `id`.
            if let Some(first_lbl) = pat.labels.first() {
                let lbl_alias = self.fresh_alias("l");
                let lbl_table = owned_labels_table(graph_id);
                let lbl_pred = bin(
                    qual(&lbl_alias, "label"),
                    ast::Operator::Equals,
                    lit_text(&first_lbl.value),
                );
                self.push_table(
                    table_ref(&lbl_table, Some(&lbl_alias)),
                    optional,
                    Some(lbl_pred),
                );
                join_conds.push(bin(
                    qual(&alias, "id"),
                    ast::Operator::Equals,
                    qual(&lbl_alias, "nid"),
                ));
            }
            let on = and_all(join_conds);
            self.push_table(table_ref(&table_name, Some(&alias)), optional, on);
            let bound = BoundNode {
                alias: alias.clone(),
                id_col: "id".to_owned(),
                owned: true,
                graph_id,
            };
            if let Some(var) = &pat.variable {
                self.scope.vars.insert(
                    var.value.clone(),
                    VarBinding::OwnedNode {
                        alias: alias.clone(),
                        graph_id,
                    },
                );
            }
            // Extra labels beyond the first driving label + inline property map.
            for extra_lbl in pat.labels.iter().skip(1) {
                let pred = owned_label_exists(graph_id, &alias, &extra_lbl.value);
                self.push_filter(pred, optional);
            }
            self.add_property_filters(&bound, &pat.properties, optional)?;
            Ok(bound)
        } else {
            let source = resolve_adopted_node_source(self.graph, &pat.labels)?;
            self.push_table(table_ref(&source.table_name, Some(&alias)), optional, None);
            let bound = BoundNode {
                alias: alias.clone(),
                id_col: source.id_col.clone(),
                owned: false,
                graph_id,
            };
            if let Some(var) = &pat.variable {
                self.scope.vars.insert(
                    var.value.clone(),
                    VarBinding::AdoptedNode {
                        alias,
                        id_col: source.id_col.clone(),
                        source_name: source.name.clone(),
                    },
                );
            }
            self.add_property_filters(&bound, &pat.properties, optional)?;
            Ok(bound)
        }
    }

    fn add_node_filters(
        &mut self,
        bound: &BoundNode,
        pat: &NodePattern,
        optional: bool,
    ) -> Result<()> {
        if bound.owned {
            for lbl in &pat.labels {
                let pred = owned_label_exists(bound.graph_id, &bound.alias, &lbl.value);
                self.push_filter(pred, optional);
            }
        }
        self.add_property_filters(bound, &pat.properties, optional)
    }

    fn add_property_filters(
        &mut self,
        bound: &BoundNode,
        properties: &[(Spanned<String>, Spanned<Expression>)],
        optional: bool,
    ) -> Result<()> {
        for (prop_name, prop_expr) in properties {
            let rhs = lower_expr(&prop_expr.value, &mut self.scope)?;
            let lhs = if bound.owned {
                fn_call(
                    "jsonb_extract",
                    vec![
                        qual(&bound.alias, "props"),
                        json_path_literal(&prop_name.value),
                    ],
                )
            } else {
                qual(&bound.alias, &prop_name.value)
            };
            self.push_filter(bin(lhs, ast::Operator::Equals, rhs), optional);
        }
        Ok(())
    }

    fn lower_fixed_step(
        &mut self,
        prev: &BoundNode,
        rel: &RelationshipPattern,
        next_pat: &NodePattern,
        optional: bool,
    ) -> Result<BoundNode> {
        let edge_alias = self.fresh_alias("e");
        let graph_id = self.graph.id.get() as i64;

        let (edge_table, id_col, start_col, end_col, edge_source_name) = if self.graph.owned {
            (
                owned_edges_table(graph_id),
                "id".to_owned(),
                "src".to_owned(),
                "dst".to_owned(),
                None,
            )
        } else {
            let source = resolve_adopted_rel_source(self.graph, &rel.types)?;
            let (s_col, e_col) = extract_binary_role_cols(source)?;
            (
                source.table_name.clone(),
                source.id_col.clone(),
                s_col,
                e_col,
                Some(source.name.clone()),
            )
        };

        let mut edge_conds = Vec::new();
        let prev_id = qual(&prev.alias, &prev.id_col);
        match rel.direction {
            Direction::Outgoing => {
                edge_conds.push(bin(
                    qual(&edge_alias, &start_col),
                    ast::Operator::Equals,
                    prev_id,
                ));
            }
            Direction::Incoming => {
                edge_conds.push(bin(
                    qual(&edge_alias, &end_col),
                    ast::Operator::Equals,
                    prev_id,
                ));
            }
            Direction::Both => {
                edge_conds.push(
                    or_all(vec![
                        bin(
                            qual(&edge_alias, &start_col),
                            ast::Operator::Equals,
                            prev_id.clone(),
                        ),
                        bin(qual(&edge_alias, &end_col), ast::Operator::Equals, prev_id),
                    ])
                    .expect("two branches"),
                );
            }
        }

        if self.graph.owned && !rel.types.is_empty() {
            let type_preds = rel
                .types
                .iter()
                .map(|t| {
                    bin(
                        qual(&edge_alias, "type"),
                        ast::Operator::Equals,
                        lit_text(&t.value),
                    )
                })
                .collect();
            if let Some(pred) = or_all(type_preds) {
                edge_conds.push(pred);
            }
        }

        for (prop_name, prop_expr) in &rel.properties {
            let rhs = lower_expr(&prop_expr.value, &mut self.scope)?;
            let lhs = if self.graph.owned {
                fn_call(
                    "jsonb_extract",
                    vec![
                        qual(&edge_alias, "props"),
                        json_path_literal(&prop_name.value),
                    ],
                )
            } else {
                qual(&edge_alias, &prop_name.value)
            };
            edge_conds.push(bin(lhs, ast::Operator::Equals, rhs));
        }

        self.push_table(
            table_ref(&edge_table, Some(&edge_alias)),
            optional,
            and_all(edge_conds),
        );

        if let Some(var) = &rel.variable {
            if self.graph.owned {
                self.scope.vars.insert(
                    var.value.clone(),
                    VarBinding::OwnedEdge {
                        alias: edge_alias.clone(),
                    },
                );
            } else {
                self.scope.vars.insert(
                    var.value.clone(),
                    VarBinding::AdoptedEdge {
                        alias: edge_alias.clone(),
                        id_col,
                        source_name: edge_source_name.unwrap_or_default(),
                    },
                );
            }
        }

        let next_node = self.bind_node(next_pat, optional)?;
        let next_id = qual(&next_node.alias, &next_node.id_col);
        let endpoint_cond = match rel.direction {
            Direction::Outgoing => bin(next_id, ast::Operator::Equals, qual(&edge_alias, &end_col)),
            Direction::Incoming => bin(
                next_id,
                ast::Operator::Equals,
                qual(&edge_alias, &start_col),
            ),
            Direction::Both => {
                let prev_id = qual(&prev.alias, &prev.id_col);
                let case_other = Box::new(ast::Expr::Case {
                    base: None,
                    when_then_pairs: vec![(
                        bin(
                            qual(&edge_alias, &start_col),
                            ast::Operator::Equals,
                            prev_id,
                        ),
                        qual(&edge_alias, &end_col),
                    )],
                    else_expr: Some(qual(&edge_alias, &start_col)),
                });
                bin(next_id, ast::Operator::Equals, case_other)
            }
        };
        self.push_filter(endpoint_cond, optional);
        Ok(next_node)
    }

    /// Lowers a variable-length pattern `[*min..max]` directly into a
    /// rowid-queued `WITH RECURSIVE` CTE over covering edge indexes (or adopted
    /// FK edge tables), with trail edge-uniqueness cycle prevention.
    fn lower_var_length_step(
        &mut self,
        prev: &BoundNode,
        rel: &RelationshipPattern,
        range: turso_graph_cypher::RelationshipRange,
        next_pat: &NodePattern,
        optional: bool,
    ) -> Result<BoundNode> {
        let min_hops = range.min.unwrap_or(1);
        let max_hops = range.max.unwrap_or(16);
        let graph_id = self.graph.id.get() as i64;
        let (edge_table, id_col, start_col, end_col) = if self.graph.owned {
            (
                owned_edges_table(graph_id),
                "id".to_owned(),
                "src".to_owned(),
                "dst".to_owned(),
            )
        } else {
            let source = resolve_adopted_rel_source(self.graph, &rel.types)?;
            let (s_col, e_col) = extract_binary_role_cols(source)?;
            (
                source.table_name.clone(),
                source.id_col.clone(),
                s_col,
                e_col,
            )
        };

        let cte_name = self.fresh_alias("vlp");
        let type_filter = |edge_alias: &str| -> Option<Box<ast::Expr>> {
            if self.graph.owned && !rel.types.is_empty() {
                or_all(
                    rel.types
                        .iter()
                        .map(|t| {
                            bin(
                                qual(edge_alias, "type"),
                                ast::Operator::Equals,
                                lit_text(&t.value),
                            )
                        })
                        .collect(),
                )
            } else {
                None
            }
        };

        let (base_from_col, base_to_col) = match rel.direction {
            Direction::Outgoing => (start_col.as_str(), end_col.as_str()),
            Direction::Incoming => (end_col.as_str(), start_col.as_str()),
            Direction::Both => (start_col.as_str(), end_col.as_str()),
        };

        let visited_init = |alias: &str| {
            bin(
                bin(lit_text(","), ast::Operator::Concat, qual(alias, &id_col)),
                ast::Operator::Concat,
                lit_text(","),
            )
        };

        // Base case: 1-hop edges (plus 0-hop self rows if min_hops == 0).
        let base_edge_sel = one_select(
            false,
            vec![
                result_col(qual("e0", base_from_col), Some("start_id")),
                result_col(qual("e0", base_to_col), Some("end_id")),
                result_col(lit_int(1), Some("hops")),
                result_col(visited_init("e0"), Some("visited")),
            ],
            Some(ast::FromClause {
                select: table_ref(&edge_table, Some("e0")),
                joins: Vec::new(),
            }),
            type_filter("e0"),
            None,
        );

        let mut compounds = Vec::new();
        if rel.direction == Direction::Both {
            compounds.push(ast::CompoundSelect {
                operator: ast::CompoundOperator::UnionAll,
                select: one_select(
                    false,
                    vec![
                        result_col(qual("e0r", &end_col), Some("start_id")),
                        result_col(qual("e0r", &start_col), Some("end_id")),
                        result_col(lit_int(1), Some("hops")),
                        result_col(visited_init("e0r"), Some("visited")),
                    ],
                    Some(ast::FromClause {
                        select: table_ref(&edge_table, Some("e0r")),
                        joins: Vec::new(),
                    }),
                    type_filter("e0r"),
                    None,
                ),
            });
        }

        // Recursive step: extend paths up to `max_hops` while preventing edge reuse.
        let step_branch = |from_c: &str, to_c: &str| -> ast::OneSelect {
            let mut conds = vec![
                bin(
                    qual("r", "hops"),
                    ast::Operator::Less,
                    lit_int(i64::from(max_hops)),
                ),
                bin(
                    fn_call("instr", vec![qual("r", "visited"), visited_init("e1")]),
                    ast::Operator::Equals,
                    lit_int(0),
                ),
            ];
            if let Some(tf) = type_filter("e1") {
                conds.push(tf);
            }
            one_select(
                false,
                vec![
                    result_col(qual("r", "start_id"), None),
                    result_col(qual("e1", to_c), None),
                    result_col(bin(qual("r", "hops"), ast::Operator::Add, lit_int(1)), None),
                    result_col(
                        bin(
                            bin(
                                qual("r", "visited"),
                                ast::Operator::Concat,
                                qual("e1", &id_col),
                            ),
                            ast::Operator::Concat,
                            lit_text(","),
                        ),
                        None,
                    ),
                ],
                Some(ast::FromClause {
                    select: table_ref(&cte_name, Some("r")),
                    joins: vec![join_inner(
                        table_ref(&edge_table, Some("e1")),
                        Some(bin(
                            qual("e1", from_c),
                            ast::Operator::Equals,
                            qual("r", "end_id"),
                        )),
                    )],
                }),
                and_all(conds),
                None,
            )
        };

        compounds.push(ast::CompoundSelect {
            operator: ast::CompoundOperator::UnionAll,
            select: step_branch(base_from_col, base_to_col),
        });
        if rel.direction == Direction::Both {
            compounds.push(ast::CompoundSelect {
                operator: ast::CompoundOperator::UnionAll,
                select: step_branch(&end_col, &start_col),
            });
        }

        let cte_select = ast::Select {
            with: None,
            body: ast::SelectBody {
                select: base_edge_sel,
                compounds,
            },
            order_by: Vec::new(),
            limit: None,
        };
        *self.recursive = true;
        self.ctes.push(cte(
            &cte_name,
            &["start_id", "end_id", "hops", "visited"],
            cte_select,
        ));

        let vlp_alias = self.fresh_alias("p");
        let join_cond = and_all(vec![
            bin(
                qual(&vlp_alias, "start_id"),
                ast::Operator::Equals,
                qual(&prev.alias, &prev.id_col),
            ),
            bin(
                qual(&vlp_alias, "hops"),
                ast::Operator::GreaterEquals,
                lit_int(i64::from(min_hops)),
            ),
        ]);
        self.push_table(table_ref(&cte_name, Some(&vlp_alias)), optional, join_cond);

        let next_node = self.bind_node(next_pat, optional)?;
        self.push_filter(
            bin(
                qual(&next_node.alias, &next_node.id_col),
                ast::Operator::Equals,
                qual(&vlp_alias, "end_id"),
            ),
            optional,
        );
        Ok(next_node)
    }

    fn lower_unwind(&mut self, expr: &Expression, alias: &str) -> Result<()> {
        let list_expr = lower_expr(expr, &mut self.scope)?;
        let tbl_alias = self.fresh_alias("u");
        self.push_table(
            table_call("json_each", vec![list_expr], Some(&tbl_alias)),
            false,
            None,
        );
        self.scope.vars.insert(
            alias.to_owned(),
            VarBinding::Scalar {
                expr: qual(&tbl_alias, "value"),
            },
        );
        Ok(())
    }

    fn lower_call_subquery(&mut self, sub_query: &Query) -> Result<()> {
        // Compile CALL { ... } as a correlated LATERAL subquery (new on main!).
        let sub_select = lower_query(self.graph, sub_query, self.scope.options)?;
        let sub_alias = self.fresh_alias("call");
        // Record projected aliases from the inner RETURN so outer clauses see them.
        if let Some(Clause::Return(ret)) = sub_query.clauses.last().map(|c| &c.value) {
            for (idx, item) in ret.items.iter().enumerate() {
                if let ProjectionItem::Expression { expression, alias } = item {
                    let col_name = projection_alias(expression, alias.as_ref(), idx);
                    self.scope.vars.insert(
                        col_name.clone(),
                        VarBinding::Scalar {
                            expr: qual(&sub_alias, &col_name),
                        },
                    );
                }
            }
        }
        self.push_table(lateral_subquery(sub_select, &sub_alias), false, None);
        Ok(())
    }

    fn finish_projection(&mut self, proj: &ProjectionClause) -> Result<ast::Select> {
        let mut columns = Vec::new();
        let mut has_agg = false;
        let mut non_agg_exprs = Vec::new();
        let mut alias_map: HashMap<String, Box<ast::Expr>> = HashMap::new();

        for (idx, item) in proj.items.iter().enumerate() {
            match item {
                ProjectionItem::All(_) => {
                    let mut names = self.scope.vars.keys().cloned().collect::<Vec<_>>();
                    names.sort();
                    for var_name in names {
                        let expr =
                            lower_expr(&Expression::Variable(var_name.clone()), &mut self.scope)?;
                        alias_map.insert(var_name.clone(), expr.clone());
                        non_agg_exprs.push(expr.clone());
                        columns.push(result_col(expr, Some(&var_name)));
                    }
                }
                ProjectionItem::Expression { expression, alias } => {
                    let col_alias = projection_alias(expression, alias.as_ref(), idx);
                    let lowered = lower_expr(&expression.value, &mut self.scope)?;
                    if contains_aggregate(&expression.value) {
                        has_agg = true;
                    } else {
                        non_agg_exprs.push(lowered.clone());
                    }
                    alias_map.insert(col_alias.clone(), lowered.clone());
                    columns.push(result_col(lowered, Some(&col_alias)));
                }
            }
        }

        let from = self.base.take().map(|select| ast::FromClause {
            select,
            joins: std::mem::take(&mut self.joins),
        });
        let where_clause = and_all(std::mem::take(&mut self.predicates));
        let group_by = if has_agg && !non_agg_exprs.is_empty() {
            Some(ast::GroupBy {
                exprs: non_agg_exprs,
                having: None,
            })
        } else {
            None
        };

        let mut order_by = Vec::with_capacity(proj.order_by.len());
        for sort in &proj.order_by {
            let expr = if let Expression::Variable(v) = &sort.expression.value {
                if let Some(aliased) = alias_map.get(v) {
                    aliased.clone()
                } else {
                    lower_expr(&sort.expression.value, &mut self.scope)?
                }
            } else {
                lower_expr(&sort.expression.value, &mut self.scope)?
            };
            order_by.push(sorted_col(expr, sort.descending));
        }

        let limit = match (&proj.limit, &proj.skip) {
            (Some(lim), Some(skip)) => Some(ast::Limit {
                expr: lower_expr(&lim.value, &mut self.scope)?,
                offset: Some(lower_expr(&skip.value, &mut self.scope)?),
            }),
            (Some(lim), None) => Some(ast::Limit {
                expr: lower_expr(&lim.value, &mut self.scope)?,
                offset: None,
            }),
            (None, Some(skip)) => Some(ast::Limit {
                expr: lit_int(-1),
                offset: Some(lower_expr(&skip.value, &mut self.scope)?),
            }),
            (None, None) => None,
        };

        Ok(select_from_one(
            None,
            one_select(proj.distinct, columns, from, where_clause, group_by),
            order_by,
            limit,
        ))
    }

    fn push_filter(&mut self, pred: Box<ast::Expr>, optional: bool) {
        if optional {
            if let Some(last) = self.joins.last_mut() {
                let merged = match last.constraint.take() {
                    Some(ast::JoinConstraint::On(existing)) => {
                        bin(existing, ast::Operator::And, pred)
                    }
                    _ => pred,
                };
                last.constraint = Some(ast::JoinConstraint::On(merged));
                return;
            }
        }
        self.predicates.push(pred);
    }
}

struct BoundNode {
    alias: String,
    id_col: String,
    owned: bool,
    graph_id: i64,
}

fn lower_branch(
    graph: &RegisteredGraph,
    clauses: &[Spanned<Clause>],
    options: LowerOptions,
    ctes: &mut Vec<ast::CommonTableExpr>,
    recursive: &mut bool,
    next_alias: &mut usize,
) -> Result<ast::Select> {
    let mut stage = StageBuilder::new(graph, options, ctes, recursive, next_alias);

    for clause in clauses {
        match &clause.value {
            Clause::Match(m) => stage.lower_match(m)?,
            Clause::Unwind(u) => stage.lower_unwind(&u.expression.value, &u.alias.value)?,
            Clause::CallSubquery(sub) => stage.lower_call_subquery(sub)?,
            Clause::With(with_proj) => {
                // Materialize the stage before WITH as a CTE and start the next
                // stage reading from it.
                let cte_select = stage.finish_projection(with_proj)?;
                let cte_name = stage.fresh_alias("w");
                let mut exported_vars = Vec::new();
                for (idx, item) in with_proj.items.iter().enumerate() {
                    if let ProjectionItem::Expression { expression, alias } = item {
                        let col_name = projection_alias(expression, alias.as_ref(), idx);
                        exported_vars.push(col_name);
                    }
                }
                let col_refs = exported_vars.iter().map(String::as_str).collect::<Vec<_>>();
                stage.ctes.push(cte(&cte_name, &col_refs, cte_select));

                let next_scope_alias = stage.fresh_alias("ws");
                stage.scope.vars.clear();
                for var_name in exported_vars {
                    stage.scope.vars.insert(
                        var_name.clone(),
                        VarBinding::Scalar {
                            expr: qual(&next_scope_alias, &var_name),
                        },
                    );
                }
                stage.base = Some(table_ref(&cte_name, Some(&next_scope_alias)));
                if let Some(pred) = &with_proj.predicate {
                    let cond = lower_expr(&pred.value, &mut stage.scope)?;
                    stage.predicates.push(cond);
                }
            }
            Clause::Return(ret) => {
                return stage.finish_projection(ret);
            }
            other => {
                return Err(Error::not_supported(format!(
                    "clause `{other:?}` is not valid in a read-only query"
                )));
            }
        }
    }

    Err(Error::catalog("read query has no RETURN clause"))
}

fn owned_label_exists(graph_id: i64, node_alias: &str, label: &str) -> Box<ast::Expr> {
    let lbl_table = owned_labels_table(graph_id);
    exists(select_from_one(
        None,
        one_select(
            false,
            vec![result_col(lit_int(1), None)],
            Some(ast::FromClause {
                select: table_ref(&lbl_table, Some("_el")),
                joins: Vec::new(),
            }),
            Some(bin(
                bin(qual("_el", "label"), ast::Operator::Equals, lit_text(label)),
                ast::Operator::And,
                bin(
                    qual("_el", "nid"),
                    ast::Operator::Equals,
                    qual(node_alias, "id"),
                ),
            )),
            None,
        ),
        Vec::new(),
        None,
    ))
}

fn resolve_adopted_node_source<'a>(
    graph: &'a RegisteredGraph,
    labels: &[Spanned<String>],
) -> Result<&'a RegisteredSource> {
    if let Some(first) = labels.first() {
        if let Some(src) = graph.source_by_name(SourceKind::Node, &first.value) {
            return Ok(src);
        }
        return Err(Error::catalog(format!(
            "node label `{}` is not registered on graph `{}`",
            first.value, graph.name
        )));
    }
    graph
        .node_sources()
        .next()
        .ok_or_else(|| Error::catalog(format!("graph `{}` has no node sources", graph.name)))
}

fn resolve_adopted_rel_source<'a>(
    graph: &'a RegisteredGraph,
    types: &[Spanned<String>],
) -> Result<&'a RegisteredSource> {
    if let Some(first) = types.first() {
        if let Some(src) = graph.source_by_name(SourceKind::Relationship, &first.value) {
            return Ok(src);
        }
        return Err(Error::catalog(format!(
            "relationship type `{}` is not registered on graph `{}`",
            first.value, graph.name
        )));
    }
    graph.relationship_sources().next().ok_or_else(|| {
        Error::catalog(format!(
            "graph `{}` has no relationship sources",
            graph.name
        ))
    })
}

fn extract_binary_role_cols(source: &RegisteredSource) -> Result<(String, String)> {
    let start = source
        .roles
        .iter()
        .find(|r| r.name.eq_ignore_ascii_case("start"))
        .or_else(|| source.roles.first())
        .and_then(|r| r.col_name.clone())
        .ok_or_else(|| {
            Error::catalog(format!(
                "relationship source `{}` has no start role column",
                source.name
            ))
        })?;
    let end = source
        .roles
        .iter()
        .find(|r| r.name.eq_ignore_ascii_case("end"))
        .or_else(|| source.roles.get(1))
        .and_then(|r| r.col_name.clone())
        .ok_or_else(|| {
            Error::catalog(format!(
                "relationship source `{}` has no end role column",
                source.name
            ))
        })?;
    Ok((start, end))
}

fn projection_alias(
    expr: &Spanned<Expression>,
    alias: Option<&Spanned<String>>,
    idx: usize,
) -> String {
    if let Some(a) = alias {
        return a.value.clone();
    }
    match &expr.value {
        Expression::Variable(v) => v.clone(),
        Expression::Property { entity, name } => {
            if let Expression::Variable(v) = &entity.value {
                format!("{v}.{}", name.value)
            } else {
                name.value.clone()
            }
        }
        _ => format!("col_{idx}"),
    }
}
