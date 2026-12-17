//! `MATCH`, `OPTIONAL MATCH`, fixed-hop path, and n-ary `RolePattern` lowering.

use turso_ast as ast;
use turso_graph_cypher::{
    Direction, Expression, MatchClause, NodePattern, PathPattern, PatternElement,
    RelationshipPattern, RolePattern, Spanned,
};
use turso_graph_ir::RoleCardinality;

use crate::error::{Error, Result};
use crate::lower::ast_builder::{
    and_all, bin, fn_call, is_null, join_left, json_path_literal, lateral_subquery, lit_int,
    lit_text, name, one_select, or_all, qual, result_col, select_from_one, table_ref,
};
use crate::lower::expr::{lower_expr, VarBinding};
use crate::schema_state::RegisteredSource;

use super::{
    extract_binary_role_cols, owned_label_exists, resolve_adopted_node_source,
    resolve_adopted_rel_source, BoundNode, StageBuilder,
};

impl<'a> StageBuilder<'a> {
    pub(super) fn lower_match(&mut self, clause: &MatchClause) -> Result<()> {
        if clause.optional && self.graph.owned {
            return self.lower_optional_match_lateral(clause);
        }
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
            if let Expression::Variable(v) = &pred.value {
                if matches!(
                    self.scope.vars.get(v),
                    Some(
                        VarBinding::OwnedNode { .. }
                            | VarBinding::OwnedEdge { .. }
                            | VarBinding::AdoptedNode { .. }
                            | VarBinding::AdoptedEdge { .. }
                            | VarBinding::Path { .. }
                    )
                ) {
                    return Err(Error::cypher(
                        crate::error::STATUS_SYNTAX_ERROR,
                        format!(
                            "InvalidArgumentType: variable `{v}` is a graph entity, not a boolean predicate"
                        ),
                    ));
                }
            }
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
    pub(super) fn lower_path(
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
        if let Some(sp_kind) = path.shortest_path {
            return self.lower_shortest_path_pattern(path, sp_kind, optional);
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

    pub(super) fn lower_roles(&mut self, roles: &RolePattern, optional: bool) -> Result<()> {
        let edge_alias = self.fresh_alias("e");

        if self.graph.owned {
            let edge_table = self.graph.owned_edges_table();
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

            let role_table = self.graph.owned_roles_table();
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
            if self.graph.owned {
                let nodes_tbl = self.graph.owned_nodes_table();
                let labels_tbl = self.graph.owned_labels_table();
                let on = bin(qual(&alias, "id"), ast::Operator::Equals, role_node_id);
                self.push_table(table_ref(&nodes_tbl, Some(&alias)), optional, Some(on));
                self.scope
                    .vars
                    .insert(var.clone(), VarBinding::owned_node_table(alias, labels_tbl));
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

    pub(super) fn bind_node(&mut self, pat: &NodePattern, optional: bool) -> Result<BoundNode> {
        self.bind_node_with_target(pat, optional, None)
    }

    pub(super) fn bind_node_with_target(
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
                        labels_table,
                        ..
                    } => BoundNode {
                        alias,
                        id_col,
                        props_col,
                        owned: true,
                        labels_table,
                    },
                    VarBinding::AdoptedNode { alias, id_col, .. } => BoundNode {
                        alias,
                        id_col,
                        props_col: String::new(),
                        owned: false,
                        labels_table: String::new(),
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
        if self.graph.owned {
            let table_name = self.graph.owned_nodes_table();
            let lbl_table = self.graph.owned_labels_table();
            let mut join_conds = Vec::new();
            if let Some(tid) = target_id {
                if optional {
                    // For OPTIONAL MATCH, probe the inverted label table by PK
                    // `(label, target_id)` first so a label mismatch leaves both
                    // `l` and `n` NULL without any Cartesian scan.
                    if let Some(first_lbl) = pat.labels.first() {
                        let lbl_alias = self.fresh_alias("l");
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
                labels_table: lbl_table.clone(),
            };
            if let Some(var) = &pat.variable {
                self.scope.vars.insert(
                    var.value.clone(),
                    VarBinding::owned_node_table(alias.clone(), lbl_table.clone()),
                );
            }
            for extra_lbl in pat.labels.iter().skip(1) {
                let el_alias = self.fresh_alias("el");
                let pred =
                    owned_label_exists(&lbl_table, &alias, "id", &extra_lbl.value, &el_alias);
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
                labels_table: String::new(),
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
                    &bound.labels_table,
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

    pub(super) fn add_property_filters(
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

        let (edge_table, id_col, start_col, end_col, edge_source_name) = if self.graph.owned {
            (
                self.graph.owned_edges_table(),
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
        if let Some(var) = &rel.variable {
            if let Some(
                VarBinding::OwnedEdge {
                    alias: prev_a,
                    id_col: prev_c,
                    ..
                }
                | VarBinding::AdoptedEdge {
                    alias: prev_a,
                    id_col: prev_c,
                    ..
                },
            ) = self.scope.vars.get(&var.value)
            {
                edge_conds.push(bin(
                    qual(&edge_alias, &id_col),
                    ast::Operator::Equals,
                    qual(prev_a, prev_c),
                ));
            }
        }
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

    /// Lowers an `OPTIONAL MATCH` clause (with optional multi-hop paths, bound
    /// endpoint correlations, and `WHERE` predicate) as a single correlated
    /// `LEFT JOIN LATERAL` subquery so any mismatch inside the optional pattern
    /// or its `WHERE` clause nulls out every newly introduced variable together.
    fn lower_optional_match_lateral(&mut self, clause: &MatchClause) -> Result<()> {
        let outer_keys: std::collections::HashSet<String> =
            self.scope.vars.keys().cloned().collect();
        let outer_vars = self.scope.vars.clone();

        let mut inner = StageBuilder::new(
            self.graph,
            self.scope.options.clone(),
            self.ctes,
            self.recursive,
            self.scope.alias_seq,
            std::mem::take(&mut self.scope.params),
            std::mem::take(&mut self.scope.param_order),
        );
        inner.scope.vars = outer_vars;

        let inner_res = (|| -> Result<(ast::Select, Vec<(String, VarBinding)>)> {
            let mut match_edge_ids = Vec::new();
            for element in &clause.paths.elements {
                match element {
                    PatternElement::Path(path) => {
                        inner.lower_path(path, false, &mut match_edge_ids)?;
                    }
                    PatternElement::Roles(roles) => inner.lower_roles(roles, false)?,
                }
            }
            for i in 0..match_edge_ids.len() {
                for j in (i + 1)..match_edge_ids.len() {
                    inner.predicates.push(bin(
                        match_edge_ids[i].clone(),
                        ast::Operator::NotEquals,
                        match_edge_ids[j].clone(),
                    ));
                }
            }
            if let Some(pred) = &clause.predicate {
                let cond = lower_expr(&pred.value, &mut inner.scope)?;
                inner.predicates.push(cond);
            }

            let opt_alias = inner.fresh_alias("opt");
            let mut new_vars: Vec<String> = inner
                .scope
                .vars
                .keys()
                .filter(|k| !outer_keys.contains(*k))
                .cloned()
                .collect();
            new_vars.sort();

            let mut cols = Vec::new();
            let mut rebound = Vec::new();
            for var_name in new_vars {
                match inner.scope.vars.get(&var_name).cloned() {
                    Some(VarBinding::OwnedNode {
                        alias,
                        id_col,
                        labels_col,
                        props_col,
                        labels_table,
                    }) => {
                        let out_lbl = format!("_{var_name}__labels");
                        let out_prp = format!("_{var_name}__props");
                        cols.push(result_col(qual(&alias, &id_col), Some(&var_name)));
                        cols.push(result_col(qual(&alias, &labels_col), Some(&out_lbl)));
                        cols.push(result_col(qual(&alias, &props_col), Some(&out_prp)));
                        rebound.push((
                            var_name.clone(),
                            VarBinding::OwnedNode {
                                alias: opt_alias.clone(),
                                id_col: var_name,
                                labels_col: out_lbl,
                                props_col: out_prp,
                                labels_table,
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
                        let out_typ = format!("_{var_name}__type");
                        let out_src = format!("_{var_name}__src");
                        let out_dst = format!("_{var_name}__dst");
                        let out_prp = format!("_{var_name}__props");
                        cols.push(result_col(qual(&alias, &id_col), Some(&var_name)));
                        cols.push(result_col(qual(&alias, &type_col), Some(&out_typ)));
                        cols.push(result_col(qual(&alias, &src_col), Some(&out_src)));
                        cols.push(result_col(qual(&alias, &dst_col), Some(&out_dst)));
                        cols.push(result_col(qual(&alias, &props_col), Some(&out_prp)));
                        rebound.push((
                            var_name.clone(),
                            VarBinding::OwnedEdge {
                                alias: opt_alias.clone(),
                                id_col: var_name,
                                type_col: out_typ,
                                src_col: out_src,
                                dst_col: out_dst,
                                props_col: out_prp,
                            },
                        ));
                    }
                    Some(VarBinding::Path {
                        nodes_expr,
                        rels_expr,
                        hops_expr,
                        ..
                    }) => {
                        let out_n = format!("_{var_name}__nodes");
                        let out_r = format!("_{var_name}__rels");
                        let out_h = format!("_{var_name}__hops");
                        cols.push(result_col(nodes_expr, Some(&out_n)));
                        cols.push(result_col(rels_expr, Some(&out_r)));
                        cols.push(result_col(hops_expr, Some(&out_h)));
                        rebound.push((
                            var_name,
                            VarBinding::Path {
                                nodes_expr: qual(&opt_alias, &out_n),
                                rels_expr: qual(&opt_alias, &out_r),
                                hops_expr: qual(&opt_alias, &out_h),
                                null_guard: Some(is_null(qual(&opt_alias, &out_n))),
                            },
                        ));
                    }
                    Some(VarBinding::Scalar { expr }) => {
                        cols.push(result_col(expr, Some(&var_name)));
                        rebound.push((
                            var_name.clone(),
                            VarBinding::Scalar {
                                expr: qual(&opt_alias, &var_name),
                            },
                        ));
                    }
                    _ => {}
                }
            }
            if cols.is_empty() {
                cols.push(result_col(lit_int(1), Some("_opt_ok")));
            }
            let from = inner.base.take().map(|select| ast::FromClause {
                select,
                joins: std::mem::take(&mut inner.joins),
            });
            let where_clause = and_all(std::mem::take(&mut inner.predicates));
            let sel = select_from_one(
                None,
                one_select(false, cols, from, where_clause, None),
                Vec::new(),
                None,
            );
            Ok((sel, rebound))
        })();

        self.scope.alias_seq = inner.scope.alias_seq;
        self.scope.params = inner.scope.params;
        self.scope.param_order = inner.scope.param_order;
        let (sel, rebound) = inner_res?;

        if self.base.is_none() {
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
            let dummy_alias = self.fresh_alias("optd");
            self.base = Some(Box::new(ast::SelectTable::Select {
                select: dummy,
                alias: Some(ast::As::As(name(&dummy_alias))),
                lateral: false,
            }));
        }

        let opt_alias = rebound
            .first()
            .and_then(|(_, b)| match b {
                VarBinding::OwnedNode { alias, .. } | VarBinding::OwnedEdge { alias, .. } => {
                    Some(alias.clone())
                }
                VarBinding::Path { nodes_expr, .. } | VarBinding::Scalar { expr: nodes_expr } => {
                    if let ast::Expr::Qualified(tbl, _) = nodes_expr.as_ref() {
                        Some(tbl.as_str().to_owned())
                    } else {
                        None
                    }
                }
                _ => None,
            })
            .unwrap_or_else(|| self.fresh_alias("opt"));

        self.joins
            .push(join_left(lateral_subquery(sel, &opt_alias), lit_int(1)));
        for (var_name, binding) in rebound {
            self.scope.vars.insert(var_name, binding);
        }
        Ok(())
    }
}
