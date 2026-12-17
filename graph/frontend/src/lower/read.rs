//! Direct Cypher Read Query -> `turso_ast::Select` compiler.
//!
//! Uses `main`'s planner features natively:
//! - `LATERAL` joins for `CALL { ... }` subqueries
//! - Rowid-queued `WITH RECURSIVE` CTEs over covering edge / FK indexes for
//!   variable-length patterns (`[*min..max]`), including 0-hop support
//! - `JOIN json_each(...)` for `UNWIND`
//! - Correlated `EXISTS { ... }` and `COUNT { ... }` pattern subqueries
//! - Entity-preserving `WITH` CTE chaining (nodes & edges carry `(id, labels, props)`)
//! - N-ary `RolePattern` lowering for both adopted (`One`/`Many`) and owned graphs
//! - Zero SQL string formatting or re-parsing.

use std::collections::HashMap;

use turso_ast as ast;
use turso_graph_cypher::{
    Clause, Direction, Expression, MatchClause, NodePattern, PathPattern, Pattern, PatternElement,
    ProjectionClause, ProjectionItem, Query, RelationshipPattern, RolePattern, Spanned,
};
use turso_graph_ir::RoleCardinality;

use crate::error::{Error, Result};
use crate::lower::ast_builder::{
    and_all, bin, cte, exists, fn_call, fn_call_star, is_null, join_cross, join_inner, join_left,
    json_path_literal, lateral_subquery, lit_int, lit_text, name, one_select, or_all, qual,
    result_col, select_from_one, sorted_col, subquery, table_call, table_ref,
};
use crate::lower::expr::{contains_aggregate, infer_expr_type, lower_expr, ExprScope, VarBinding};
use crate::lower::{CompiledQuery, LowerOptions};
use crate::schema_init::{
    owned_edges_table, owned_labels_table, owned_nodes_table, owned_roles_table,
};
use crate::schema_state::{RegisteredGraph, RegisteredSource, SourceKind};

/// Compiles a read-only Cypher `Query` (including `UNION` / `UNION ALL`) into
/// `turso_ast::Select` with positional parameter order.
pub(crate) fn lower_query(
    graph: &RegisteredGraph,
    query: &Query,
    options: LowerOptions,
) -> Result<CompiledQuery> {
    let mut ctes = Vec::new();
    let mut recursive = false;
    let mut shared_params = HashMap::new();
    let mut shared_param_order = Vec::new();
    let mut alias_seq = 0usize;

    let (first, result_types) = lower_branch(
        graph,
        &query.clauses,
        options,
        &mut ctes,
        &mut recursive,
        &mut alias_seq,
        &mut shared_params,
        &mut shared_param_order,
    )?;

    if query.unions.is_empty() {
        let with = (!ctes.is_empty()).then_some(ast::With { recursive, ctes });
        return Ok(CompiledQuery {
            select: ast::Select { with, ..first },
            param_order: shared_param_order,
            result_types,
        });
    }

    let mut compounds = Vec::with_capacity(query.unions.len());
    for branch in &query.unions {
        let (sel, _) = lower_branch(
            graph,
            &branch.clauses,
            options,
            &mut ctes,
            &mut recursive,
            &mut alias_seq,
            &mut shared_params,
            &mut shared_param_order,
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
    Ok(CompiledQuery {
        select: ast::Select {
            with,
            body: ast::SelectBody {
                select: first.body.select,
                compounds,
            },
            order_by: first.order_by,
            limit: first.limit,
        },
        param_order: shared_param_order,
        result_types,
    })
}

/// Lowers a correlated `EXISTS { ... }`, `COUNT { ... }`, or inline pattern
/// predicate against the active outer `ExprScope`.
pub(crate) fn lower_pattern_subquery(
    graph: &RegisteredGraph,
    outer_scope: &mut ExprScope<'_>,
    paths: &Pattern,
    predicate: Option<&Spanned<Expression>>,
    count: bool,
) -> Result<Box<ast::Expr>> {
    let mut sub_ctes = Vec::new();
    let mut sub_recursive = false;

    let mut stage = StageBuilder {
        graph,
        scope: ExprScope {
            options: outer_scope.options,
            graph: Some(graph),
            vars: outer_scope.vars.clone(),
            params: std::mem::take(&mut outer_scope.params),
            param_order: std::mem::take(&mut outer_scope.param_order),
            alias_seq: outer_scope.alias_seq,
        },
        base: None,
        joins: Vec::new(),
        predicates: Vec::new(),
        ctes: &mut sub_ctes,
        recursive: &mut sub_recursive,
    };

    let result = (|| -> Result<ast::Select> {
        let mut match_edge_ids = Vec::new();
        for element in &paths.elements {
            match element {
                PatternElement::Path(path) => stage.lower_path(path, false, &mut match_edge_ids)?,
                PatternElement::Roles(roles) => stage.lower_roles(roles, false)?,
            }
        }
        for i in 0..match_edge_ids.len() {
            for j in (i + 1)..match_edge_ids.len() {
                stage.push_filter(
                    bin(
                        match_edge_ids[i].clone(),
                        ast::Operator::NotEquals,
                        match_edge_ids[j].clone(),
                    ),
                    false,
                );
            }
        }
        if let Some(pred) = predicate {
            let cond = lower_expr(&pred.value, &mut stage.scope)?;
            stage.predicates.push(cond);
        }
        let from = stage.base.take().map(|select| ast::FromClause {
            select,
            joins: std::mem::take(&mut stage.joins),
        });
        let where_clause = and_all(std::mem::take(&mut stage.predicates));
        let cols = if count {
            vec![result_col(fn_call_star("count"), None)]
        } else {
            vec![result_col(lit_int(1), None)]
        };
        let with = (!stage.ctes.is_empty()).then(|| ast::With {
            recursive: *stage.recursive,
            ctes: std::mem::take(stage.ctes),
        });
        Ok(select_from_one(
            with,
            one_select(false, cols, from, where_clause, None),
            Vec::new(),
            None,
        ))
    })();

    // Always restore parameter tables and alias counter back to the outer scope.
    outer_scope.params = stage.scope.params;
    outer_scope.param_order = stage.scope.param_order;
    outer_scope.alias_seq = stage.scope.alias_seq;

    let sel = result?;
    if count {
        Ok(subquery(sel))
    } else {
        Ok(exists(sel))
    }
}

struct StageBuilder<'a> {
    graph: &'a RegisteredGraph,
    scope: ExprScope<'a>,
    base: Option<Box<ast::SelectTable>>,
    joins: Vec<ast::JoinedSelectTable>,
    #[expect(clippy::vec_box, reason = "turso_ast expressions are stored boxed")]
    predicates: Vec<Box<ast::Expr>>,
    ctes: &'a mut Vec<ast::CommonTableExpr>,
    recursive: &'a mut bool,
}

impl<'a> StageBuilder<'a> {
    fn new(
        graph: &'a RegisteredGraph,
        options: LowerOptions,
        ctes: &'a mut Vec<ast::CommonTableExpr>,
        recursive: &'a mut bool,
        alias_seq: usize,
        params: HashMap<String, u32>,
        param_order: Vec<String>,
    ) -> Self {
        let mut scope = ExprScope::new(options, Some(graph));
        scope.alias_seq = alias_seq;
        scope.params = params;
        scope.param_order = param_order;
        Self {
            graph,
            scope,
            base: None,
            joins: Vec::new(),
            predicates: Vec::new(),
            ctes,
            recursive,
        }
    }

    fn fresh_alias(&mut self, prefix: &str) -> String {
        self.scope.fresh_alias(prefix)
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
        let mut match_edge_ids = Vec::new();
        for element in &clause.paths.elements {
            match element {
                PatternElement::Path(path) => {
                    self.lower_path(path, clause.optional, &mut match_edge_ids)?;
                }
                PatternElement::Roles(roles) => self.lower_roles(roles, clause.optional)?,
            }
        }
        // Cypher relationship isomorphism: within one MATCH clause, distinct
        // fixed-length relationship patterns cannot bind the same edge.
        for i in 0..match_edge_ids.len() {
            for j in (i + 1)..match_edge_ids.len() {
                self.push_filter(
                    bin(
                        match_edge_ids[i].clone(),
                        ast::Operator::NotEquals,
                        match_edge_ids[j].clone(),
                    ),
                    clause.optional,
                );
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

    #[expect(clippy::vec_box, reason = "turso_ast stores expressions boxed")]
    fn lower_path(
        &mut self,
        path: &PathPattern,
        optional: bool,
        match_edge_ids: &mut Vec<Box<ast::Expr>>,
    ) -> Result<()> {
        if let Some(pvar) = &path.variable {
            if self.scope.vars.contains_key(&pvar.value) {
                return Err(Error::cypher(
                    crate::error::STATUS_SYNTAX_ERROR,
                    format!(
                        "VariableTypeConflict: variable `{}` already bound before path assignment",
                        pvar.value
                    ),
                ));
            }
        }
        let mut prev_node = self.bind_node(&path.start, optional)?;
        let mut path_nodes: Vec<Box<ast::Expr>> = vec![qual(&prev_node.alias, &prev_node.id_col)];
        let mut path_rels: Vec<Box<ast::Expr>> = Vec::new();
        let mut vlp_hops: Option<Box<ast::Expr>> = None;
        let mut vlp_rels_json: Option<Box<ast::Expr>> = None;

        for (rel, next_node_pat) in &path.steps {
            if let Some(range) = &rel.range {
                let (next_node, hops_e, rels_e) = self.lower_var_length_step(
                    &prev_node,
                    rel,
                    range.value,
                    next_node_pat,
                    optional,
                )?;
                path_nodes.push(qual(&next_node.alias, &next_node.id_col));
                vlp_hops = Some(hops_e);
                vlp_rels_json = Some(rels_e);
                prev_node = next_node;
            } else {
                let (next_node, edge_id_e) =
                    self.lower_fixed_step(&prev_node, rel, next_node_pat, optional)?;
                path_nodes.push(qual(&next_node.alias, &next_node.id_col));
                match_edge_ids.push(edge_id_e.clone());
                path_rels.push(edge_id_e);
                prev_node = next_node;
            }
        }
        if let Some(pvar) = &path.variable {
            if self.scope.vars.contains_key(&pvar.value) {
                return Err(Error::cypher(
                    crate::error::STATUS_SYNTAX_ERROR,
                    format!(
                        "VariableTypeConflict: path variable `{}` conflicts with pattern element",
                        pvar.value
                    ),
                ));
            }
            let mut null_checks = Vec::new();
            if optional {
                for n in &path_nodes {
                    null_checks.push(is_null(n.clone()));
                }
                for r in &path_rels {
                    null_checks.push(is_null(r.clone()));
                }
                if let Some(h) = &vlp_hops {
                    null_checks.push(is_null(h.clone()));
                }
            }
            let null_guard = or_all(null_checks);
            let hops_expr = vlp_hops.unwrap_or_else(|| lit_int(path_rels.len() as i64));
            let rels_expr = vlp_rels_json.unwrap_or_else(|| fn_call("json_array", path_rels));
            let nodes_expr = fn_call("json_array", path_nodes);
            self.scope.vars.insert(
                pvar.value.clone(),
                VarBinding::Path {
                    nodes_expr,
                    rels_expr,
                    hops_expr,
                    null_guard,
                },
            );
        }
        Ok(())
    }

    fn lower_roles(&mut self, roles: &RolePattern, optional: bool) -> Result<()> {
        let edge_alias = self.fresh_alias("e");
        let graph_id = self.graph.id.get() as i64;

        if self.graph.owned {
            let edge_table = owned_edges_table(graph_id);
            let mut edge_conds = Vec::new();
            if !roles.types.is_empty() {
                let preds = roles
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
                if let Some(pred) = or_all(preds) {
                    edge_conds.push(pred);
                }
            }
            for (prop_name, prop_expr) in &roles.properties {
                let rhs = lower_expr(&prop_expr.value, &mut self.scope)?;
                let lhs = fn_call(
                    "jsonb_extract",
                    vec![
                        qual(&edge_alias, "props"),
                        json_path_literal(&prop_name.value),
                    ],
                );
                edge_conds.push(bin(lhs, ast::Operator::Equals, rhs));
            }
            self.push_table(
                table_ref(&edge_table, Some(&edge_alias)),
                optional,
                and_all(edge_conds),
            );
            if let Some(var) = &roles.variable {
                self.scope.vars.insert(
                    var.value.clone(),
                    VarBinding::owned_edge_table(edge_alias.clone()),
                );
            }

            let role_table = owned_roles_table(graph_id);
            for arg in &roles.roles {
                let role_name = &arg.name.value;
                let r_alias = self.fresh_alias("r");
                let r_on = and_all(vec![
                    bin(
                        qual(&r_alias, "eid"),
                        ast::Operator::Equals,
                        qual(&edge_alias, "id"),
                    ),
                    bin(
                        qual(&r_alias, "role"),
                        ast::Operator::Equals,
                        lit_text(role_name),
                    ),
                ]);
                self.push_table(table_ref(&role_table, Some(&r_alias)), optional, r_on);
                let player_id_col = qual(&r_alias, "nid");
                self.bind_role_player(&arg.player.value, player_id_col, None, optional)?;
            }
            Ok(())
        } else {
            let source = resolve_adopted_rel_source(self.graph, &roles.types)?;
            let mut edge_conds = Vec::new();
            for (prop_name, prop_expr) in &roles.properties {
                let rhs = lower_expr(&prop_expr.value, &mut self.scope)?;
                edge_conds.push(bin(
                    qual(&edge_alias, &prop_name.value),
                    ast::Operator::Equals,
                    rhs,
                ));
            }
            self.push_table(
                table_ref(&source.table_name, Some(&edge_alias)),
                optional,
                and_all(edge_conds),
            );
            let (s_col, e_col) = extract_binary_role_cols(source)
                .unwrap_or_else(|_| (source.id_col.clone(), source.id_col.clone()));
            if let Some(var) = &roles.variable {
                self.scope.vars.insert(
                    var.value.clone(),
                    VarBinding::AdoptedEdge {
                        alias: edge_alias.clone(),
                        id_col: source.id_col.clone(),
                        start_col: s_col,
                        end_col: e_col,
                        source_name: source.name.clone(),
                    },
                );
            }

            for arg in &roles.roles {
                let role = source
                    .roles
                    .iter()
                    .find(|r| r.name.eq_ignore_ascii_case(&arg.name.value))
                    .ok_or_else(|| {
                        Error::catalog(format!(
                            "unknown role `{}` on relationship `{}`",
                            arg.name.value, source.name
                        ))
                    })?;
                let target_source = role
                    .target_source_id
                    .and_then(|sid| self.graph.sources.iter().find(|s| s.id == sid));
                let player_id_expr = match role.cardinality {
                    RoleCardinality::One => {
                        let col = role.col_name.as_deref().ok_or_else(|| {
                            Error::catalog(format!("role `{}` has no column", role.name))
                        })?;
                        qual(&edge_alias, col)
                    }
                    RoleCardinality::Many => {
                        let spill_tbl = role.col_name.as_deref().ok_or_else(|| {
                            Error::catalog(format!("MANY role `{}` has no spill table", role.name))
                        })?;
                        let s_alias = self.fresh_alias("sp");
                        let on = bin(
                            qual(&s_alias, "rel_id"),
                            ast::Operator::Equals,
                            qual(&edge_alias, &source.id_col),
                        );
                        self.push_table(table_ref(spill_tbl, Some(&s_alias)), optional, Some(on));
                        qual(&s_alias, "node_id")
                    }
                };
                self.bind_role_player(&arg.player.value, player_id_expr, target_source, optional)?;
            }
            Ok(())
        }
    }

    fn bind_role_player(
        &mut self,
        player: &Expression,
        role_node_id: Box<ast::Expr>,
        target_source: Option<&RegisteredSource>,
        optional: bool,
    ) -> Result<()> {
        if let Expression::Variable(var) = player {
            if let Some(existing) = self.scope.vars.get(var).cloned() {
                let existing_id = match existing {
                    VarBinding::OwnedNode { alias, id_col, .. }
                    | VarBinding::AdoptedNode { alias, id_col, .. } => qual(&alias, &id_col),
                    VarBinding::Scalar { expr } => expr,
                    _ => {
                        return Err(Error::catalog(format!(
                            "role player `{var}` is not bound to a node"
                        )));
                    }
                };
                self.push_filter(
                    bin(existing_id, ast::Operator::Equals, role_node_id),
                    optional,
                );
                return Ok(());
            }
            let alias = self.fresh_alias("n");
            let graph_id = self.graph.id.get() as i64;
            if self.graph.owned {
                let nodes_tbl = owned_nodes_table(graph_id);
                let on = bin(qual(&alias, "id"), ast::Operator::Equals, role_node_id);
                self.push_table(table_ref(&nodes_tbl, Some(&alias)), optional, Some(on));
                self.scope
                    .vars
                    .insert(var.clone(), VarBinding::owned_node_table(alias, graph_id));
            } else {
                let src = target_source
                    .or_else(|| self.graph.node_sources().next())
                    .ok_or_else(|| Error::catalog("no node source available for role player"))?;
                let on = bin(
                    qual(&alias, &src.id_col),
                    ast::Operator::Equals,
                    role_node_id,
                );
                self.push_table(table_ref(&src.table_name, Some(&alias)), optional, Some(on));
                self.scope.vars.insert(
                    var.clone(),
                    VarBinding::AdoptedNode {
                        alias,
                        id_col: src.id_col.clone(),
                        source_name: src.name.clone(),
                    },
                );
            }
            return Ok(());
        }
        let expr = lower_expr(player, &mut self.scope)?;
        self.push_filter(bin(role_node_id, ast::Operator::Equals, expr), optional);
        Ok(())
    }

    fn bind_node(&mut self, pat: &NodePattern, optional: bool) -> Result<BoundNode> {
        self.bind_node_with_target(pat, optional, None)
    }

    fn bind_node_with_target(
        &mut self,
        pat: &NodePattern,
        optional: bool,
        target_id: Option<Box<ast::Expr>>,
    ) -> Result<BoundNode> {
        if let Some(var) = &pat.variable {
            if let Some(existing) = self.scope.vars.get(&var.value).cloned() {
                let bound = match existing {
                    VarBinding::OwnedNode {
                        alias,
                        id_col,
                        props_col,
                        graph_id,
                        ..
                    } => BoundNode {
                        alias,
                        id_col,
                        props_col,
                        owned: true,
                        graph_id,
                    },
                    VarBinding::AdoptedNode { alias, id_col, .. } => BoundNode {
                        alias,
                        id_col,
                        props_col: String::new(),
                        owned: false,
                        graph_id: self.graph.id.get() as i64,
                    },
                    _ => {
                        return Err(Error::cypher(
                            crate::error::STATUS_SYNTAX_ERROR,
                            format!(
                                "VariableTypeConflict: variable `{}` is not bound to a node",
                                var.value
                            ),
                        ));
                    }
                };
                if let Some(tid) = target_id {
                    self.push_filter(
                        bin(
                            qual(&bound.alias, &bound.id_col),
                            ast::Operator::Equals,
                            tid,
                        ),
                        optional,
                    );
                }
                self.add_node_filters(&bound, pat, optional)?;
                return Ok(bound);
            }
        }

        let alias = self.fresh_alias("n");
        let graph_id = self.graph.id.get() as i64;
        if self.graph.owned {
            let table_name = owned_nodes_table(graph_id);
            let mut join_conds = Vec::new();
            if let Some(tid) = target_id {
                if optional {
                    // For OPTIONAL MATCH, probe the inverted label table by PK
                    // `(label, target_id)` first so a label mismatch leaves both
                    // `l` and `n` NULL without any Cartesian scan.
                    if let Some(first_lbl) = pat.labels.first() {
                        let lbl_alias = self.fresh_alias("l");
                        let lbl_table = owned_labels_table(graph_id);
                        let lbl_on = and_all(vec![
                            bin(
                                qual(&lbl_alias, "label"),
                                ast::Operator::Equals,
                                lit_text(&first_lbl.value),
                            ),
                            bin(qual(&lbl_alias, "nid"), ast::Operator::Equals, tid),
                        ]);
                        self.push_table(table_ref(&lbl_table, Some(&lbl_alias)), true, lbl_on);
                        join_conds.push(bin(
                            qual(&alias, "id"),
                            ast::Operator::Equals,
                            qual(&lbl_alias, "nid"),
                        ));
                    } else {
                        join_conds.push(bin(qual(&alias, "id"), ast::Operator::Equals, tid));
                    }
                    let on = and_all(join_conds);
                    self.push_table(table_ref(&table_name, Some(&alias)), true, on);
                } else {
                    // For INNER MATCH, link `n.id = target_id` directly so the
                    // join-order optimizer sees the direct `n <-> edge` predicate
                    // from either end of a multi-hop path, then check `l` by PK.
                    self.push_table(
                        table_ref(&table_name, Some(&alias)),
                        false,
                        Some(bin(qual(&alias, "id"), ast::Operator::Equals, tid)),
                    );
                    if let Some(first_lbl) = pat.labels.first() {
                        let lbl_alias = self.fresh_alias("l");
                        let lbl_table = owned_labels_table(graph_id);
                        let lbl_on = and_all(vec![
                            bin(
                                qual(&lbl_alias, "label"),
                                ast::Operator::Equals,
                                lit_text(&first_lbl.value),
                            ),
                            bin(
                                qual(&lbl_alias, "nid"),
                                ast::Operator::Equals,
                                qual(&alias, "id"),
                            ),
                        ]);
                        self.push_table(table_ref(&lbl_table, Some(&lbl_alias)), false, lbl_on);
                    }
                }
            } else {
                // Anchor node (no incoming step): drive via the inverted label
                // table for indexed label lookup, joining the node row by PK `id`.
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
            }
            let bound = BoundNode {
                alias: alias.clone(),
                id_col: "id".to_owned(),
                props_col: "props".to_owned(),
                owned: true,
                graph_id,
            };
            if let Some(var) = &pat.variable {
                self.scope.vars.insert(
                    var.value.clone(),
                    VarBinding::owned_node_table(alias.clone(), graph_id),
                );
            }
            for extra_lbl in pat.labels.iter().skip(1) {
                let el_alias = self.fresh_alias("el");
                let pred = owned_label_exists(graph_id, &alias, "id", &extra_lbl.value, &el_alias);
                self.push_filter(pred, optional);
            }
            self.add_property_filters(&bound, &pat.properties, optional)?;
            Ok(bound)
        } else {
            let source = resolve_adopted_node_source(self.graph, &pat.labels)?;
            let on =
                target_id.map(|tid| bin(qual(&alias, &source.id_col), ast::Operator::Equals, tid));
            self.push_table(table_ref(&source.table_name, Some(&alias)), optional, on);
            let bound = BoundNode {
                alias: alias.clone(),
                id_col: source.id_col.clone(),
                props_col: String::new(),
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
                let el_alias = self.fresh_alias("el");
                let pred = owned_label_exists(
                    bound.graph_id,
                    &bound.alias,
                    &bound.id_col,
                    &lbl.value,
                    &el_alias,
                );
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
                        qual(&bound.alias, &bound.props_col),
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
    ) -> Result<(BoundNode, Box<ast::Expr>)> {
        if let Some(var) = &rel.variable {
            if let Some(existing) = self.scope.vars.get(&var.value) {
                if !matches!(
                    existing,
                    VarBinding::OwnedEdge { .. } | VarBinding::AdoptedEdge { .. }
                ) {
                    return Err(Error::cypher(
                        crate::error::STATUS_SYNTAX_ERROR,
                        format!(
                            "VariableTypeConflict: variable `{}` is already bound to a non-relationship",
                            var.value
                        ),
                    ));
                }
            }
        }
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

        let edge_id_expr = qual(&edge_alias, &id_col);
        if let Some(var) = &rel.variable {
            if self.graph.owned {
                self.scope.vars.insert(
                    var.value.clone(),
                    VarBinding::owned_edge_table(edge_alias.clone()),
                );
            } else {
                self.scope.vars.insert(
                    var.value.clone(),
                    VarBinding::AdoptedEdge {
                        alias: edge_alias.clone(),
                        id_col,
                        start_col: start_col.clone(),
                        end_col: end_col.clone(),
                        source_name: edge_source_name.unwrap_or_default(),
                    },
                );
            }
        }

        let target_id = match rel.direction {
            Direction::Outgoing => qual(&edge_alias, &end_col),
            Direction::Incoming => qual(&edge_alias, &start_col),
            Direction::Both => {
                let prev_id = qual(&prev.alias, &prev.id_col);
                Box::new(ast::Expr::Case {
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
                })
            }
        };
        let next_node = self.bind_node_with_target(next_pat, optional, Some(target_id))?;
        Ok((next_node, edge_id_expr))
    }

    /// Lowers a variable-length pattern `[*min..max]` directly into a
    /// rowid-queued `WITH RECURSIVE` CTE over covering edge indexes (or adopted
    /// FK edge tables), with trail edge-uniqueness cycle prevention and 0-hop
    /// support.
    fn lower_var_length_step(
        &mut self,
        prev: &BoundNode,
        rel: &RelationshipPattern,
        range: turso_graph_cypher::RelationshipRange,
        next_pat: &NodePattern,
        optional: bool,
    ) -> Result<(BoundNode, Box<ast::Expr>, Box<ast::Expr>)> {
        if let Some(var) = &rel.variable {
            if let Some(existing) = self.scope.vars.get(&var.value) {
                if !matches!(existing, VarBinding::Scalar { .. }) {
                    return Err(Error::cypher(
                        crate::error::STATUS_SYNTAX_ERROR,
                        format!(
                            "VariableTypeConflict: variable `{}` cannot be reused as a relationship list",
                            var.value
                        ),
                    ));
                }
            }
        }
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

        let mut compounds = Vec::new();
        let base_sel = if min_hops == 0 {
            // Seed with 0-hop self rows from the node table.
            let (node_tbl, node_id_col) = if self.graph.owned {
                (owned_nodes_table(graph_id), "id".to_owned())
            } else {
                let src = self.graph.node_sources().next().ok_or_else(|| {
                    Error::catalog("variable-length 0-hop pattern requires a node source")
                })?;
                (src.table_name.clone(), src.id_col.clone())
            };
            one_select(
                false,
                vec![
                    result_col(qual("n0", &node_id_col), Some("start_id")),
                    result_col(qual("n0", &node_id_col), Some("end_id")),
                    result_col(lit_int(0), Some("hops")),
                    result_col(lit_text(","), Some("visited")),
                ],
                Some(ast::FromClause {
                    select: table_ref(&node_tbl, Some("n0")),
                    joins: Vec::new(),
                }),
                None,
                None,
            )
        } else {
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
            base_edge_sel
        };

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

        if max_hops > 0 {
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
        }

        let cte_select = ast::Select {
            with: None,
            body: ast::SelectBody {
                select: base_sel,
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

        let rels_json_expr = bin(
            bin(
                lit_text("["),
                ast::Operator::Concat,
                fn_call("trim", vec![qual(&vlp_alias, "visited"), lit_text(",")]),
            ),
            ast::Operator::Concat,
            lit_text("]"),
        );
        if let Some(var) = &rel.variable {
            if let Some(VarBinding::Scalar { expr: bound_list }) =
                self.scope.vars.get(&var.value).cloned()
            {
                // Variable already bound to a relationship list (e.g. WITH [r1, r2] AS rs MATCH ()-[rs*]->()).
                self.push_filter(
                    bin(rels_json_expr.clone(), ast::Operator::Equals, bound_list),
                    optional,
                );
            } else {
                self.scope.vars.insert(
                    var.value.clone(),
                    VarBinding::Scalar {
                        expr: rels_json_expr.clone(),
                    },
                );
            }
        }

        let next_node =
            self.bind_node_with_target(next_pat, optional, Some(qual(&vlp_alias, "end_id")))?;
        Ok((next_node, qual(&vlp_alias, "hops"), rels_json_expr))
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
        // Compile CALL { ... } (including UNION / UNION ALL branches) as a
        // subquery seeded with outer scope bindings so `CALL { WITH x MATCH ... }`
        // and entity-returning `CALL { ... RETURN n UNION ... }` preserve entity
        // metadata across the subquery boundary.
        let mut sub_ctes = Vec::new();
        let mut sub_recursive = false;
        let outer_vars = self.scope.vars.clone();
        let (first, _, first_exported) = lower_branch_with_vars(
            self.graph,
            &sub_query.clauses,
            self.scope.options,
            &mut sub_ctes,
            &mut sub_recursive,
            &mut self.scope.alias_seq,
            &mut self.scope.params,
            &mut self.scope.param_order,
            Some(outer_vars.clone()),
            true,
        )?;

        let mut compounds = Vec::with_capacity(sub_query.unions.len());
        let mut entity_columns_compatible = true;
        for branch in &sub_query.unions {
            let (sel, _, branch_exported) = lower_branch_with_vars(
                self.graph,
                &branch.clauses,
                self.scope.options,
                &mut sub_ctes,
                &mut sub_recursive,
                &mut self.scope.alias_seq,
                &mut self.scope.params,
                &mut self.scope.param_order,
                Some(outer_vars.clone()),
                true,
            )?;
            if branch_exported.len() != first_exported.len()
                || branch_exported
                    .iter()
                    .zip(&first_exported)
                    .any(|((_, a), (_, b))| a.column_arity() != b.column_arity())
            {
                entity_columns_compatible = false;
                break;
            }
            compounds.push(ast::CompoundSelect {
                operator: if branch.all {
                    ast::CompoundOperator::UnionAll
                } else {
                    ast::CompoundOperator::Union
                },
                select: sel.body.select,
            });
        }

        let (sub_select, exported) = if entity_columns_compatible {
            let sub_with = (!sub_ctes.is_empty()).then_some(ast::With {
                recursive: sub_recursive,
                ctes: sub_ctes,
            });
            let sel = ast::Select {
                with: sub_with,
                body: ast::SelectBody {
                    select: first.body.select,
                    compounds,
                },
                order_by: first.order_by,
                limit: first.limit,
            };
            (sel, first_exported)
        } else {
            let mut scalar_ctes = Vec::new();
            let mut scalar_recursive = false;
            let (first_s, _, first_s_exported) = lower_branch_with_vars(
                self.graph,
                &sub_query.clauses,
                self.scope.options,
                &mut scalar_ctes,
                &mut scalar_recursive,
                &mut self.scope.alias_seq,
                &mut self.scope.params,
                &mut self.scope.param_order,
                Some(outer_vars.clone()),
                false,
            )?;
            let mut scalar_compounds = Vec::with_capacity(sub_query.unions.len());
            for branch in &sub_query.unions {
                let (sel, _, _) = lower_branch_with_vars(
                    self.graph,
                    &branch.clauses,
                    self.scope.options,
                    &mut scalar_ctes,
                    &mut scalar_recursive,
                    &mut self.scope.alias_seq,
                    &mut self.scope.params,
                    &mut self.scope.param_order,
                    Some(outer_vars.clone()),
                    false,
                )?;
                scalar_compounds.push(ast::CompoundSelect {
                    operator: if branch.all {
                        ast::CompoundOperator::UnionAll
                    } else {
                        ast::CompoundOperator::Union
                    },
                    select: sel.body.select,
                });
            }
            let sub_with = (!scalar_ctes.is_empty()).then_some(ast::With {
                recursive: scalar_recursive,
                ctes: scalar_ctes,
            });
            let sel = ast::Select {
                with: sub_with,
                body: ast::SelectBody {
                    select: first_s.body.select,
                    compounds: scalar_compounds,
                },
                order_by: first_s.order_by,
                limit: first_s.limit,
            };
            (sel, first_s_exported)
        };

        let sub_alias = self.fresh_alias("call");
        for (var_name, kind) in exported {
            let binding = match kind {
                ExportedKind::Scalar => VarBinding::Scalar {
                    expr: qual(&sub_alias, &var_name),
                },
                ExportedKind::OwnedNode {
                    labels_col,
                    props_col,
                    graph_id,
                } => VarBinding::OwnedNode {
                    alias: sub_alias.clone(),
                    id_col: var_name.clone(),
                    labels_col,
                    props_col,
                    graph_id,
                },
                ExportedKind::OwnedEdge {
                    type_col,
                    src_col,
                    dst_col,
                    props_col,
                } => VarBinding::OwnedEdge {
                    alias: sub_alias.clone(),
                    id_col: var_name.clone(),
                    type_col,
                    src_col,
                    dst_col,
                    props_col,
                },
            };
            self.scope.vars.insert(var_name, binding);
        }
        let sub_table = if self.base.is_some() {
            lateral_subquery(sub_select, &sub_alias)
        } else {
            Box::new(ast::SelectTable::Select {
                select: sub_select,
                alias: Some(ast::As::As(name(&sub_alias))),
                lateral: false,
            })
        };
        self.push_table(sub_table, false, None);
        Ok(())
    }

    /// Lowers a `WITH` clause into a CTE while preserving owned node/edge
    /// entity metadata (`labels`, `props`, `type`, `src`, `dst`) so subsequent
    /// stages can keep reading `n.prop`, `labels(n)`, `n:Label`, and matching
    /// further hops from `n`.
    fn lower_with(&mut self, with_proj: &ProjectionClause) -> Result<()> {
        let mut columns = Vec::new();
        let mut col_names = Vec::new();
        let mut has_agg = false;
        let mut non_agg_exprs = Vec::new();
        let mut alias_map: HashMap<String, Box<ast::Expr>> = HashMap::new();
        let mut exported: Vec<(String, ExportedKind)> = Vec::new();

        for (idx, item) in with_proj.items.iter().enumerate() {
            match item {
                ProjectionItem::All(_) => {
                    let mut names = self.scope.vars.keys().cloned().collect::<Vec<_>>();
                    names.sort();
                    for var_name in names {
                        self.push_with_var_export(
                            &var_name,
                            &var_name,
                            &mut columns,
                            &mut col_names,
                            &mut non_agg_exprs,
                            &mut alias_map,
                            &mut exported,
                        )?;
                    }
                }
                ProjectionItem::Expression { expression, alias } => {
                    let col_alias = projection_alias(expression, alias.as_ref(), idx);
                    if let Expression::Variable(src_var) = &expression.value {
                        if matches!(
                            self.scope.vars.get(src_var),
                            Some(VarBinding::OwnedNode { .. } | VarBinding::OwnedEdge { .. })
                        ) {
                            self.push_with_var_export(
                                src_var,
                                &col_alias,
                                &mut columns,
                                &mut col_names,
                                &mut non_agg_exprs,
                                &mut alias_map,
                                &mut exported,
                            )?;
                            continue;
                        }
                    }
                    let lowered = lower_expr(&expression.value, &mut self.scope)?;
                    if contains_aggregate(&expression.value) {
                        has_agg = true;
                    } else {
                        non_agg_exprs.push(lowered.clone());
                    }
                    alias_map.insert(col_alias.clone(), lowered.clone());
                    columns.push(result_col(lowered, Some(&col_alias)));
                    col_names.push(col_alias.clone());
                    exported.push((col_alias, ExportedKind::Scalar));
                }
            }
        }

        // If WITH has a WHERE predicate referencing a pre-WITH variable that is
        // not among the exported items (e.g. `WITH c WHERE r IS NULL`), carry
        // that variable into the CTE strictly for evaluating the WHERE clause.
        let mut pred_carry: Vec<(String, String)> = Vec::new();
        if let Some(pred) = &with_proj.predicate {
            let mut referenced = Vec::new();
            collect_expr_vars(&pred.value, &mut referenced);
            for var_name in referenced {
                let already_exported = exported.iter().any(|(n, _)| n == &var_name);
                if !already_exported && self.scope.vars.contains_key(&var_name) {
                    let hidden_col = format!("_wpred_{var_name}");
                    let lowered =
                        lower_expr(&Expression::Variable(var_name.clone()), &mut self.scope)?;
                    non_agg_exprs.push(lowered.clone());
                    columns.push(result_col(lowered, Some(&hidden_col)));
                    col_names.push(hidden_col.clone());
                    pred_carry.push((var_name, hidden_col));
                }
            }
        }

        let cte_select =
            self.build_projection_select(with_proj, columns, has_agg, non_agg_exprs, &alias_map)?;
        let cte_name = self.fresh_alias("w");
        let col_refs = col_names.iter().map(String::as_str).collect::<Vec<_>>();
        self.ctes.push(cte(&cte_name, &col_refs, cte_select));

        let next_alias = self.fresh_alias("ws");
        self.scope.vars.clear();
        for (var_name, kind) in exported {
            let binding = match kind {
                ExportedKind::Scalar => VarBinding::Scalar {
                    expr: qual(&next_alias, &var_name),
                },
                ExportedKind::OwnedNode {
                    labels_col,
                    props_col,
                    graph_id,
                } => VarBinding::OwnedNode {
                    alias: next_alias.clone(),
                    id_col: var_name.clone(),
                    labels_col,
                    props_col,
                    graph_id,
                },
                ExportedKind::OwnedEdge {
                    type_col,
                    src_col,
                    dst_col,
                    props_col,
                } => VarBinding::OwnedEdge {
                    alias: next_alias.clone(),
                    id_col: var_name.clone(),
                    type_col,
                    src_col,
                    dst_col,
                    props_col,
                },
            };
            self.scope.vars.insert(var_name, binding);
        }
        self.base = Some(table_ref(&cte_name, Some(&next_alias)));
        if let Some(pred) = &with_proj.predicate {
            for (var_name, hidden_col) in &pred_carry {
                self.scope.vars.insert(
                    var_name.clone(),
                    VarBinding::Scalar {
                        expr: qual(&next_alias, hidden_col),
                    },
                );
            }
            let cond = lower_expr(&pred.value, &mut self.scope)?;
            for (var_name, _) in &pred_carry {
                self.scope.vars.remove(var_name);
            }
            self.predicates.push(cond);
        }
        Ok(())
    }

    #[expect(clippy::too_many_arguments, reason = "internal CTE projection helper")]
    #[expect(clippy::vec_box, reason = "turso_ast stores expressions boxed")]
    fn push_with_var_export(
        &mut self,
        src_var: &str,
        out_name: &str,
        columns: &mut Vec<ast::ResultColumn>,
        col_names: &mut Vec<String>,
        non_agg_exprs: &mut Vec<Box<ast::Expr>>,
        alias_map: &mut HashMap<String, Box<ast::Expr>>,
        exported: &mut Vec<(String, ExportedKind)>,
    ) -> Result<()> {
        match self.scope.vars.get(src_var).cloned() {
            Some(VarBinding::OwnedNode {
                alias,
                id_col,
                labels_col,
                props_col,
                graph_id,
            }) => {
                let id_e = qual(&alias, &id_col);
                let lbl_e = qual(&alias, &labels_col);
                let prp_e = qual(&alias, &props_col);
                let out_lbl = format!("_{out_name}__labels");
                let out_prp = format!("_{out_name}__props");
                alias_map.insert(out_name.to_owned(), id_e.clone());
                non_agg_exprs.push(id_e.clone());
                non_agg_exprs.push(lbl_e.clone());
                non_agg_exprs.push(prp_e.clone());
                columns.push(result_col(id_e, Some(out_name)));
                columns.push(result_col(lbl_e, Some(&out_lbl)));
                columns.push(result_col(prp_e, Some(&out_prp)));
                col_names.push(out_name.to_owned());
                col_names.push(out_lbl.clone());
                col_names.push(out_prp.clone());
                exported.push((
                    out_name.to_owned(),
                    ExportedKind::OwnedNode {
                        labels_col: out_lbl,
                        props_col: out_prp,
                        graph_id,
                    },
                ));
            }
            Some(VarBinding::OwnedEdge {
                alias,
                id_col,
                type_col,
                src_col,
                dst_col,
                props_col,
            }) => {
                let id_e = qual(&alias, &id_col);
                let typ_e = qual(&alias, &type_col);
                let src_e = qual(&alias, &src_col);
                let dst_e = qual(&alias, &dst_col);
                let prp_e = qual(&alias, &props_col);
                let out_typ = format!("_{out_name}__type");
                let out_src = format!("_{out_name}__src");
                let out_dst = format!("_{out_name}__dst");
                let out_prp = format!("_{out_name}__props");
                alias_map.insert(out_name.to_owned(), id_e.clone());
                non_agg_exprs.push(id_e.clone());
                non_agg_exprs.push(typ_e.clone());
                non_agg_exprs.push(src_e.clone());
                non_agg_exprs.push(dst_e.clone());
                non_agg_exprs.push(prp_e.clone());
                columns.push(result_col(id_e, Some(out_name)));
                columns.push(result_col(typ_e, Some(&out_typ)));
                columns.push(result_col(src_e, Some(&out_src)));
                columns.push(result_col(dst_e, Some(&out_dst)));
                columns.push(result_col(prp_e, Some(&out_prp)));
                col_names.push(out_name.to_owned());
                col_names.push(out_typ.clone());
                col_names.push(out_src.clone());
                col_names.push(out_dst.clone());
                col_names.push(out_prp.clone());
                exported.push((
                    out_name.to_owned(),
                    ExportedKind::OwnedEdge {
                        type_col: out_typ,
                        src_col: out_src,
                        dst_col: out_dst,
                        props_col: out_prp,
                    },
                ));
            }
            _ => {
                let expr = lower_expr(&Expression::Variable(src_var.to_owned()), &mut self.scope)?;
                alias_map.insert(out_name.to_owned(), expr.clone());
                non_agg_exprs.push(expr.clone());
                columns.push(result_col(expr, Some(out_name)));
                col_names.push(out_name.to_owned());
                exported.push((out_name.to_owned(), ExportedKind::Scalar));
            }
        }
        Ok(())
    }

    fn finish_projection(
        &mut self,
        proj: &ProjectionClause,
        export_entities: bool,
    ) -> Result<LoweredBranch> {
        // SQLite forbids aggregate functions (e.g. `collect()` -> `json_group_array()`)
        // inside a subquery's `FROM json_each(...)` (e.g. `ANY(x IN collect(...) WHERE ...)`).
        // Lift such aggregates into a pre-aggregation CTE via `lower_with`.
        let mut extracted_aggs: Vec<(String, Spanned<Expression>)> = Vec::new();
        let mut rewritten_items = Vec::with_capacity(proj.items.len());
        for item in &proj.items {
            match item {
                ProjectionItem::All(span) => rewritten_items.push(ProjectionItem::All(*span)),
                ProjectionItem::Expression { expression, alias } => {
                    let mut seq = extracted_aggs.len();
                    let new_expr = lift_aggs_from_json_each(
                        &expression.value,
                        expression.span,
                        &mut seq,
                        &mut extracted_aggs,
                    );
                    rewritten_items.push(ProjectionItem::Expression {
                        expression: Spanned::new(new_expr, expression.span),
                        alias: alias.clone(),
                    });
                }
            }
        }
        let lifted_proj = if !extracted_aggs.is_empty() {
            let mut pre_items = Vec::new();
            let mut referenced_vars = Vec::new();
            for item in &rewritten_items {
                if let ProjectionItem::Expression { expression, .. } = item {
                    collect_expr_vars(&expression.value, &mut referenced_vars);
                }
            }
            for sort in &proj.order_by {
                collect_expr_vars(&sort.expression.value, &mut referenced_vars);
            }
            let extracted_names: Vec<&str> =
                extracted_aggs.iter().map(|(n, _)| n.as_str()).collect();
            let sp = extracted_aggs[0].1.span;
            for var_name in referenced_vars {
                if !extracted_names.contains(&var_name.as_str())
                    && self.scope.vars.contains_key(&var_name)
                {
                    pre_items.push(ProjectionItem::Expression {
                        expression: Spanned::new(Expression::Variable(var_name.clone()), sp),
                        alias: Some(Spanned::new(var_name, sp)),
                    });
                }
            }
            for (agg_name, agg_expr) in extracted_aggs {
                let agg_sp = agg_expr.span;
                pre_items.push(ProjectionItem::Expression {
                    expression: agg_expr,
                    alias: Some(Spanned::new(agg_name, agg_sp)),
                });
            }
            let pre_with = ProjectionClause {
                distinct: false,
                items: pre_items,
                predicate: None,
                order_by: Vec::new(),
                skip: None,
                limit: None,
            };
            self.lower_with(&pre_with)?;
            Some(ProjectionClause {
                items: rewritten_items,
                ..proj.clone()
            })
        } else {
            None
        };
        let proj = lifted_proj.as_ref().unwrap_or(proj);

        let mut columns = Vec::new();
        let mut col_names = Vec::new();
        let mut result_types = Vec::new();
        let mut has_agg = false;
        let mut non_agg_exprs = Vec::new();
        let mut alias_map: HashMap<String, Box<ast::Expr>> = HashMap::new();
        let mut exported: Vec<(String, ExportedKind)> = Vec::new();

        for (idx, item) in proj.items.iter().enumerate() {
            match item {
                ProjectionItem::All(_) => {
                    let mut names = self.scope.vars.keys().cloned().collect::<Vec<_>>();
                    names.sort();
                    for var_name in names {
                        let var_expr = Expression::Variable(var_name.clone());
                        result_types.push(infer_expr_type(&var_expr, &self.scope.vars));
                        if export_entities {
                            self.push_with_var_export(
                                &var_name,
                                &var_name,
                                &mut columns,
                                &mut col_names,
                                &mut non_agg_exprs,
                                &mut alias_map,
                                &mut exported,
                            )?;
                        } else {
                            let expr = lower_expr(&var_expr, &mut self.scope)?;
                            alias_map.insert(var_name.clone(), expr.clone());
                            non_agg_exprs.push(expr.clone());
                            columns.push(result_col(expr, Some(&var_name)));
                            exported.push((var_name, ExportedKind::Scalar));
                        }
                    }
                }
                ProjectionItem::Expression { expression, alias } => {
                    let col_alias = projection_alias(expression, alias.as_ref(), idx);
                    result_types.push(infer_expr_type(&expression.value, &self.scope.vars));
                    if export_entities {
                        if let Expression::Variable(src_var) = &expression.value {
                            if matches!(
                                self.scope.vars.get(src_var),
                                Some(VarBinding::OwnedNode { .. } | VarBinding::OwnedEdge { .. })
                            ) {
                                self.push_with_var_export(
                                    src_var,
                                    &col_alias,
                                    &mut columns,
                                    &mut col_names,
                                    &mut non_agg_exprs,
                                    &mut alias_map,
                                    &mut exported,
                                )?;
                                continue;
                            }
                        }
                    }
                    let lowered = lower_expr(&expression.value, &mut self.scope)?;
                    if contains_aggregate(&expression.value) {
                        has_agg = true;
                    } else {
                        non_agg_exprs.push(lowered.clone());
                    }
                    alias_map.insert(col_alias.clone(), lowered.clone());
                    columns.push(result_col(lowered, Some(&col_alias)));
                    exported.push((col_alias, ExportedKind::Scalar));
                }
            }
        }

        let sel =
            self.build_projection_select(proj, columns, has_agg, non_agg_exprs, &alias_map)?;
        Ok((sel, result_types, exported))
    }

    #[expect(clippy::vec_box, reason = "turso_ast stores expressions boxed")]
    fn build_projection_select(
        &mut self,
        proj: &ProjectionClause,
        columns: Vec<ast::ResultColumn>,
        has_agg: bool,
        non_agg_exprs: Vec<Box<ast::Expr>>,
        alias_map: &HashMap<String, Box<ast::Expr>>,
    ) -> Result<ast::Select> {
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

type LoweredBranch = (
    ast::Select,
    Vec<turso_graph_ir::ValueType>,
    Vec<(String, ExportedKind)>,
);

enum ExportedKind {
    Scalar,
    OwnedNode {
        labels_col: String,
        props_col: String,
        graph_id: i64,
    },
    OwnedEdge {
        type_col: String,
        src_col: String,
        dst_col: String,
        props_col: String,
    },
}

impl ExportedKind {
    fn column_arity(&self) -> usize {
        match self {
            Self::Scalar => 1,
            Self::OwnedNode { .. } => 3,
            Self::OwnedEdge { .. } => 5,
        }
    }
}

struct BoundNode {
    alias: String,
    id_col: String,
    props_col: String,
    owned: bool,
    graph_id: i64,
}

#[expect(
    clippy::too_many_arguments,
    reason = "threads shared CTE/alias/param state across UNION branches"
)]
fn lower_branch(
    graph: &RegisteredGraph,
    clauses: &[Spanned<Clause>],
    options: LowerOptions,
    ctes: &mut Vec<ast::CommonTableExpr>,
    recursive: &mut bool,
    alias_seq: &mut usize,
    shared_params: &mut HashMap<String, u32>,
    shared_param_order: &mut Vec<String>,
) -> Result<(ast::Select, Vec<turso_graph_ir::ValueType>)> {
    let (sel, types, _) = lower_branch_with_vars(
        graph,
        clauses,
        options,
        ctes,
        recursive,
        alias_seq,
        shared_params,
        shared_param_order,
        None,
        false,
    )?;
    Ok((sel, types))
}

#[expect(
    clippy::too_many_arguments,
    reason = "threads shared CTE/alias/param state and optional outer scope for CALL {}"
)]
fn lower_branch_with_vars(
    graph: &RegisteredGraph,
    clauses: &[Spanned<Clause>],
    options: LowerOptions,
    ctes: &mut Vec<ast::CommonTableExpr>,
    recursive: &mut bool,
    alias_seq: &mut usize,
    shared_params: &mut HashMap<String, u32>,
    shared_param_order: &mut Vec<String>,
    initial_vars: Option<HashMap<String, VarBinding>>,
    export_entities: bool,
) -> Result<LoweredBranch> {
    let mut stage = StageBuilder::new(
        graph,
        options,
        ctes,
        recursive,
        *alias_seq,
        std::mem::take(shared_params),
        std::mem::take(shared_param_order),
    );
    let is_correlated_subquery = initial_vars.is_some();
    if let Some(vars) = initial_vars {
        stage.scope.vars = vars;
    }

    let result = (|| -> Result<LoweredBranch> {
        for (idx, clause) in clauses.iter().enumerate() {
            match &clause.value {
                Clause::Match(m) => stage.lower_match(m)?,
                Clause::Unwind(u) => stage.lower_unwind(&u.expression.value, &u.alias.value)?,
                Clause::CallSubquery(sub) => stage.lower_call_subquery(sub)?,
                Clause::With(with_proj) => {
                    // Inside `CALL { WITH x ... }`, a leading importing WITH simply
                    // narrows the correlated outer bindings without materializing a CTE
                    // that SQLite cannot correlate inside a subquery FROM.
                    if idx == 0
                        && is_correlated_subquery
                        && stage.base.is_none()
                        && with_proj.predicate.is_none()
                        && with_proj.order_by.is_empty()
                        && with_proj.limit.is_none()
                        && with_proj.skip.is_none()
                    {
                        let mut kept = HashMap::new();
                        for item in &with_proj.items {
                            match item {
                                ProjectionItem::All(_) => {
                                    kept.clone_from(&stage.scope.vars);
                                }
                                ProjectionItem::Expression { expression, alias } => {
                                    if let Expression::Variable(v) = &expression.value {
                                        if let Some(binding) = stage.scope.vars.get(v).cloned() {
                                            let key = alias
                                                .as_ref()
                                                .map(|a| a.value.clone())
                                                .unwrap_or_else(|| v.clone());
                                            kept.insert(key, binding);
                                        }
                                    }
                                }
                            }
                        }
                        stage.scope.vars = kept;
                    } else {
                        stage.lower_with(with_proj)?;
                    }
                }
                Clause::Return(ret) => return stage.finish_projection(ret, export_entities),
                other => {
                    return Err(Error::not_supported(format!(
                        "clause `{other:?}` is not valid in a read-only query"
                    )));
                }
            }
        }
        Err(Error::catalog("read query has no RETURN clause"))
    })();

    *alias_seq = stage.scope.alias_seq;
    *shared_params = stage.scope.params;
    *shared_param_order = stage.scope.param_order;
    result
}

fn lift_aggs_from_json_each(
    expr: &Expression,
    span: turso_graph_cypher::Span,
    seq: &mut usize,
    extracted: &mut Vec<(String, Spanned<Expression>)>,
) -> Expression {
    match expr {
        Expression::Quantifier {
            kind,
            variable,
            list,
            predicate,
        } => {
            let new_list = if contains_aggregate(&list.value) {
                let name = format!("_jagg{}", *seq);
                *seq += 1;
                extracted.push((name.clone(), (**list).clone()));
                Box::new(Spanned::new(Expression::Variable(name), list.span))
            } else {
                Box::new(Spanned::new(
                    lift_aggs_from_json_each(&list.value, list.span, seq, extracted),
                    list.span,
                ))
            };
            Expression::Quantifier {
                kind: *kind,
                variable: variable.clone(),
                list: new_list,
                predicate: predicate.clone(),
            }
        }
        Expression::ListComprehension {
            variable,
            list,
            predicate,
            map,
        } => {
            let new_list = if contains_aggregate(&list.value) {
                let name = format!("_jagg{}", *seq);
                *seq += 1;
                extracted.push((name.clone(), (**list).clone()));
                Box::new(Spanned::new(Expression::Variable(name), list.span))
            } else {
                Box::new(Spanned::new(
                    lift_aggs_from_json_each(&list.value, list.span, seq, extracted),
                    list.span,
                ))
            };
            Expression::ListComprehension {
                variable: variable.clone(),
                list: new_list,
                predicate: predicate.clone(),
                map: map.clone(),
            }
        }
        Expression::Binary {
            left,
            operator,
            right,
        } => {
            let new_left = Box::new(Spanned::new(
                lift_aggs_from_json_each(&left.value, left.span, seq, extracted),
                left.span,
            ));
            let new_right = if matches!(operator, turso_graph_cypher::BinaryOperator::In)
                && contains_aggregate(&right.value)
            {
                let name = format!("_jagg{}", *seq);
                *seq += 1;
                extracted.push((name.clone(), (**right).clone()));
                Box::new(Spanned::new(Expression::Variable(name), right.span))
            } else {
                Box::new(Spanned::new(
                    lift_aggs_from_json_each(&right.value, right.span, seq, extracted),
                    right.span,
                ))
            };
            Expression::Binary {
                left: new_left,
                operator: *operator,
                right: new_right,
            }
        }
        Expression::Unary { operator, operand } => Expression::Unary {
            operator: *operator,
            operand: Box::new(Spanned::new(
                lift_aggs_from_json_each(&operand.value, operand.span, seq, extracted),
                operand.span,
            )),
        },
        Expression::Index { base, index } => {
            let new_base = if contains_aggregate(&base.value) {
                let name = format!("_jagg{}", *seq);
                *seq += 1;
                extracted.push((name.clone(), (**base).clone()));
                Box::new(Spanned::new(Expression::Variable(name), base.span))
            } else {
                Box::new(Spanned::new(
                    lift_aggs_from_json_each(&base.value, base.span, seq, extracted),
                    base.span,
                ))
            };
            Expression::Index {
                base: new_base,
                index: index.clone(),
            }
        }
        Expression::Slice { base, from, to } => {
            let new_base = if contains_aggregate(&base.value) {
                let name = format!("_jagg{}", *seq);
                *seq += 1;
                extracted.push((name.clone(), (**base).clone()));
                Box::new(Spanned::new(Expression::Variable(name), base.span))
            } else {
                Box::new(Spanned::new(
                    lift_aggs_from_json_each(&base.value, base.span, seq, extracted),
                    base.span,
                ))
            };
            Expression::Slice {
                base: new_base,
                from: from.clone(),
                to: to.clone(),
            }
        }
        other => {
            let _ = span;
            other.clone()
        }
    }
}

fn collect_expr_vars(expr: &Expression, out: &mut Vec<String>) {
    match expr {
        Expression::Variable(v) => {
            if !out.contains(v) {
                out.push(v.clone());
            }
        }
        Expression::Property { entity, .. } => collect_expr_vars(&entity.value, out),
        Expression::Binary { left, right, .. } => {
            collect_expr_vars(&left.value, out);
            collect_expr_vars(&right.value, out);
        }
        Expression::Unary { operand, .. }
        | Expression::HasLabels { operand, .. }
        | Expression::Cast { operand, .. } => collect_expr_vars(&operand.value, out),
        Expression::Index { base, index } => {
            collect_expr_vars(&base.value, out);
            collect_expr_vars(&index.value, out);
        }
        Expression::Function { arguments, .. } => {
            for a in arguments {
                collect_expr_vars(&a.value, out);
            }
        }
        Expression::Case {
            subject,
            branches,
            default,
        } => {
            if let Some(s) = subject {
                collect_expr_vars(&s.value, out);
            }
            for (c, t) in branches {
                collect_expr_vars(&c.value, out);
                collect_expr_vars(&t.value, out);
            }
            if let Some(d) = default {
                collect_expr_vars(&d.value, out);
            }
        }
        Expression::List(items) => {
            for i in items {
                collect_expr_vars(&i.value, out);
            }
        }
        Expression::Map(entries) => {
            for (_, v) in entries {
                collect_expr_vars(&v.value, out);
            }
        }
        _ => {}
    }
}

fn owned_label_exists(
    graph_id: i64,
    node_alias: &str,
    node_id_col: &str,
    label: &str,
    lbl_alias: &str,
) -> Box<ast::Expr> {
    let lbl_table = owned_labels_table(graph_id);
    exists(select_from_one(
        None,
        one_select(
            false,
            vec![result_col(lit_int(1), None)],
            Some(ast::FromClause {
                select: table_ref(&lbl_table, Some(lbl_alias)),
                joins: Vec::new(),
            }),
            Some(bin(
                bin(
                    qual(lbl_alias, "label"),
                    ast::Operator::Equals,
                    lit_text(label),
                ),
                ast::Operator::And,
                bin(
                    qual(lbl_alias, "nid"),
                    ast::Operator::Equals,
                    qual(node_alias, node_id_col),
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
